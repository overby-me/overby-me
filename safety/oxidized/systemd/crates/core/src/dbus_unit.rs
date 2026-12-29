//! `src/core/dbus-unit.c`: what the objects of all units have in common, and the signals about them.

use std::collections::HashSet;

use bitflags::bitflags;
use indexmap::IndexSet;
use sd_basic::cgroup_util::{
    CGroupFlags, cg_enumerate_processes, cg_enumerate_subgroups, cg_pidref_get_path,
    cg_read_pidref, cg_read_subgroup,
};
use sd_basic::condition::{
    Condition, ConditionResult, ConditionToString, assert_type_from_string, assert_type_to_string,
    condition_takes_path, condition_type_from_string, condition_type_to_string,
};
use sd_basic::cpu_set_util::cpu_set_to_dbus;
use sd_basic::errno::strerror;
use sd_basic::namespace_util::process_is_owned_by_uid;
use sd_basic::path_util::{
    empty_to_root, path_is_absolute, path_is_normalized, path_is_valid, path_join, path_simplify,
};
use sd_basic::pidref::{PidRef, pidref_equal, pidref_set_pid};
use sd_basic::process_util::{ProcessCmdlineFlags, pidref_get_cmdline, pidref_is_kernel_thread};
use sd_basic::signal_util::{signal_to_string, signal_valid};
use sd_basic::special::SPECIAL_INIT_SCOPE;
use sd_basic::unit_def::{
    ExecDirectoryType, JobMode, UnitDependency, UnitLoadState, UnitMarker, UnitType,
};
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::web_util::documentation_url_is_valid;
use sd_basic::{Errno, log_debug_errno, log_warning_errno};
use sd_bus::bus_creds::{SD_BUS_CREDS_EUID, SD_BUS_CREDS_PID, SD_BUS_CREDS_PIDFD};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_HIDDEN as HIDDEN, SD_BUS_VTABLE_PROPERTY_CONST as CONST,
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_STRUCT, SD_BUS_TYPE_VARIANT};
use sd_bus::bus_util::bus_creds_get_pidref;
use sd_bus::names::*;
use sd_bus::{Bus, BusResult, Error, Message, ObjectPath};

use crate::cgroup::*;
use crate::dbus::{
    BusTrackOwner, bus_foreach_bus, bus_track_add_name, bus_track_add_sender, bus_track_new,
    bus_track_remove_sender,
};
use crate::dbus_job::{bus_job_send_pending_change_signal, bus_job_track_sender};
use crate::dbus_util::*;
use crate::emergency_action::{EmergencyAction, parse_emergency_action};
use crate::execute::{ExecCleanMask, exec_clean_mask_from_string, exec_resource_type_to_string};
use crate::job::{JobIdx, JobType, job_dbus_path, job_type_to_access_method};
use crate::kill::KillWhom;
use crate::manager::{Manager, manager_add_job_full, manager_load_unit_prepare};
use crate::selinux_access::mac_selinux_unit_access_check;
use crate::transaction::TransactionAddFlags;
use crate::unit::*;

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

// Properties

fn property_get_can_clean(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let mask = unit_can_clean(m, u)?;
    let types = ExecDirectoryType::ALL
        .iter()
        .filter(|t| mask.bits() & 1 << **t as u32 != 0);
    let mut l: Vec<_> = types.map(|t| exec_resource_type_to_string(*t)).collect();
    if mask.contains(ExecCleanMask::FDSTORE) {
        l.push("fdstore");
    }
    Ok(reply.append(&l)?)
}

fn property_get_names(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let names: Vec<_> = std::iter::once(&m[u].id).chain(&m[u].aliases).collect();
    Ok(reply.append(&names)?)
}

fn property_get_dependencies(
    m: &Manager,
    u: UnitIdx,
    reply: &mut Message,
    d: UnitDependency,
) -> BusResult {
    let others: Vec<_> = m[u]
        .dependencies
        .get(&d)
        .into_iter()
        .flat_map(|l| l.keys())
        .map(|o| &m[*o].id)
        .collect();
    Ok(reply.append(&others)?)
}

fn property_get_mounts_for(
    m: &Manager,
    u: UnitIdx,
    reply: &mut Message,
    t: UnitMountDependencyType,
) -> BusResult {
    let paths: Vec<_> = m[u].mounts_for[t as usize].keys().collect();
    Ok(reply.append(&paths)?)
}

fn property_get_job(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let (id, path) = m[u]
        .job
        .map_or_else(|| (0, "/".into()), |j| (m[j].id, job_dbus_path(&m[j])));
    Ok(reply.append(&(id, ObjectPath::new(path)))?)
}

fn property_get_conditions(
    reply: &mut Message,
    list: &[Condition],
    to_string: ConditionToString,
) -> BusResult {
    let l: Vec<_> = list
        .iter()
        .map(|c| {
            let tristate = match c.result {
                ConditionResult::Untested => 0,
                ConditionResult::Succeeded => 1,
                ConditionResult::Failed | ConditionResult::Error => -1,
            };
            (
                to_string(c.condition_type),
                c.trigger,
                c.negate,
                c.parameter.as_str(),
                tristate,
            )
        })
        .collect();
    Ok(reply.append(&l)?)
}

fn property_get_load_error(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let (name, message) = bus_unit_validate_load_state(m, u)
        .map_or_else(|e| (e.name, e.message), |()| Default::default());
    Ok(reply.append(&(name, message))?)
}

fn property_get_markers(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let markers = m[u].markers;
    let l: Vec<_> = UnitMarker::ALL
        .iter()
        .filter(|x| markers & 1 << **x as u32 != 0)
        .map(|x| x.as_str())
        .collect();
    Ok(reply.append(&l)?)
}

fn property_get_refs(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let l = m[u]
        .bus_track
        .as_ref()
        .map_or_else(Vec::new, |t| t.to_strv());
    Ok(reply.append(&l)?)
}

// Methods

const NO_POLKIT_MESSAGE: Option<&str> = None;

fn polkit_message_for_job(t: JobType) -> Option<&'static str> {
    Some(match t {
        JobType::Start => "Authentication is required to start '$(unit)'.",
        JobType::Stop => "Authentication is required to stop '$(unit)'.",
        JobType::Reload => "Authentication is required to reload '$(unit)'.",
        JobType::Restart | JobType::TryRestart => {
            "Authentication is required to restart '$(unit)'."
        }
        _ => return None,
    })
}

fn parse_job_mode(s: &str) -> BusResult<JobMode> {
    JobMode::from_string(s).ok_or_else(|| invalid_args(format!("Job mode {s} invalid")))
}

/// For methods that enqueue one job, with the mode as their argument.
pub fn bus_unit_method_start_generic(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    job_type: JobType,
    reload_if_possible: bool,
) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, job_type_to_access_method(job_type))?;

    let mode = parse_job_mode(message.read()?)?;
    let verb = format!(
        "{}{job_type}",
        if reload_if_possible { "reload-or-" } else { "" }
    );

    if message.is_method_call(None, Some("StartUnitWithFlags")) {
        // For clients to find out what this version supports, which is nothing yet.
        let input_flags: u64 = message.read()?;
        if input_flags != 0 {
            return Err(invalid_args(format!(
                "Invalid 'flags' parameter '{input_flags}'"
            )));
        }
    }

    if !bus_verify_manage_units_async_full(m, u, &verb, polkit_message_for_job(job_type), message)?
    {
        return Ok(());
    }

    let flags = if reload_if_possible {
        BusUnitQueueFlags::RELOAD_IF_POSSIBLE
    } else {
        BusUnitQueueFlags::empty()
    };
    bus_unit_queue_job(m, u, message, job_type, mode, flags)
}

/// Returns the type, and whether to reload if the unit supports that.
pub fn bus_unit_parse_job_type(s: &str) -> BusResult<(JobType, bool)> {
    Ok(match s {
        "reload-or-restart" => (JobType::Restart, true),
        "reload-or-try-restart" => (JobType::TryRestart, true),
        _ => (
            JobType::from_string(s).ok_or_else(|| invalid_args(format!("Job type {s} invalid")))?,
            false,
        ),
    })
}

