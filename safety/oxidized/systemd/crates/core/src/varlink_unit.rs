//! `src/core/varlink-unit.c`: io.systemd.Unit.

mod transient;

use indexmap::IndexMap;
use sd_basic::condition::{
    Condition, ConditionType, assert_type_to_string, condition_type_to_string,
};
use sd_basic::id128::Id128;
use sd_basic::install::{PresetAction, UnitFileState};
use sd_basic::path_util::{path_is_absolute, path_is_normalized};
use sd_basic::pidref::{PidRef, pidref_is_automatic, pidref_is_set, pidref_is_set_or_automatic};
use sd_basic::unit_def::{ExecDirectoryType, UnitDependency, UnitLoadState, UnitMarker, UnitType};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_get_peer_pidref;
use sd_varlink::{
    ERROR_EXPECTED_MORE, ERROR_PERMISSION_DENIED, ERROR_SYSTEM, MethodFlags, dispatch_table,
};

use crate::bus_polkit::varlink_verify_polkit_async;
use crate::cgroup::{manager_get_unit_by_cgroup, manager_get_unit_by_pidref};
use crate::dbus_job::bus_job_send_pending_change_signal;
use crate::emergency_action::EmergencyAction;
use crate::execute::{ExecCleanMask, exec_resource_type_to_string};
use crate::job::{JobIdx, JobType};
use crate::manager::{Manager, manager_add_job, manager_load_unit};
use crate::selinux_access::mac_selinux_unit_access_check_varlink;
use crate::unit::{
    ActivationDetails, UnitDependencyInfo, UnitIdx, UnitMountDependencyType,
    activation_details_append_pair, parse_unit_marker, unit_active_state, unit_can_clean,
    unit_can_freeze, unit_can_isolate_refuse_manual, unit_can_live_mount, unit_can_reload,
    unit_can_start_refuse_manual, unit_can_stop_refuse_manual, unit_following,
    unit_get_unit_file_preset, unit_get_unit_file_state, unit_need_daemon_reload,
    unit_normalize_markers, unit_queue_job_check_and_mangle_type, unit_sub_state_to_string,
};
use crate::varlink::VarlinkLink;
use crate::varlink_automount::{automount_context_build_json, automount_runtime_build_json};
use crate::varlink_cgroup::{unit_cgroup_context_build_json, unit_cgroup_runtime_build_json};
use crate::varlink_common::{list_build_json, string_set_build_json, varlink_error_sent};
use crate::varlink_execute::unit_exec_context_build_json;
use crate::varlink_job::job_build_json;
use crate::varlink_kill::unit_kill_context_build_json;
use crate::varlink_mount::{mount_context_build_json, mount_runtime_build_json};
use crate::varlink_path::{path_context_build_json, path_runtime_build_json};
use crate::varlink_scope::{scope_context_build_json, scope_runtime_build_json};
use crate::varlink_service::{service_context_build_json, service_runtime_build_json};
use crate::varlink_socket::{socket_context_build_json, socket_runtime_build_json};
use crate::varlink_swap::{swap_context_build_json, swap_runtime_build_json};
use crate::varlink_timer::{timer_context_build_json, timer_runtime_build_json};

pub use transient::vl_method_start_transient_unit;

pub const VARLINK_ERROR_UNIT_NO_SUCH_UNIT: &str = "io.systemd.Unit.NoSuchUnit";
pub const VARLINK_ERROR_UNIT_ONLY_BY_DEPENDENCY: &str = "io.systemd.Unit.OnlyByDependency";
pub const VARLINK_ERROR_UNIT_DBUS_SHUTTING_DOWN: &str = "io.systemd.Unit.DBusShuttingDown";
pub const VARLINK_ERROR_UNIT_UNIT_EXISTS: &str = "io.systemd.Unit.UnitExists";
pub const VARLINK_ERROR_UNIT_TYPE_NOT_SUPPORTED: &str = "io.systemd.Unit.UnitTypeNotSupported";
pub const VARLINK_ERROR_UNIT_BAD_SETTING: &str = "io.systemd.Unit.BadUnitSetting";
const VARLINK_ERROR_UNIT_PROPERTY_NOT_SUPPORTED: &str = "io.systemd.Unit.PropertyNotSupported";