pub fn bus_unit_method_enqueue_job(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    let (jtype, smode): (&str, &str) = message.read_args()?;
    let (t, reload_if_possible) = bus_unit_parse_job_type(jtype)?;
    let mut flags = BusUnitQueueFlags::VERBOSE_REPLY;
    if reload_if_possible {
        flags |= BusUnitQueueFlags::RELOAD_IF_POSSIBLE;
    }
    let mode = parse_job_mode(smode)?;

    mac_selinux_unit_access_check!(m, u, message, job_type_to_access_method(t))?;
    if !bus_verify_manage_units_async_full(m, u, jtype, polkit_message_for_job(t), message)? {
        return Ok(());
    }
    bus_unit_queue_job(m, u, message, t, mode, flags)
}

fn parse_kill_whom(s: &str, default: KillWhom) -> BusResult<KillWhom> {
    if s.is_empty() {
        return Ok(default);
    }
    KillWhom::from_string(s).ok_or_else(|| invalid_args(format!("Invalid whom argument: {s}")))
}

pub fn bus_unit_method_kill(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "stop")?;

    let (swhom, signo): (&str, i32) = message.read_args()?;
    let (code, value) = if message
        .member()
        .is_some_and(|s| s.starts_with("QueueSignal"))
    {
        (libc::SI_QUEUE, message.read()?)
    } else {
        (libc::SI_USER, 0)
    };
    let whom = parse_kill_whom(swhom, KillWhom::All)?;

    if !signal_valid(signo) {
        return Err(invalid_args("Signal number out of range."));
    }
    if code == libc::SI_QUEUE && !(libc::SIGRTMIN()..=libc::SIGRTMAX()).contains(&signo) {
        return Err(invalid_args(format!(
            "Value parameter only accepted for realtime signals (SIGRTMIN…SIGRTMAX), refusing for signal SIG{}.",
            signal_to_string(signo)
        )));
    }

    if !bus_verify_manage_units_async_full(
        m,
        u,
        "kill",
        "Authentication is required to send a UNIX signal to the processes of '$(unit)'.",
        message,
    )? {
        return Ok(());
    }

    unit_kill(m, u, whom, None, signo, code, value)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_unit_method_kill_subgroup(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "stop")?;

    let (swhom, subgroup, signo): (&str, &str, i32) = message.read_args()?;
    let whom = parse_kill_whom(swhom, KillWhom::Cgroup)?;

    let subgroup = Some(subgroup).filter(|s| !s.is_empty());
    if let Some(subgroup) = subgroup {
        if !path_is_normalized(subgroup) {
            return Err(invalid_args("Specified cgroup sub-path is not valid."));
        }
        if !matches!(whom, KillWhom::Cgroup | KillWhom::CgroupFail) {
            return Err(invalid_args(
                "Subgroup can only be specified in combination with 'cgroup' or 'cgroup-fail'.",
            ));
        }
    }

    if !signal_valid(signo) {
        return Err(invalid_args("Signal number out of range."));
    }

    if !bus_verify_manage_units_async_full(
        m,
        u,
        "kill-subgroup",
        "Authentication is required to send a UNIX signal to the processes of subgroup of '$(unit)'.",
        message,
    )? {
        return Ok(());
    }

    unit_kill(m, u, whom, subgroup, signo, libc::SI_USER, 0)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_unit_method_reset_failed(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "reload")?;
    if !bus_verify_manage_units_async_full(
        m,
        u,
        "reset-failed",
        "Authentication is required to reset the \"failed\" state of '$(unit)'.",
        message,
    )? {
        return Ok(());
    }

    unit_reset_failed(m, u);
    Ok(message.reply_method_return(&())?)
}

pub fn bus_unit_method_set_properties(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "start")?;

    let runtime: bool = message.read()?;
    if !bus_verify_manage_units_async_full(
        m,
        u,
        "set-property",
        "Authentication is required to set properties on '$(unit)'.",
        message,
    )? {
        return Ok(());
    }

    let flags = if runtime {
        UnitWriteFlags::RUNTIME
    } else {
        UnitWriteFlags::PERSISTENT
    };
    bus_unit_set_properties(m, u, message, flags, true)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_unit_method_ref(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "start")?;
    if !bus_verify_manage_units_async_full(m, u, "ref", NO_POLKIT_MESSAGE, message)? {
        return Ok(());
    }

    bus_unit_track_add_sender(m, u, message)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_unit_method_unref(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    match bus_unit_track_remove_sender(m, u, message) {
        Err(Errno::EUNATCH) => Err(Error::new(
            BUS_ERROR_NOT_REFERENCED,
            "Unit has not been referenced yet.",
        )),
        r => {
            r?;
            Ok(message.reply_method_return(&())?)
        }
    }
}

pub fn bus_unit_method_clean(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "stop")?;

    let mut mask = ExecCleanMask::empty();
    for i in message.read::<Vec<&str>>()? {
        mask |= exec_clean_mask_from_string(i)
            .ok_or_else(|| invalid_args(format!("Invalid resource type: {i}")))?;
    }

    if !bus_verify_manage_units_async_full(
        m,
        u,
        "clean",
        "Authentication is required to delete files and directories associated with '$(unit)'.",
        message,
    )? {
        return Ok(());
    }

    unit_clean(m, u, mask).map_err(|e| match e {
        Errno::EOPNOTSUPP => Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            format!("Unit '{}' does not support cleaning.", m[u].id),
        ),
        Errno::EUNATCH => Error::new(BUS_ERROR_NOTHING_TO_CLEAN, "No matching resources found."),
        Errno::EBUSY => Error::new(
            BUS_ERROR_UNIT_BUSY,
            "Unit is not inactive or has pending job.",
        ),
        e => e.into(),
    })?;
    Ok(message.reply_method_return(&())?)
}

fn bus_unit_method_freezer_generic(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    action: FreezerAction,
) -> BusResult {
    let perm = if action == FreezerAction::Freeze {
        "stop"
    } else {
        "start"
    };
    mac_selinux_unit_access_check!(m, u, message, perm)?;
    if !bus_verify_manage_units_async_full(
        m,
        u,
        perm,
        "Authentication is required to freeze or thaw the processes of '$(unit)' unit.",
        message,
    )? {
        return Ok(());
    }

    let reply_later = unit_freezer_action(m, u, action).map_err(|e| match e {
        Errno::EOPNOTSUPP => Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Unit does not support freeze/thaw",
        ),
        Errno::EBUSY => Error::new(BUS_ERROR_UNIT_BUSY, "Unit has a pending job"),
        Errno::EHOSTDOWN => Error::new(BUS_ERROR_UNIT_INACTIVE, "Unit is not active"),
        Errno::EALREADY => Error::new(
            BUS_ERROR_UNIT_BUSY,
            "Previously requested freezer operation for unit is still in progress",
        ),
        Errno::EDEADLK => Error::new(
            BUS_ERROR_FROZEN_BY_PARENT,
            "Unit is frozen by a parent slice",
        ),
        e => e.into(),
    })?;

    if m[u].pending_freezer_invocation.is_some() {
        let _ = bus_unit_send_pending_freezer_message(m, u, true);
    }
    m[u].pending_freezer_invocation = Some(message.clone());

    if !reply_later {
        bus_unit_send_pending_freezer_message(m, u, false)?;
    }
    Ok(())
}

pub fn bus_unit_method_thaw(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    bus_unit_method_freezer_generic(m, u, message, FreezerAction::Thaw)
}

pub fn bus_unit_method_freeze(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    bus_unit_method_freezer_generic(m, u, message, FreezerAction::Freeze)
}

macro_rules! dependencies_property {
    ($d:ident) => {
        unit_property!(
            UnitDependency::$d.as_str(),
            "as",
            |m, u, reply| property_get_dependencies(m, u, reply, UnitDependency::$d),
            CONST
        )
    };
}

macro_rules! start_method {
    ($name:literal, $t:ident, $reload_if_possible:literal) => {
        unit_method!(
            $name,
            [("s", "mode")],
            [("o", "job")],
            |m, u, message| bus_unit_method_start_generic(
                m,
                u,
                message,
                JobType::$t,
                $reload_if_possible
            ),
            UNPRIVILEGED
        )
    };
}