fn emergency_action_build_json(action: EmergencyAction) -> Value {
    if action == EmergencyAction::None {
        return Value::Null;
    }
    Value::from(json::json_underscorify(action.as_str()))
}

fn unit_dependencies_build_json(m: &Manager, u: UnitIdx, d: UnitDependency) -> Value {
    match m[u].dependencies.get(&d) {
        Some(others) => list_build_json(others.keys(), |other| Value::from(m[*other].id.as_str())),
        None => Value::Null,
    }
}

fn unit_mounts_for_build_json(mounts_for: &IndexMap<String, UnitDependencyInfo>) -> Value {
    list_build_json(mounts_for.keys(), |p| Value::from(p.as_str()))
}

fn unit_conditions_build_json(
    list: &[Condition],
    type_to_string: fn(ConditionType) -> &'static str,
) -> Value {
    list_build_json(list, |c| {
        Builder::new()
            .string("type", type_to_string(c.condition_type))
            .boolean("trigger", c.trigger)
            .boolean("negate", c.negate)
            .string_non_empty("parameter", c.parameter.as_str())
            .build()
    })
}

/// What can be configured in the unit file, or at least could be.
pub fn unit_context_build_json(m: &mut Manager, idx: UnitIdx) -> Result<Value> {
    use UnitDependency as D;

    let preset = unit_get_unit_file_preset(m, idx);
    let m = &*m;
    let u = &m[idx];

    let mut b = Builder::new()
        .string("Type", u.unit_type().as_str())
        .string("ID", u.id.as_str())
        .non_empty("Names", string_set_build_json(&u.aliases))
        .string_non_empty("Description", u.description.as_deref())
        .strv_non_empty("Documentation", &u.documentation);
    for d in [
        D::Wants,
        D::WantedBy,
        D::Requires,
        D::RequiredBy,
        D::Requisite,
        D::RequisiteOf,
        D::BindsTo,
        D::BoundBy,
        D::PartOf,
        D::ConsistsOf,
        D::Upholds,
        D::UpheldBy,
        D::Conflicts,
        D::ConflictedBy,
        D::Before,
        D::After,
        D::OnFailure,
        D::OnFailureOf,
        D::OnSuccess,
        D::OnSuccessOf,
        D::PropagatesReloadTo,
        D::ReloadPropagatedFrom,
        D::PropagatesStopTo,
        D::StopPropagatedFrom,
        D::JoinsNamespaceOf,
    ] {
        b = b.non_null(d.as_str(), unit_dependencies_build_json(m, idx, d));
    }
    for t in [
        UnitMountDependencyType::Requires,
        UnitMountDependencyType::Wants,
    ] {
        b = b.non_null(
            t.as_str(),
            unit_mounts_for_build_json(&u.mounts_for[t as usize]),
        );
    }
    b = b
        .enumeration("OnSuccessJobMode", u.on_success_job_mode.as_str())
        .enumeration("OnFailureJobMode", u.on_failure_job_mode.as_str())
        .boolean("IgnoreOnIsolate", u.ignore_on_isolate)
        .boolean("StopWhenUnneeded", u.stop_when_unneeded)
        .boolean("RefuseManualStart", u.refuse_manual_start)
        .boolean("RefuseManualStop", u.refuse_manual_stop)
        .boolean("AllowIsolate", u.allow_isolate)
        .boolean("DefaultDependencies", u.default_dependencies)
        .boolean("SurviveFinalKillSignal", u.survive_final_kill_signal)
        .enumeration("CollectMode", u.collect_mode.as_str())
        .non_null(
            "FailureAction",
            emergency_action_build_json(u.failure_action),
        )
        .non_null(
            "SuccessAction",
            emergency_action_build_json(u.success_action),
        )
        .non_null("FailureActionExitStatus", u.failure_action_exit_status)
        .non_null("SuccessActionExitStatus", u.success_action_exit_status)
        .finite_usec("JobTimeoutUSec", u.job_timeout)
        .finite_usec("JobRunningTimeoutUSec", u.job_running_timeout)
        .non_null(
            "JobTimeoutAction",
            emergency_action_build_json(u.job_timeout_action),
        )
        .string_non_empty(
            "JobTimeoutRebootArgument",
            u.job_timeout_reboot_arg.as_deref(),
        )
        .ratelimit_enabled("StartLimit", &u.start_ratelimit)
        .non_null(
            "StartLimitAction",
            emergency_action_build_json(u.start_limit_action),
        )
        .string_non_empty("RebootArgument", u.reboot_arg.as_deref())
        .non_null(
            "Conditions",
            unit_conditions_build_json(&u.conditions, condition_type_to_string),
        )
        .non_null(
            "Asserts",
            unit_conditions_build_json(&u.asserts, assert_type_to_string),
        )
        .non_null(
            "Triggers",
            unit_dependencies_build_json(m, idx, D::Triggers),
        )
        .non_null(
            "TriggeredBy",
            unit_dependencies_build_json(m, idx, D::TriggeredBy),
        )
        .string_non_empty("AccessSELinuxContext", u.access_selinux_context.as_deref())
        .string_non_empty("FragmentPath", u.fragment_path.as_deref())
        .string_non_empty("SourcePath", u.source_path.as_deref())
        .strv_non_empty("DropInPaths", &u.dropin_paths)
        .string_non_empty("UnitFilePreset", preset.map(PresetAction::as_str))
        .boolean("Transient", u.transient)
        .boolean("Perpetual", u.perpetual)
        .boolean("DebugInvocation", u.debug_invocation)
        .non_null("CGroup", unit_cgroup_context_build_json(m, idx))
        .non_null("Exec", unit_exec_context_build_json(m, idx)?)
        .non_null(
            "Kill",
            unit_kill_context_build_json(u.kill_context.as_deref()),
        );

    let type_specific: Option<fn(&Manager, UnitIdx) -> Result<Value>> = match u.unit_type() {
        UnitType::Automount => Some(automount_context_build_json),
        UnitType::Mount => Some(mount_context_build_json),
        UnitType::Path => Some(path_context_build_json),
        UnitType::Scope => Some(scope_context_build_json),
        UnitType::Service => Some(service_context_build_json),
        UnitType::Socket => Some(socket_context_build_json),
        UnitType::Swap => Some(swap_context_build_json),
        UnitType::Timer => Some(timer_context_build_json),
        UnitType::Target | UnitType::Device | UnitType::Slice => None,
    };
    if let Some(f) = type_specific {
        b = b.non_null(u.unit_type().capitalized(), f(m, idx)?);
    }
    Ok(b.build())
}