pub static BUS_UNIT_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!("Id", "s", |m, u| m[u].id, CONST),
        unit_property!("Names", "as", property_get_names, CONST),
        unit_property!(
            "Following",
            "s",
            |m, u| unit_following(m, u).map(|f| &m[f].id),
            0
        ),
        dependencies_property!(Requires),
        dependencies_property!(Requisite),
        dependencies_property!(Wants),
        dependencies_property!(BindsTo),
        dependencies_property!(PartOf),
        dependencies_property!(Upholds),
        dependencies_property!(RequiredBy),
        dependencies_property!(RequisiteOf),
        dependencies_property!(WantedBy),
        dependencies_property!(BoundBy),
        dependencies_property!(UpheldBy),
        dependencies_property!(ConsistsOf),
        dependencies_property!(Conflicts),
        dependencies_property!(ConflictedBy),
        dependencies_property!(Before),
        dependencies_property!(After),
        dependencies_property!(OnSuccess),
        dependencies_property!(OnSuccessOf),
        dependencies_property!(OnFailure),
        dependencies_property!(OnFailureOf),
        dependencies_property!(Triggers),
        dependencies_property!(TriggeredBy),
        dependencies_property!(PropagatesReloadTo),
        dependencies_property!(ReloadPropagatedFrom),
        dependencies_property!(PropagatesStopTo),
        dependencies_property!(StopPropagatedFrom),
        dependencies_property!(JoinsNamespaceOf),
        dependencies_property!(SliceOf),
        unit_property!(
            "RequiresMountsFor",
            "as",
            |m, u, reply| property_get_mounts_for(m, u, reply, UnitMountDependencyType::Requires),
            CONST
        ),
        unit_property!(
            "WantsMountsFor",
            "as",
            |m, u, reply| property_get_mounts_for(m, u, reply, UnitMountDependencyType::Wants),
            CONST
        ),
        unit_property!("Documentation", "as", |m, u| m[u].documentation, CONST),
        unit_property!("Description", "s", |m, u| unit_description(m, u), CONST),
        unit_property!(
            "AccessSELinuxContext",
            "s",
            |m, u| m[u].access_selinux_context,
            CONST
        ),
        unit_property!("LoadState", "s", |m, u| m[u].load_state.as_str(), CONST),
        unit_property!(
            "ActiveState",
            "s",
            |m, u| unit_active_state(m, u).as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "FreezerState",
            "s",
            |m, u| m[u].freezer_state.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "SubState",
            "s",
            |m, u| unit_sub_state_to_string(m, u),
            EMITS_CHANGE
        ),
        unit_property!("FragmentPath", "s", |m, u| m[u].fragment_path, CONST),
        unit_property!("SourcePath", "s", |m, u| m[u].source_path, CONST),
        unit_property!("DropInPaths", "as", |m, u| m[u].dropin_paths, CONST),
        unit_property!(
            "UnitFileState",
            "s",
            |m, u| unit_get_unit_file_state(m, u).map(|s| s.as_str()),
            0
        ),
        unit_property!(
            "UnitFilePreset",
            "s",
            |m, u| unit_get_unit_file_preset(m, u).map(|p| p.as_str()),
            0
        ),
        unit_property!(
            "StateChangeTimestamp",
            "t",
            |m, u| m[u].state_change_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "StateChangeTimestampMonotonic",
            "t",
            |m, u| m[u].state_change_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "InactiveExitTimestamp",
            "t",
            |m, u| m[u].inactive_exit_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "InactiveExitTimestampMonotonic",
            "t",
            |m, u| m[u].inactive_exit_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "ActiveEnterTimestamp",
            "t",
            |m, u| m[u].active_enter_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "ActiveEnterTimestampMonotonic",
            "t",
            |m, u| m[u].active_enter_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "ActiveExitTimestamp",
            "t",
            |m, u| m[u].active_exit_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "ActiveExitTimestampMonotonic",
            "t",
            |m, u| m[u].active_exit_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "InactiveEnterTimestamp",
            "t",
            |m, u| m[u].inactive_enter_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "InactiveEnterTimestampMonotonic",
            "t",
            |m, u| m[u].inactive_enter_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "CanStart",
            "b",
            |m, u| unit_can_start_refuse_manual(m, u),
            CONST
        ),
        unit_property!(
            "CanStop",
            "b",
            |m, u| unit_can_stop_refuse_manual(m, u),
            CONST
        ),
        unit_property!("CanReload", "b", |m, u| unit_can_reload(m, u), CONST),
        unit_property!(
            "CanIsolate",
            "b",
            |m, u| unit_can_isolate_refuse_manual(m, u),
            CONST
        ),
        unit_property!("CanClean", "as", property_get_can_clean, CONST),
        unit_property!("CanFreeze", "b", |m, u| unit_can_freeze(m, u), CONST),
        unit_property!(
            "CanLiveMount",
            "b",
            |m, u| unit_can_live_mount(m, u).is_ok(),
            CONST
        ),
        unit_property!("Job", "(uo)", property_get_job, EMITS_CHANGE),
        unit_property!(
            "StopWhenUnneeded",
            "b",
            |m, u| m[u].stop_when_unneeded,
            CONST
        ),
        unit_property!(
            "RefuseManualStart",
            "b",
            |m, u| m[u].refuse_manual_start,
            CONST
        ),
        unit_property!(
            "RefuseManualStop",
            "b",
            |m, u| m[u].refuse_manual_stop,
            CONST
        ),
        unit_property!("AllowIsolate", "b", |m, u| m[u].allow_isolate, CONST),
        unit_property!(
            "DefaultDependencies",
            "b",
            |m, u| m[u].default_dependencies,
            CONST
        ),
        unit_property!(
            "SurviveFinalKillSignal",
            "b",
            |m, u| m[u].survive_final_kill_signal,
            CONST
        ),
        // A misspelling that was released.
        unit_property!(
            "OnSuccesJobMode",
            "s",
            |m, u| m[u].on_success_job_mode.as_str(),
            CONST | HIDDEN
        ),
        unit_property!(
            "OnSuccessJobMode",
            "s",
            |m, u| m[u].on_success_job_mode.as_str(),
            CONST
        ),
        unit_property!(
            "OnFailureJobMode",
            "s",
            |m, u| m[u].on_failure_job_mode.as_str(),
            CONST
        ),
        unit_property!("IgnoreOnIsolate", "b", |m, u| m[u].ignore_on_isolate, CONST),
        unit_property!(
            "NeedDaemonReload",
            "b",
            |m, u| unit_need_daemon_reload(m, u),
            0
        ),
        unit_property!("Markers", "as", property_get_markers, 0),
        unit_property!("JobTimeoutUSec", "t", |m, u| m[u].job_timeout, CONST),
        unit_property!(
            "JobRunningTimeoutUSec",
            "t",
            |m, u| m[u].job_running_timeout,
            CONST
        ),
        unit_property!(
            "JobTimeoutAction",
            "s",
            |m, u| m[u].job_timeout_action.as_str(),
            CONST
        ),
        unit_property!(
            "JobTimeoutRebootArgument",
            "s",
            |m, u| m[u].job_timeout_reboot_arg,
            CONST
        ),
        unit_property!(
            "ConditionResult",
            "b",
            |m, u| m[u].condition_result,
            EMITS_CHANGE
        ),
        unit_property!("AssertResult", "b", |m, u| m[u].assert_result, EMITS_CHANGE),
        unit_property!(
            "ConditionTimestamp",
            "t",
            |m, u| m[u].condition_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "ConditionTimestampMonotonic",
            "t",
            |m, u| m[u].condition_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "AssertTimestamp",
            "t",
            |m, u| m[u].assert_timestamp.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "AssertTimestampMonotonic",
            "t",
            |m, u| m[u].assert_timestamp.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "Conditions",
            "a(sbbsi)",
            |m, u, reply| property_get_conditions(
                reply,
                &m[u].conditions,
                condition_type_to_string
            ),
            EMITS_INVALIDATION
        ),
        unit_property!(
            "Asserts",
            "a(sbbsi)",
            |m, u, reply| property_get_conditions(reply, &m[u].asserts, assert_type_to_string),
            EMITS_INVALIDATION
        ),
        unit_property!("LoadError", "(ss)", property_get_load_error, CONST),
        unit_property!("Transient", "b", |m, u| m[u].transient, CONST),
        unit_property!("Perpetual", "b", |m, u| m[u].perpetual, CONST),
        unit_property!(
            "StartLimitIntervalUSec",
            "t",
            |m, u| m[u].start_ratelimit.interval,
            CONST
        ),
        unit_property!(
            "StartLimitBurst",
            "u",
            |m, u| m[u].start_ratelimit.burst,
            CONST
        ),
        unit_property!(
            "StartLimitAction",
            "s",
            |m, u| m[u].start_limit_action.as_str(),
            CONST
        ),
        unit_property!(
            "FailureAction",
            "s",
            |m, u| m[u].failure_action.as_str(),
            CONST
        ),
        unit_property!(
            "FailureActionExitStatus",
            "i",
            |m, u| m[u].failure_action_exit_status.map_or(-1, i32::from),
            CONST
        ),
        unit_property!(
            "SuccessAction",
            "s",
            |m, u| m[u].success_action.as_str(),
            CONST
        ),
        unit_property!(
            "SuccessActionExitStatus",
            "i",
            |m, u| m[u].success_action_exit_status.map_or(-1, i32::from),
            CONST
        ),
        unit_property!("RebootArgument", "s", |m, u| m[u].reboot_arg, CONST),
        unit_property!(
            "InvocationID",
            "ay",
            |m, u, reply| bus_property_get_id128(reply, m[u].invocation_id),
            EMITS_CHANGE
        ),
        unit_property!("CollectMode", "s", |m, u| m[u].collect_mode.as_str(), CONST),
        unit_property!("Refs", "as", property_get_refs, 0),
        unit_property!(
            "ActivationDetails",
            "a(ss)",
            |m, u, reply| bus_property_get_activation_details(
                reply,
                m[u].activation_details.as_ref()
            ),
            EMITS_CHANGE
        ),
        unit_property!("DebugInvocation", "b", |m, u| m[u].debug_invocation, 0),
        start_method!("Start", Start, false),
        start_method!("Stop", Stop, false),
        start_method!("Reload", Reload, false),
        start_method!("Restart", Restart, false),
        start_method!("TryRestart", TryRestart, false),
        start_method!("ReloadOrRestart", Restart, true),
        start_method!("ReloadOrTryRestart", TryRestart, true),
        unit_method!(
            "EnqueueJob",
            [("s", "job_type"), ("s", "job_mode")],
            [
                ("u", "job_id"),
                ("o", "job_path"),
                ("s", "unit_id"),
                ("o", "unit_path"),
                ("s", "job_type"),
                ("a(uosos)", "affected_jobs")
            ],
            bus_unit_method_enqueue_job,
            UNPRIVILEGED
        ),
        unit_method!(
            "Kill",
            [("s", "whom"), ("i", "signal")],
            [],
            bus_unit_method_kill,
            UNPRIVILEGED
        ),
        // As in upstream one argument is missing here, which makes the method useless.
        unit_method!(
            "KillSubgroup",
            [("s", "subgroup"), ("i", "signal")],
            [],
            bus_unit_method_kill_subgroup,
            UNPRIVILEGED
        ),
        unit_method!(
            "QueueSignal",
            [("s", "whom"), ("i", "signal"), ("i", "value")],
            [],
            bus_unit_method_kill,
            UNPRIVILEGED
        ),
        unit_method!(
            "ResetFailed",
            [],
            [],
            bus_unit_method_reset_failed,
            UNPRIVILEGED
        ),
        unit_method!(
            "SetProperties",
            [("b", "runtime"), ("a(sv)", "properties")],
            [],
            bus_unit_method_set_properties,
            UNPRIVILEGED
        ),
        unit_method!("Ref", [], [], bus_unit_method_ref, UNPRIVILEGED),
        unit_method!("Unref", [], [], bus_unit_method_unref, UNPRIVILEGED),
        unit_method!(
            "Clean",
            [("as", "mask")],
            [],
            bus_unit_method_clean,
            UNPRIVILEGED
        ),
        unit_method!("Freeze", [], [], bus_unit_method_freeze, UNPRIVILEGED),
        unit_method!("Thaw", [], [], bus_unit_method_thaw, UNPRIVILEGED),
        // Dependency types that do not exist anymore.
        unit_property!("RequiresOverridable", "as", |_m, _u| [""; 0], HIDDEN),
        unit_property!("RequisiteOverridable", "as", |_m, _u| [""; 0], HIDDEN),
        unit_property!("RequiredByOverridable", "as", |_m, _u| [""; 0], HIDDEN),
        unit_property!("RequisiteOfOverridable", "as", |_m, _u| [""; 0], HIDDEN),
        // Former names.
        unit_property!(
            "StartLimitInterval",
            "t",
            |m, u| m[u].start_ratelimit.interval,
            CONST | HIDDEN
        ),
        unit_property!(
            "StartLimitIntervalSec",
            "t",
            |m, u| m[u].start_ratelimit.interval,
            CONST | HIDDEN
        ),
    ],
);