fn can_clean_build_json(m: &mut Manager, u: UnitIdx) -> Result<Value> {
    let mask = unit_can_clean(m, u)
        .map_err(|e| log_debug_errno!(e, "Failed to check if unit can be cleaned"))?;
    let directories = ExecDirectoryType::ALL
        .iter()
        .filter(|t| mask.contains(ExecCleanMask::from_bits_truncate(1 << **t as u32)))
        .map(|t| exec_resource_type_to_string(*t));
    let fdstore = mask.contains(ExecCleanMask::FDSTORE).then_some("fdstore");
    Ok(list_build_json(directories.chain(fdstore), Value::from))
}

fn markers_build_json(markers: u32) -> Value {
    let set = UnitMarker::ALL
        .iter()
        .filter(|marker| markers & 1 << **marker as u32 != 0);
    list_build_json(set, |marker| Value::from(marker.as_str()))
}

fn activation_details_build_json(details: Option<&ActivationDetails>) -> Value {
    let Some(details) = details else {
        return Value::Null;
    };
    list_build_json(activation_details_append_pair(details), |(key, value)| {
        Builder::new().pair("type", key).pair("name", value).build()
    })
}

/// The state of the unit.
pub fn unit_runtime_build_json(m: &mut Manager, idx: UnitIdx) -> Result<Value> {
    // Most of these keep their result for the next time.
    let unit_file_state = unit_get_unit_file_state(m, idx);
    let can_reload = unit_can_reload(m, idx);
    let can_clean = can_clean_build_json(m, idx)?;
    let can_live_mount = unit_can_live_mount(m, idx).is_ok();
    let need_daemon_reload = unit_need_daemon_reload(m, idx);
    let cgroup = unit_cgroup_runtime_build_json(m, idx)?;
    let m = &*m;
    let u = &m[idx];

    let b = Builder::new()
        .string_non_empty(
            "Following",
            unit_following(m, idx).map(|f| m[f].id.as_str()),
        )
        .string("LoadState", u.load_state.as_str())
        .string("ActiveState", unit_active_state(m, idx).as_str())
        .string("FreezerState", u.freezer_state.as_str())
        .string("SubState", unit_sub_state_to_string(m, idx))
        .string_non_empty("UnitFileState", unit_file_state.map(UnitFileState::as_str))
        .dual_timestamp_non_null("StateChangeTimestamp", &u.state_change_timestamp)
        .dual_timestamp_non_null("ActiveEnterTimestamp", &u.active_enter_timestamp)
        .dual_timestamp_non_null("ActiveExitTimestamp", &u.active_exit_timestamp)
        .dual_timestamp_non_null("InactiveEnterTimestamp", &u.inactive_enter_timestamp)
        .dual_timestamp_non_null("InactiveExitTimestamp", &u.inactive_exit_timestamp)
        .boolean("CanStart", unit_can_start_refuse_manual(m, idx))
        .boolean("CanStop", unit_can_stop_refuse_manual(m, idx))
        .boolean("CanReload", can_reload)
        .boolean("CanIsolate", unit_can_isolate_refuse_manual(m, idx))
        .non_null("CanClean", can_clean)
        .boolean("CanFreeze", unit_can_freeze(m, idx))
        .boolean("CanLiveMount", can_live_mount)
        .unsigned_non_zero("JobId", u.job.map_or(0, |j| m[j].id))
        .boolean("NeedDaemonReload", need_daemon_reload)
        .boolean("ConditionResult", u.condition_result)
        .boolean("AssertResult", u.assert_result)
        .dual_timestamp_non_null("ConditionTimestamp", &u.condition_timestamp)
        .dual_timestamp_non_null("AssertTimestamp", &u.assert_timestamp)
        .pair_condition(
            !u.invocation_id.is_null(),
            "InvocationID",
            json::uuid(&u.invocation_id.bytes),
        )
        .non_null("Markers", markers_build_json(u.markers))
        .non_null(
            "ActivationDetails",
            activation_details_build_json(u.activation_details.as_ref()),
        )
        .non_null("CGroup", cgroup);

    let type_specific: Option<fn(&Manager, UnitIdx) -> Result<Value>> = match u.unit_type() {
        UnitType::Automount => Some(automount_runtime_build_json),
        UnitType::Mount => Some(mount_runtime_build_json),
        UnitType::Path => Some(path_runtime_build_json),
        UnitType::Scope => Some(scope_runtime_build_json),
        UnitType::Service => Some(service_runtime_build_json),
        UnitType::Socket => Some(socket_runtime_build_json),
        UnitType::Swap => Some(swap_runtime_build_json),
        UnitType::Timer => Some(timer_runtime_build_json),
        UnitType::Target | UnitType::Device | UnitType::Slice => None,
    };
    Ok(match type_specific {
        Some(f) => b.non_null(u.unit_type().capitalized(), f(m, idx)?),
        None => b,
    }
    .build())
}

fn unit_build_json(m: &mut Manager, u: UnitIdx) -> Result<Builder> {
    let context = unit_context_build_json(m, u)?;
    Ok(Builder::new()
        .pair("context", context)
        .pair("runtime", unit_runtime_build_json(m, u)?))
}

fn list_unit_one(m: &mut Manager, link: &VarlinkLink, u: UnitIdx) -> Result {
    link.reply(unit_build_json(m, u)?)
}

fn lookup_unit_by_pidref(m: &Manager, link: &VarlinkLink, pidref: &PidRef) -> Result<UnitIdx> {
    let peer;
    let pidref = if pidref_is_automatic(pidref) {
        (peer, _) = varlink_get_peer_pidref(link)
            .map_err(|e| log_debug_errno!(e, "Failed to get peer pidref"))?;
        &peer
    } else if pidref_is_set(pidref) {
        pidref
    } else {
        return Err(Errno::EINVAL);
    };
    manager_get_unit_by_pidref(m, pidref).ok_or(Errno::ESRCH)
}

fn load_unit_and_check(m: &mut Manager, link: &VarlinkLink, name: &str) -> Result<UnitIdx> {
    let u = manager_load_unit(m, Some(name), None).map_err(|e| e.errno())?;

    // That gives us an object whether or not there is such a unit.
    match m[u].load_state {
        UnitLoadState::NotFound | UnitLoadState::Stub | UnitLoadState::Merged => {
            varlink_error_sent(link.error(VARLINK_ERROR_UNIT_NO_SUCH_UNIT, Value::Null))
        }
        UnitLoadState::BadSetting => {
            varlink_error_sent(link.error("io.systemd.Unit.UnitError", Value::Null))
        }
        UnitLoadState::Error => {
            // Upstream sends its negative errno, and its error ID in place of the name.
            let e = m[u].load_error.map_or(0, |e| -(e as i32));
            varlink_error_sent(
                link.error(
                    ERROR_SYSTEM,
                    Builder::new()
                        .string("origin", "linux")
                        .integer("errno", e)
                        .string("errnoName", "io.systemd.Unit.UnitError"),
                ),
            )
        }
        UnitLoadState::Masked => {
            varlink_error_sent(link.error("io.systemd.Unit.UnitMasked", Value::Null))
        }
        _ => Ok(u),
    }
}