// Cgroups

fn property_get_available_memory(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let sz = unit_get_memory_available(m, u).unwrap_or_else(|e| {
        if e != Errno::ENODATA {
            log_unit_warning_errno!(m, u, e, "Failed to get total available memory from cgroup");
        }
        u64::MAX
    });
    Ok(reply.append(&sz)?)
}

fn property_get_current_tasks(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let cn = unit_get_tasks_current(m, u).unwrap_or_else(|e| {
        if e != Errno::ENODATA {
            log_unit_warning_errno!(m, u, e, "Failed to get pids.current attribute");
        }
        u64::MAX
    });
    Ok(reply.append(&cn)?)
}

fn property_get_cpu_usage(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let ns = unit_get_cpu_usage(m, u).unwrap_or_else(|e| {
        if e != Errno::ENODATA {
            log_unit_warning_errno!(m, u, e, "Failed to get CPU usage");
        }
        u64::MAX
    });
    Ok(reply.append(&ns)?)
}

fn append_process(
    reply: &mut Message,
    p: Option<&str>,
    pid: &PidRef,
    pids: &mut HashSet<i32>,
) -> BusResult {
    if !pids.insert(pid.pid) {
        return Ok(());
    }
    let path = match p {
        Some(p) => p.to_owned(),
        None => match cg_pidref_get_path(pid) {
            Err(Errno::ESRCH) => return Ok(()),
            r => r?,
        },
    };
    let flags = ProcessCmdlineFlags::COMM_FALLBACK | ProcessCmdlineFlags::QUOTE;
    let cmdline = pidref_get_cmdline(pid, None, flags).ok();
    Ok(reply.append(&(path, pid.pid as u32, cmdline))?)
}

fn append_cgroup(reply: &mut Message, p: &str, pids: &mut HashSet<i32>) -> BusResult {
    let mut f = match cg_enumerate_processes(p) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r?,
    };
    loop {
        // cgroup.procs cannot be read in the lower levels of a threaded subtree, and not anymore once
        // the cgroup is being removed.
        let pidref = match cg_read_pidref(&mut f, CGroupFlags::empty()) {
            Ok(None) | Err(Errno::EOPNOTSUPP | Errno::ENODEV) => break,
            Ok(Some(pidref)) => pidref,
            Err(e) => return Err(e.into()),
        };
        match pidref_is_kernel_thread(&pidref) {
            Ok(true) | Err(Errno::ESRCH) => continue,
            Ok(false) => (),
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to determine if {} is a kernel thread, assuming not",
                    pidref.pid
                );
            }
        }
        append_process(reply, Some(p), &pidref, pids)?;
    }

    let mut d = match cg_enumerate_subgroups(p) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r?,
    };
    while let Some(g) = cg_read_subgroup(&mut d)? {
        append_cgroup(reply, &path_join(&[empty_to_root(Some(p)), &g]), pids)?;
    }
    Ok(())
}