#[derive(Default)]
struct UnitLookupParameters {
    name: Option<String>,
    cgroup: Option<String>,
    pidref: PidRef,
    invocation_id: Id128,
}

fn varlink_error_no_such_unit<T>(link: &VarlinkLink, name: Option<&str>) -> Result<T> {
    varlink_error_sent(link.error(
        VARLINK_ERROR_UNIT_NO_SUCH_UNIT,
        Builder::new().string_non_empty("parameter", name),
    ))
}

fn varlink_error_conflict_lookup_parameters<T>(
    link: &VarlinkLink,
    p: &UnitLookupParameters,
) -> Result<T> {
    let pid = match &p.pidref {
        p if pidref_is_automatic(p) => 0,
        p if pidref_is_set(p) => p.pid,
        _ => -1,
    };
    log_debug!(
        "Unit lookup by parameters name='{}' pid='{pid}' cgroup='{}' invocationID='{}' resulted in multiple different units.",
        p.name.as_deref().unwrap_or("(null)"),
        p.cgroup.as_deref().unwrap_or("(null)"),
        if p.invocation_id.is_null() {
            String::new()
        } else {
            p.invocation_id.to_uuid_string()
        }
    );
    varlink_error_no_such_unit(link, None)
}

/// `None` if there is nothing to look for.
fn lookup_unit_by_parameters(
    m: &mut Manager,
    link: &VarlinkLink,
    p: &UnitLookupParameters,
) -> Result<Option<UnitIdx>> {
    let mut unit = None;
    if let Some(name) = &p.name {
        unit = Some(load_unit_and_check(m, link, name)?);
    }

    if pidref_is_set_or_automatic(&p.pidref) {
        let found = match lookup_unit_by_pidref(m, link, &p.pidref) {
            Err(Errno::EINVAL) => {
                return varlink_error_sent(link.error_invalid_parameter_name("pid"));
            }
            Err(Errno::ESRCH) => return varlink_error_no_such_unit(link, Some("pid")),
            r => r?,
        };
        if unit.is_some_and(|u| u != found) {
            return varlink_error_conflict_lookup_parameters(link, p);
        }
        unit = Some(found);
    }

    if let Some(cgroup) = &p.cgroup {
        if !path_is_absolute(cgroup) || !path_is_normalized(cgroup) {
            return varlink_error_sent(link.error_invalid_parameter_name("cgroup"));
        }
        let Some(found) = manager_get_unit_by_cgroup(m, cgroup) else {
            return varlink_error_no_such_unit(link, Some("cgroup"));
        };
        if unit.is_some_and(|u| u != found) {
            return varlink_error_conflict_lookup_parameters(link, p);
        }
        unit = Some(found);
    }

    if !p.invocation_id.is_null() {
        let Some(&found) = m.units_by_invocation_id.get(&p.invocation_id) else {
            return varlink_error_no_such_unit(link, Some("invocationID"));
        };
        if unit.is_some_and(|u| u != found) {
            return varlink_error_conflict_lookup_parameters(link, p);
        }
        unit = Some(found);
    }
    Ok(unit)
}