pub fn bus_unit_method_get_processes(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "status")?;

    let mut pids = HashSet::new();
    let mut reply = message.new_method_return()?;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(sus)")?;
    if let Some(path) = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|c| c.cgroup_path.as_deref())
    {
        append_cgroup(&mut reply, path, &mut pids)?;
    }

    // These may live outside of the cgroup.
    for pid in [unit_main_pid(m, u), unit_control_pid(m, u)]
        .into_iter()
        .flatten()
    {
        append_process(&mut reply, None, pid, &mut pids)?;
    }
    reply.close_container()?;
    Ok(reply.send()?)
}

fn check_subcgroup_path(path: &str) -> BusResult {
    if !path_is_absolute(path) {
        return Err(invalid_args(format!(
            "Control group path is not absolute: {path}"
        )));
    }
    if !path_is_normalized(path) {
        return Err(invalid_args(format!(
            "Control group path is not normalized: {path}"
        )));
    }
    Ok(())
}

fn getuid() -> u32 {
    // SAFETY: getuid() cannot fail.
    unsafe { libc::getuid() }
}

fn check_process_owner(pidref: &PidRef, uid: u32, whose: &str) -> BusResult {
    match process_is_owned_by_uid(pidref, uid) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::new(
            SD_BUS_ERROR_ACCESS_DENIED,
            format!("Process {} not owned by {whose} UID. Refusing.", pidref.pid),
        )),
        Err(e) => Err(Error::from_errno(
            e,
            format!(
                "Failed to check if process {} is owned by {whose} UID: {}",
                pidref.pid,
                strerror(e)
            ),
        )),
    }
}

/// Moves processes into the cgroup of the unit, or into one below it. Those that are in there already
/// stay where they are.
pub fn bus_unit_method_attach_processes(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "start")?;

    let path = Some(message.read::<&str>()?).filter(|p| !p.is_empty());
    if let Some(path) = path {
        check_subcgroup_path(path)?;
    }

    if !unit_cgroup_delegate(m, u) {
        return Err(invalid_args(
            "Process migration not available on non-delegated units.",
        ));
    }
    if unit_active_state(m, u).is_inactive_or_failed() {
        return Err(invalid_args("Unit is not active, refusing."));
    }

    let creds =
        message.query_sender_creds(SD_BUS_CREDS_EUID | SD_BUS_CREDS_PID | SD_BUS_CREDS_PIDFD)?;
    let sender_uid = creds.euid()?;
    // Everybody but root and our own user may only move processes that belong to both the sender and
    // the unit, directly or through a user namespace.
    let owner = if sender_uid != 0 && sender_uid != getuid() {
        Some(m[u].ref_uid.ok_or_else(|| {
            Error::new(
                SD_BUS_ERROR_ACCESS_DENIED,
                "Refusing to attach processes to unit with unknown user credentials.",
            )
        })?)
    } else {
        None
    };

    let mut pids: Vec<PidRef> = Vec::new();
    message.enter_container(SD_BUS_TYPE_ARRAY, Some("u"))?;
    while let Some(upid) = message.read_next::<u32>()? {
        let pidref = if upid == 0 {
            bus_creds_get_pidref(&creds)?
        } else {
            // Negative for upstream, which finds no such process either.
            pidref_set_pid(libc::pid_t::try_from(upid).ok().ok_or(Errno::ESRCH)?)?
        };
        if pids.iter().any(|p| pidref_equal(p, &pidref)) {
            continue;
        }

        unit_pid_attachable(m, u, &pidref)?;
        if let Some(unit_uid) = owner {
            check_process_owner(&pidref, sender_uid, "client's")?;
            check_process_owner(&pidref, unit_uid, "target unit's")?;
        }
        pids.push(pidref);
    }
    message.exit_container()?;

    if let Err(e) = unit_attach_pids_to_cgroup(m, u, &pids, path) {
        return Err(Error::from_errno(
            e,
            format!(
                "Failed to attach processes to control group: {}",
                strerror(e)
            ),
        ));
    }
    Ok(message.reply_method_return(&())?)
}

/// Removes a cgroup below the one of the unit, no matter which user owns it.
pub fn bus_unit_method_remove_subgroup(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "stop")?;

    let (path, flags): (&str, u64) = message.read_args()?;
    if flags != 0 {
        return Err(invalid_args(format!("Invalid 'flags' parameter '{flags}'")));
    }
    if !unit_cgroup_delegate(m, u) {
        return Err(invalid_args(
            "Subcgroup removal not available on non-delegated units.",
        ));
    }
    check_subcgroup_path(path)?;

    let sender_uid = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;
    if sender_uid != 0 && sender_uid != getuid() && Some(sender_uid) != m[u].ref_uid {
        return Err(Error::new(
            SD_BUS_ERROR_ACCESS_DENIED,
            "Client is not permitted to alter cgroup.",
        ));
    }

    unit_remove_subcgroup(m, u, path).map_err(|e| {
        Error::from_errno(
            e,
            format!("Failed to remove subgroup {path}: {}", strerror(e)),
        )
    })?;
    Ok(message.reply_method_return(&())?)
}

macro_rules! metric_property {
    ($t:ident :: $metric:ident, $getter:ident) => {
        unit_property!(
            $t::$metric.as_str(),
            "t",
            |m, u| $getter(m, u, $t::$metric).unwrap_or(u64::MAX),
            0
        )
    };
}

pub static BUS_UNIT_CGROUP_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!("Slice", "s", |m, u| unit_slice_name(m, u), 0),
        // The empty string means that there is no cgroup, the root is "/".
        unit_property!(
            "ControlGroup",
            "s",
            |m, u| m[u]
                .cgroup_runtime
                .as_ref()
                .and_then(|c| c.cgroup_path.as_deref())
                .map(|p| empty_to_root(Some(p))),
            0
        ),
        unit_property!(
            "ControlGroupId",
            "t",
            |m, u| m[u].cgroup_runtime.as_ref().map_or(0, |c| c.cgroup_id),
            0
        ),
        metric_property!(
            CGroupMemoryAccountingMetric::Current,
            unit_get_memory_accounting
        ),
        metric_property!(
            CGroupMemoryAccountingMetric::Peak,
            unit_get_memory_accounting
        ),
        metric_property!(
            CGroupMemoryAccountingMetric::SwapCurrent,
            unit_get_memory_accounting
        ),
        metric_property!(
            CGroupMemoryAccountingMetric::SwapPeak,
            unit_get_memory_accounting
        ),
        metric_property!(
            CGroupMemoryAccountingMetric::ZswapCurrent,
            unit_get_memory_accounting
        ),
        unit_property!("MemoryAvailable", "t", property_get_available_memory, 0),
        metric_property!(CGroupLimitType::MemoryMax, unit_get_effective_limit),
        metric_property!(CGroupLimitType::MemoryHigh, unit_get_effective_limit),
        unit_property!("CPUUsageNSec", "t", property_get_cpu_usage, 0),
        unit_property!(
            "EffectiveCPUs",
            "ay",
            |m, u| cpu_set_to_dbus(
                &unit_get_cpuset(m, u, "cpuset.cpus.effective").unwrap_or_default()
            ),
            0
        ),
        unit_property!(
            "EffectiveMemoryNodes",
            "ay",
            |m, u| cpu_set_to_dbus(
                &unit_get_cpuset(m, u, "cpuset.mems.effective").unwrap_or_default()
            ),
            0
        ),
        unit_property!("TasksCurrent", "t", property_get_current_tasks, 0),
        metric_property!(CGroupLimitType::TasksMax, unit_get_effective_limit),
        metric_property!(
            CGroupIpAccountingMetric::IngressBytes,
            unit_get_ip_accounting
        ),
        metric_property!(
            CGroupIpAccountingMetric::IngressPackets,
            unit_get_ip_accounting
        ),
        metric_property!(
            CGroupIpAccountingMetric::EgressBytes,
            unit_get_ip_accounting
        ),
        metric_property!(
            CGroupIpAccountingMetric::EgressPackets,
            unit_get_ip_accounting
        ),
        metric_property!(CGroupIoAccountingMetric::ReadBytes, unit_get_io_accounting),
        metric_property!(
            CGroupIoAccountingMetric::ReadOperations,
            unit_get_io_accounting
        ),
        metric_property!(CGroupIoAccountingMetric::WriteBytes, unit_get_io_accounting),
        metric_property!(
            CGroupIoAccountingMetric::WriteOperations,
            unit_get_io_accounting
        ),
        unit_property!(
            "OOMKills",
            "t",
            |m, u| m[u]
                .cgroup_runtime
                .as_ref()
                .map_or(u64::MAX, |c| c.oom_kill_last),
            0
        ),
        unit_property!(
            "ManagedOOMKills",
            "t",
            |m, u| m[u]
                .cgroup_runtime
                .as_ref()
                .map_or(u64::MAX, |c| c.managed_oom_kill_last),
            0
        ),
        unit_method!(
            "GetProcesses",
            [],
            [("a(sus)", "processes")],
            bus_unit_method_get_processes,
            UNPRIVILEGED
        ),
        unit_method!(
            "AttachProcesses",
            [("s", "subcgroup"), ("au", "pids")],
            [],
            bus_unit_method_attach_processes,
            UNPRIVILEGED
        ),
        unit_method!(
            "RemoveSubgroup",
            [("s", "subcgroup"), ("t", "flags")],
            [],
            bus_unit_method_remove_subgroup,
            UNPRIVILEGED
        ),
    ],
);

// Signals

fn send_new_or_removed_signal(m: &mut Manager, u: UnitIdx, bus: &Bus, member: &str) -> BusResult {
    let mut signal = bus.new_signal(
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        member,
    )?;
    signal.append_args(&(&m[u].id, ObjectPath::new(unit_dbus_path(m, u))))?;
    bus.send(signal)?;
    Ok(())
}

fn send_changed_signal(m: &mut Manager, u: UnitIdx, bus: &Bus) -> BusResult {
    let path = unit_dbus_path(m, u);
    let interface = m[u].unit_type().dbus_interface();
    let objects = m.bus.objects.clone();

    // Clients may rely on the order: once the generic interface changes the rest was announced.
    objects.emit_properties_changed(m, bus, &path, interface, None)?;
    objects.emit_properties_changed(m, bus, &path, "org.freedesktop.systemd1.Unit", None)
}

pub fn bus_unit_send_change_signal(m: &mut Manager, u: UnitIdx) {
    if m.dbus_unit_queue.remove(u) {
        // Only the signal may have kept the unit.
        unit_add_to_gc_queue(m, u);
    }
    if m[u].id.is_empty() {
        return;
    }

    let is_new = !m[u].sent_dbus_new_signal;
    let r = bus_foreach_bus(m, Some(BusTrackOwner::Unit(u)), &mut |m, bus| {
        if is_new {
            send_new_or_removed_signal(m, u, bus, "UnitNew")
        } else {
            send_changed_signal(m, u, bus)
        }
    });
    if let Err(e) = r {
        log_unit_debug!(
            m,
            u,
            "Failed to send unit change signal for {}: {e}",
            m[u].id
        );
    }
    m[u].sent_dbus_new_signal = true;
}

/// Before a change of the state: announces the current one if that did not happen yet, so that
/// clients see all states. With `including_new` even if the unit was not announced yet.
pub fn bus_unit_send_pending_change_signal(m: &mut Manager, u: UnitIdx, including_new: bool) {
    if m.dbus_unit_queue.contains(u)
        && (m[u].sent_dbus_new_signal || including_new)
        && !m.is_reloading()
    {
        bus_unit_send_change_signal(m, u);
    }
}

pub fn bus_unit_send_pending_freezer_message(
    m: &mut Manager,
    u: UnitIdx,
    canceled: bool,
) -> sd_basic::Result {
    let Some(invocation) = &m[u].pending_freezer_invocation else {
        return Ok(());
    };
    let reply = if canceled {
        invocation.new_method_error(&Error::new(
            BUS_ERROR_FREEZE_CANCELLED,
            "Freeze operation aborted",
        ))?
    } else {
        invocation.new_method_return()?
    };
    if let Err(e) = reply.send() {
        log_warning_errno!(e, "Failed to send queued message, ignoring");
    }
    m[u].pending_freezer_invocation = None;
    Ok(())
}

pub fn bus_unit_send_removed_signal(m: &mut Manager, u: UnitIdx) {
    if !m[u].sent_dbus_new_signal || m.dbus_unit_queue.contains(u) {
        bus_unit_send_change_signal(m, u);
    }
    if m[u].id.is_empty() {
        return;
    }

    let r = bus_foreach_bus(m, Some(BusTrackOwner::Unit(u)), &mut |m, bus| {
        send_new_or_removed_signal(m, u, bus, "UnitRemoved")
    });
    if let Err(e) = r {
        log_unit_debug!(
            m,
            u,
            "Failed to send unit remove signal for {}: {e}",
            m[u].id
        );
    }
}

// Jobs

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BusUnitQueueFlags: u32 {
        const RELOAD_IF_POSSIBLE = 1 << 0;
        /// Reply with the job and all others that are affected, not just with its path.
        const VERBOSE_REPLY = 1 << 1;
    }
}

/// Appends to `reply` what the client gets to know about the job.
pub fn bus_unit_queue_job_one(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    mut t: JobType,
    mode: JobMode,
    flags: BusUnitQueueFlags,
    reply: &mut Message,
) -> BusResult {
    let reload_if_possible = flags.contains(BusUnitQueueFlags::RELOAD_IF_POSSIBLE);
    unit_queue_job_check_and_mangle_type(m, u, &mut t, reload_if_possible)?;

    let verbose = flags.contains(BusUnitQueueFlags::VERBOSE_REPLY);
    let mut affected: IndexSet<JobIdx> = IndexSet::new();
    let affected_jobs = verbose.then_some(&mut affected);
    let j = manager_add_job_full(m, t, u, mode, TransactionAddFlags::empty(), affected_jobs)?
        .ok_or(Errno::ENOENT)?;

    bus_job_track_sender(m, j, message)?;

    // The client has to know the job before it gets the reply.
    bus_job_send_pending_change_signal(m, j, true);

    let describe = |j: JobIdx| {
        let (job, unit) = (&m[j], &m[m[j].unit]);
        (
            job.id,
            ObjectPath::new(job_dbus_path(job)),
            unit.id.as_str(),
            ObjectPath::new(unit_dbus_path(m, job.unit)),
            job.job_type().as_str(),
        )
    };
    if !verbose {
        return Ok(reply.append(&describe(j).1)?);
    }

    reply.append_args(&describe(j))?;
    let others: Vec<_> = affected
        .iter()
        .filter(|a| **a != j && m.job_exists(**a))
        .map(|a| describe(*a))
        .collect();
    Ok(reply.append(&others)?)
}

pub fn bus_unit_queue_job(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    t: JobType,
    mode: JobMode,
    flags: BusUnitQueueFlags,
) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, job_type_to_access_method(t))?;

    let mut reply = message.new_method_return()?;
    bus_unit_queue_job_one(m, u, message, t, mode, flags, &mut reply)?;
    Ok(reply.send()?)
}

// Setting properties

/// Properties that can be set at any time.
fn bus_unit_set_live_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    match name {
        "Description" => {
            let d: &str = message.read()?;
            if !flags.is_noop() {
                unit_set_description(m, u, d);
                let flags = flags | UnitWriteFlags::ESCAPE_SPECIFIERS;
                let _ = unit_write_setting(m, u, flags, name, &format!("Description={d}"));
            }
        }

        // Only for active units, so not written anywhere. "+foo" adds, "-foo" removes, and plain names
        // replace all that is set. That does not go together with the other two.
        "Markers" => {
            let bad = |s: String| Error::new(BUS_ERROR_BAD_UNIT_SETTING, s);
            let (mut settings, mut mask) = (0, 0);
            let (mut some_plus_minus, mut some_absolute) = (false, false);
            for word in message.read::<Vec<&str>>()? {
                let Ok(plus_minus) = parse_unit_marker(word, &mut settings, &mut mask) else {
                    return Err(bad(format!("Unknown marker \"{word}\".")));
                };
                some_plus_minus |= plus_minus;
                some_absolute |= !plus_minus;
            }
            if some_plus_minus && some_absolute {
                return Err(bad("Bad marker syntax.".into()));
            }
            if !flags.is_noop() {
                if some_absolute {
                    mask = u32::MAX;
                }
                m[u].markers = unit_normalize_markers(m[u].markers & !mask, settings);
            }
        }

        _ => return Ok(false),
    }
    Ok(true)
}