fn list_unit_one_with_selinux_access_check(
    m: &mut Manager,
    link: &VarlinkLink,
    u: UnitIdx,
) -> Result {
    if mac_selinux_unit_access_check_varlink!(m, u, link, "status").is_err() {
        return link.error(ERROR_PERMISSION_DENIED, Value::Null);
    }
    list_unit_one(m, link, u)
}

pub fn vl_method_list_units(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<UnitLookupParameters>] = dispatch_table! { UnitLookupParameters;
        "name",         VariantType::String, json::dispatch_unit_name, name,          0;
        // 0 stands for the client itself.
        "pid",          _,                   json::dispatch_pidref,    pidref,        json::RELAX;
        "cgroup",       VariantType::String, json::dispatch_path,      cgroup,        json::STRICT;
        "invocationID", VariantType::String, json::dispatch_id128,     invocation_id, 0;
    };
    let mut p = UnitLookupParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if let Some(u) = lookup_unit_by_parameters(m, link, &p)? {
        return list_unit_one_with_selinux_access_check(m, link, u);
    }

    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, Value::Null);
    }
    link.set_sentinel(Some(VARLINK_ERROR_UNIT_NO_SUCH_UNIT))?;
    for u in m.all_units() {
        if mac_selinux_unit_access_check_varlink!(m, u, link, "status").is_ok() {
            list_unit_one(m, link, u)?;
        }
    }
    Ok(())
}

pub fn varlink_unit_queue_job_one(
    m: &mut Manager,
    u: UnitIdx,
    mut kind: JobType,
    mode: sd_basic::unit_def::JobMode,
    reload_if_possible: bool,
) -> std::result::Result<JobIdx, sd_bus::Error> {
    unit_queue_job_check_and_mangle_type(m, u, &mut kind, reload_if_possible)?;
    let j = manager_add_job(m, kind, u, mode)?.ok_or(Errno::ENOENT)?;

    // The announcement of the job has to come before our reply.
    bus_job_send_pending_change_signal(m, j, true);
    Ok(j)
}

pub fn varlink_unit_send_change_signal(m: &mut Manager, u: UnitIdx) {
    if let Some(link) = m[u].varlink_unit_change.clone()
        && let Ok(runtime) = unit_runtime_build_json(m, u)
    {
        let _ = link.notify(Builder::new().pair("runtime", runtime));
    }
}

pub fn varlink_job_send_change_signal(m: &mut Manager, j: JobIdx) {
    if m[j].varlink_notify_job_changes
        && let Some(link) = &m[j].varlink
    {
        let _ = link.notify(Builder::new().pair("job", job_build_json(m, j)));
    }
}

/// Sends the final reply, which completes the method call.
pub fn varlink_job_send_removed_signal(m: &mut Manager, j: JobIdx) {
    let Some(link) = m[j].varlink.take() else {
        return;
    };
    let u = m[j].unit;
    if let Ok(v) = unit_build_json(m, u) {
        let _ = link.reply(v.pair("job", job_build_json(m, j)));
    }
    m[u].varlink_unit_change = None;
}