fn bus_set_transient_emergency_action(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, EmergencyAction),
) -> BusResult<bool> {
    let s: &str = message.read()?;
    let v = parse_emergency_action(s, m.runtime_scope).map_err(|e| {
        invalid_args(match e {
            Errno::EOPNOTSUPP => format!("{name} setting invalid for manager type: {s}"),
            _ => format!("Invalid {name} setting: {s}"),
        })
    })?;
    if !flags.is_noop() {
        set(&mut m[u], v);
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={s}"));
    }
    Ok(true)
}

/// A negative status unsets it.
fn bus_set_transient_exit_status(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Option<u8>),
) -> BusResult<bool> {
    let k: i32 = message.read()?;
    if k > 255 {
        return Err(invalid_args(
            "Exit status must be in range 0…255 or negative.",
        ));
    }
    if !flags.is_noop() {
        let status = u8::try_from(k).ok();
        set(&mut m[u], status);
        let value = status.map_or_else(String::new, |s| s.to_string());
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={value}"));
    }
    Ok(true)
}

fn bus_set_transient_conditions(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    is_condition: bool,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let list = |unit: &mut Unit, f: &mut dyn FnMut(&mut Vec<Condition>)| {
        f(if is_condition {
            &mut unit.conditions
        } else {
            &mut unit.asserts
        });
    };

    let mut empty = true;
    message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sbbs)"))?;
    while let Some((type_name, trigger, negate, param)) =
        message.read_next::<(&str, bool, bool, &str)>()?
    {
        let t = if is_condition {
            condition_type_from_string(type_name)
        } else {
            assert_type_from_string(type_name)
        }
        .ok_or_else(|| invalid_args(format!("Invalid condition type: {type_name}")))?;
        if param.is_empty() {
            return Err(invalid_args(format!(
                "Condition parameter in {type_name} is empty"
            )));
        }
        if condition_takes_path(t) && !path_is_absolute(param) {
            return Err(invalid_args(format!(
                "Path in condition {type_name} is not absolute: {param}"
            )));
        }

        if !flags.is_noop() {
            let c = Condition::new(t, param, trigger, negate);
            let setting = format!("{type_name}={c}");
            list(&mut m[u], &mut |l| l.insert(0, c.clone()));
            let _ = unit_write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
        empty = false;
    }
    message.exit_container()?;

    if !flags.is_noop() && empty {
        list(&mut m[u], &mut |l| l.clear());
        let setting = if is_condition {
            "ConditionNull="
        } else {
            "AssertNull="
        };
        let _ = unit_write_setting(m, u, flags, name, setting);
    }
    Ok(true)
}

fn bus_set_transient_slice(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if m[u].cgroup_context.is_none() {
        return Err(invalid_args(
            "The slice property is only available for units with control groups.",
        ));
    }
    if m[u].unit_type() == UnitType::Slice {
        return Err(invalid_args("Slice may not be set for slice units."));
    }
    if m[u].has_name(SPECIAL_INIT_SCOPE) {
        return Err(invalid_args("Cannot set slice for init.scope"));
    }

    let s: &str = message.read()?;
    if !unit_name_is_valid(s, UnitNameFlags::PLAIN) {
        return Err(invalid_args(format!("Invalid unit name '{s}'")));
    }

    // Without dispatching the load queue: the transient unit is in there, and not complete yet.
    let (slice, _) = manager_load_unit_prepare(m, Some(s), None)?;
    if m[slice].unit_type() != UnitType::Slice {
        return Err(invalid_args(format!("Unit name '{s}' is not a slice")));
    }

    if !flags.is_noop() {
        unit_set_slice(m, u, slice)?;
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::PRIVATE,
            name,
            &format!("Slice={s}"),
        );
    }
    Ok(true)
}

fn bus_set_transient_mounts_for(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    kind: UnitMountDependencyType,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    for p in message.read_strv()? {
        let p = path_simplify(p);
        if !path_is_absolute(&p) {
            return Err(invalid_args(format!(
                "Path specified in {name} is not absolute: {p}"
            )));
        }
        if !path_is_valid(&p) {
            return Err(invalid_args(format!(
                "Path specified in {name} has invalid length: {p}"
            )));
        }
        if !path_is_normalized(&p) {
            return Err(invalid_args(format!(
                "Path specified in {name} is not normalized: {p}"
            )));
        }

        if !flags.is_noop() {
            unit_add_mounts_for(m, u, &p, UnitDependencyMask::FILE, kind).map_err(|e| {
                invalid_args(format!(
                    "Failed to add requested mount \"{p}\": {}",
                    strerror(e)
                ))
            })?;
            let _ = unit_write_setting(m, u, flags, name, &format!("{name}={p}"));
        }
    }
    Ok(true)
}

fn bus_set_transient_dependencies(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    d: UnitDependency,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    use UnitDependency as D;
    if !matches!(
        d,
        D::Requires
            | D::Requisite
            | D::Wants
            | D::BindsTo
            | D::PartOf
            | D::Upholds
            | D::Conflicts
            | D::Before
            | D::After
            | D::OnSuccess
            | D::OnFailure
            | D::PropagatesReloadTo
            | D::ReloadPropagatedFrom
            | D::PropagatesStopTo
            | D::StopPropagatedFrom
            | D::JoinsNamespaceOf
    ) {
        return Err(invalid_args(format!(
            "Dependency type {d} may not be created transiently."
        )));
    }

    message.enter_container(SD_BUS_TYPE_ARRAY, Some("s"))?;
    while let Some(other) = message.read_next::<&str>()? {
        if !unit_name_is_valid(other, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
            return Err(invalid_args(format!("Invalid unit name {other}")));
        }
        if !flags.is_noop() {
            unit_add_dependency_by_name(m, u, d, other, true, UnitDependencyMask::FILE)?;
            let _ = unit_write_setting(
                m,
                u,
                flags,
                &format!("{name}-{other}"),
                &format!("{d}={other}"),
            );
        }
    }
    message.exit_container()?;
    Ok(true)
}

/// Properties that can only be set while a transient unit is being created.
fn bus_unit_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    macro_rules! set {
        ($setter:ident, $($field:ident).+) => {
            $setter(m, u, name, message, flags, |u, v| u.$($field).+ = v)
        };
    }
    macro_rules! set_job_mode {
        ($field:ident) => {
            bus_set_transient_parse(m, u, name, message, flags, JobMode::from_string, |u, v| {
                u.$field = v
            })
        };
    }

    match name {
        "SourcePath" => set!(bus_set_transient_path, source_path),
        "StopWhenUnneeded" => set!(bus_set_transient_bool, stop_when_unneeded),
        "RefuseManualStart" => set!(bus_set_transient_bool, refuse_manual_start),
        "RefuseManualStop" => set!(bus_set_transient_bool, refuse_manual_stop),
        "AllowIsolate" => set!(bus_set_transient_bool, allow_isolate),
        "DefaultDependencies" => set!(bus_set_transient_bool, default_dependencies),
        "SurviveFinalKillSignal" => set!(bus_set_transient_bool, survive_final_kill_signal),
        "OnSuccessJobMode" => set_job_mode!(on_success_job_mode),
        "OnFailureJobMode" => set_job_mode!(on_failure_job_mode),
        "IgnoreOnIsolate" => set!(bus_set_transient_bool, ignore_on_isolate),
        "JobTimeoutUSec" => bus_set_transient_usec_fix_0(m, u, name, message, flags, |u, v| {
            u.job_timeout = v;
            if !u.job_running_timeout_set {
                u.job_running_timeout = v;
            }
        }),
        "JobRunningTimeoutUSec" => {
            bus_set_transient_usec_fix_0(m, u, name, message, flags, |u, v| {
                u.job_running_timeout = v;
                u.job_running_timeout_set = true;
            })
        }
        "JobTimeoutAction" => set!(bus_set_transient_emergency_action, job_timeout_action),
        "JobTimeoutRebootArgument" => {
            set!(bus_set_transient_reboot_parameter, job_timeout_reboot_arg)
        }
        "StartLimitIntervalUSec" => set!(bus_set_transient_usec, start_ratelimit.interval),
        "StartLimitBurst" => set!(bus_set_transient_unsigned, start_ratelimit.burst),
        "StartLimitAction" => set!(bus_set_transient_emergency_action, start_limit_action),
        "FailureAction" => set!(bus_set_transient_emergency_action, failure_action),
        "SuccessAction" => set!(bus_set_transient_emergency_action, success_action),
        "FailureActionExitStatus" => {
            set!(bus_set_transient_exit_status, failure_action_exit_status)
        }
        "SuccessActionExitStatus" => {
            set!(bus_set_transient_exit_status, success_action_exit_status)
        }
        "RebootArgument" => set!(bus_set_transient_reboot_parameter, reboot_arg),
        "CollectMode" => bus_set_transient_parse(
            m,
            u,
            name,
            message,
            flags,
            CollectMode::from_string,
            |u, v| {
                u.collect_mode = v;
            },
        ),
        "Conditions" => bus_set_transient_conditions(m, u, name, true, message, flags),
        "Asserts" => bus_set_transient_conditions(m, u, name, false, message, flags),

        "Documentation" => {
            let l = message.read_strv()?;
            if let Some(p) = l.iter().find(|p| !documentation_url_is_valid(p)) {
                return Err(invalid_args(format!("Invalid URL in {name}: {p}")));
            }
            if !flags.is_noop() {
                if l.is_empty() {
                    m[u].documentation.clear();
                    let _ = unit_write_setting(m, u, flags, name, &format!("{name}="));
                }
                for p in l {
                    m[u].documentation.push(p.into());
                    let _ = unit_write_setting(m, u, flags, name, &format!("{name}={p}"));
                }
            }
            Ok(true)
        }

        "Slice" => bus_set_transient_slice(m, u, name, message, flags),
        "RequiresMountsFor" => bus_set_transient_mounts_for(
            m,
            u,
            name,
            UnitMountDependencyType::Requires,
            message,
            flags,
        ),
        "WantsMountsFor" => {
            bus_set_transient_mounts_for(m, u, name, UnitMountDependencyType::Wants, message, flags)
        }

        // Only noted here, the reference is added when the unit is complete. So setting this twice
        // still is one reference.
        "AddRef" => {
            let b: bool = message.read()?;
            if !flags.is_noop() {
                m[u].bus_track_add = b;
            }
            Ok(true)
        }

        _ => {
            let d = match name {
                // Dependency types that do not exist anymore.
                "RequiresOverridable" => Some(UnitDependency::Requires),
                "RequisiteOverridable" => Some(UnitDependency::Requisite),
                _ => UnitDependency::from_string(name),
            };
            match d {
                Some(d) => bus_set_transient_dependencies(m, u, name, d, message, flags),
                None => Ok(false),
            }
        }
    }
}

fn bus_unit_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if let Some(bus_set_property) = unit_vtable(m, u).bus_set_property
        && bus_set_property(m, u, name, message, flags)?
    {
        return Ok(true);
    }
    if m[u].transient
        && m[u].load_state == UnitLoadState::Stub
        && bus_unit_set_transient_property(m, u, name, message, flags)?
    {
        return Ok(true);
    }
    bus_unit_set_live_property(m, u, name, message, flags)
}

/// Goes through `a(sv)` once.
fn bus_unit_set_properties_once(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<usize> {
    let mut n = 0;
    while message.enter_container(SD_BUS_TYPE_STRUCT, Some("sv"))? {
        let name: &str = message.read()?;
        message.enter_container(SD_BUS_TYPE_VARIANT, None)?;
        if !bus_unit_set_property(m, u, name, message, flags)? {
            return Err(Error::new(
                SD_BUS_ERROR_PROPERTY_READ_ONLY,
                format!("Cannot set property {name}, or unknown property."),
            ));
        }
        message.exit_container()?;
        message.exit_container()?;
        n += 1;
    }
    Ok(n)
}

/// Reads `a(sv)`. Returns the number of properties set.
pub fn bus_unit_set_properties(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    flags: UnitWriteFlags,
    commit: bool,
) -> BusResult<usize> {
    let r = (|| {
        message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sv)"))?;

        // First check everything, so that either all or nothing is set.
        let check_only = flags & !(UnitWriteFlags::RUNTIME | UnitWriteFlags::PERSISTENT);
        bus_unit_set_properties_once(m, u, message, check_only)?;
        let mut n = 0;
        if !flags.is_noop() {
            message.rewind(false)?;
            n = bus_unit_set_properties_once(m, u, message, flags)?;
        }
        message.exit_container()?;
        Ok(n)
    })();
    let n = r.map_err(|e: Error| {
        if !error_is_errno(&e) {
            return e;
        }
        // Most of it can fail if the message does not have the expected contents.
        let text = match e.errno() {
            Errno::ENXIO => "Unexpected message contents".into(),
            errno => strerror(errno),
        };
        Error::from_errno(e.errno(), format!("Failed to set unit properties: {text}"))
    })?;

    if commit
        && n > 0
        && let Some(bus_commit_properties) = unit_vtable(m, u).bus_commit_properties
    {
        let _ = bus_commit_properties(m, u);
    }
    Ok(n)
}

/// An error that explains why the unit is not usable.
pub fn bus_unit_validate_load_state(m: &Manager, u: UnitIdx) -> BusResult {
    let id = &m[u].id;
    let (name, message) = match m[u].load_state {
        UnitLoadState::Loaded => return Ok(()),
        UnitLoadState::NotFound => (BUS_ERROR_NO_SUCH_UNIT, format!("Unit {id} not found.")),
        UnitLoadState::BadSetting => (
            BUS_ERROR_BAD_UNIT_SETTING,
            format!("Unit {id} has a bad unit file setting."),
        ),
        UnitLoadState::Error => {
            let e = m[u].load_error.unwrap_or(Errno::EIO);
            return Err(Error::from_errno(
                e,
                format!(
                    "Unit {id} failed to load properly, please adjust/correct and reload service manager: {}",
                    strerror(e)
                ),
            ));
        }
        UnitLoadState::Masked => (BUS_ERROR_UNIT_MASKED, format!("Unit {id} is masked.")),
        UnitLoadState::Stub | UnitLoadState::Merged => (
            BUS_ERROR_NO_SUCH_UNIT,
            format!("Unexpected load state of unit {id}"),
        ),
    };
    Err(Error::new(name, message))
}

// References by clients

/// The last client that referenced the unit is gone.
pub(crate) fn bus_unit_track_handler(m: &mut Manager, u: UnitIdx) {
    m[u].bus_track = None;
    unit_add_to_gc_queue(m, u);
}

fn bus_unit_allocate_bus_track(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    if m[u].bus_track.is_some() {
        return Ok(());
    }
    let bus = m.bus.api_bus.clone().ok_or(Errno::EINVAL)?;
    bus_track_new(m, &bus, BusTrackOwner::Unit(u), true)
}

pub fn bus_unit_track_add_name(m: &mut Manager, u: UnitIdx, name: &str) -> sd_basic::Result {
    bus_unit_allocate_bus_track(m, u)?;
    bus_track_add_name(m, BusTrackOwner::Unit(u), name).map(drop)
}

pub fn bus_unit_track_add_sender(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
) -> sd_basic::Result {
    bus_unit_allocate_bus_track(m, u)?;
    bus_track_add_sender(m, BusTrackOwner::Unit(u), message).map(drop)
}

/// EUNATCH if nobody references the unit.
pub fn bus_unit_track_remove_sender(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
) -> sd_basic::Result {
    if m[u].bus_track.is_none() {
        return Err(Errno::EUNATCH);
    }
    bus_track_remove_sender(m, BusTrackOwner::Unit(u), message).map(drop)
}