#[derive(Default)]
struct UnitProperties {
    /// Known, but not to be set.
    unsupported_property: Option<String>,
    /// The bits to set, and those that are replaced.
    markers: Option<(u32, u32)>,
}

#[derive(Default)]
struct UnitSetPropertiesParameters {
    name: Option<String>,
    runtime: bool,
    properties: UnitProperties,
}

fn parse_unit_markers(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    markers: &mut Option<(u32, u32)>,
) -> Result {
    let refuse = |message: std::fmt::Arguments<'_>, e: Errno| {
        json::json_log(flags, message);
        Err(e)
    };
    let (mut some_plus_minus, mut some_absolute) = (false, false);
    let (mut settings, mut mask) = (0, 0);

    let words = v.as_array().map_or(&[][..], Vec::as_slice);
    for e in words {
        let Some(word) = e.as_str() else {
            return refuse(
                format_args!("Marker is not an array of strings."),
                Errno::EINVAL,
            );
        };
        match parse_unit_marker(word, &mut settings, &mut mask) {
            Ok(true) => some_plus_minus = true,
            Ok(false) => some_absolute = true,
            Err(e) => return refuse(format_args!("Failed to parse marker '{word}'."), e),
        }
    }
    if some_plus_minus && some_absolute {
        return refuse(
            format_args!("Absolute and non-absolute markers in the same setting."),
            Errno::EINVAL,
        );
    }
    if some_absolute || words.is_empty() {
        mask = u32::MAX;
    }
    *markers = Some((settings, mask));
    Ok(())
}

fn unit_dispatch_properties(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    p: &mut UnitProperties,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<UnitProperties>] = dispatch_table! { UnitProperties;
        "Markers", VariantType::Array, parse_unit_markers, markers, 0;
    };
    json::dispatch(v, DISPATCH_TABLE, flags, p).map_err(|e| {
        if e.errno == Errno::EADDRNOTAVAIL {
            p.unsupported_property = e.bad_field;
        }
        e.errno
    })?;
    Ok(())
}

pub fn vl_method_set_unit_properties(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<UnitSetPropertiesParameters>] = dispatch_table! {
        UnitSetPropertiesParameters;
        "name",       VariantType::String,  json::dispatch_unit_name, name,       json::MANDATORY;
        "runtime",    VariantType::Boolean, json::dispatch_bool,      runtime,    json::MANDATORY;
        "properties", VariantType::Object,  unit_dispatch_properties, properties, json::MANDATORY;
    };
    let mut p = UnitSetPropertiesParameters::default();
    if let Err(e) = json::dispatch(parameters, DISPATCH_TABLE, DispatchFlags::empty(), &mut p) {
        // Something that exists but cannot be set gets an error of its own.
        if e.bad_field.as_deref() == Some("properties") && e.errno == Errno::EADDRNOTAVAIL {
            return link.error(
                VARLINK_ERROR_UNIT_PROPERTY_NOT_SUPPORTED,
                Builder::new().non_null("property", p.properties.unsupported_property),
            );
        }
        return match &e.bad_field {
            Some(bad_field) => link.error_invalid_parameter_name(bad_field),
            None => Err(e.errno),
        };
    }

    // There are only markers so far, which are not a setting that could be kept.
    if !p.runtime {
        return link.error(
            VARLINK_ERROR_UNIT_PROPERTY_NOT_SUPPORTED,
            Builder::new().string("property", "runtime"),
        );
    }

    let u = load_unit_and_check(m, link, p.name.as_deref().unwrap_or_default())?;
    if mac_selinux_unit_access_check_varlink!(m, u, link, "start").is_err() {
        return link.error(ERROR_PERMISSION_DENIED, Value::Null);
    }
    if !varlink_verify_polkit_async(m, link, "org.freedesktop.systemd1.manage-units", &[])? {
        return Ok(());
    }

    if let Some((markers, mask)) = p.properties.markers {
        m[u].markers = unit_normalize_markers(m[u].markers & !mask, markers);
    }
    link.reply(Value::Null)
}
