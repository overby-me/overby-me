//! `src/core/dbus-manager.c`: the object /org/freedesktop/systemd1.

use indexmap::IndexSet;
use sd_basic::architecture::uname_architecture;
use sd_basic::build::{GIT_VERSION, SYSTEMD_FEATURES};
use sd_basic::chase::{ChaseFlags, chase_and_access};
use sd_basic::confidential_virt::{ConfidentialVirtualization, detect_confidential_virtualization};
use sd_basic::env_util::{
    ENVIRONMENT_ASSIGNMENTS_MAX, strv_env_is_valid, strv_env_name_or_assignment_is_valid,
};
use sd_basic::errno::{errno_is_resource, strerror};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::initrd_util::in_initrd;
use sd_basic::install::*;
use sd_basic::log::{
    LogTarget, log_get_max_level, log_get_target, log_level_from_string, log_level_to_string,
    program_name,
};
use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_basic::os_util::path_is_os_tree;
use sd_basic::path_util::{path_is_absolute, path_is_normalized, path_is_valid, path_simplify};
use sd_basic::pidref::{PidRef, pidref_set_pidfd, pidref_verify};
use sd_basic::process_util::{get_oom_score_adjust, proc_get_timerslack};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::path_is_root;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::time::{USEC_PER_SEC, Usec, format_timespan};
use sd_basic::unit_def::{JobMode, UnitDependency, UnitMarker, UnitType};
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::user_util::{ValidUserFlags, uid_is_valid, valid_user_group_name};
use sd_basic::virt::{Virtualization, detect_virtualization};
use sd_basic::watchdog::{watchdog_get_device, watchdog_get_last_ping};
use sd_basic::{Errno, log_debug, log_debug_errno, log_error_errno, log_info, log_warning};
use sd_bus::bus_creds::{SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_PID, SD_BUS_CREDS_PIDFD};
use sd_bus::bus_message_util::bus_message_read_id128;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_CAPABILITY, SD_BUS_VTABLE_DEPRECATED as DEPRECATED,
    SD_BUS_VTABLE_HIDDEN as HIDDEN, SD_BUS_VTABLE_METHOD_NO_REPLY as NO_REPLY,
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_STRUCT};
use sd_bus::bus_util::{bus_creds_get_pidref, bus_query_sender_pidref};
use sd_bus::names::*;
use sd_bus::{BusResult, Error, Message, ObjectPath, UnixFd};
use std::os::fd::BorrowedFd;

use crate::cgroup::{
    PressureResource, cgroup_tasks_max_resolve, manager_get_unit_by_cgroup,
    manager_get_unit_by_pidref,
};
use crate::dbus::{
    BusTrackOwner, bus_foreach_bus, bus_track_add_sender, bus_track_new, bus_track_remove_sender,
};
use crate::dbus_job::{
    bus_job_method_cancel, bus_job_method_get_waiting_jobs, bus_job_send_pending_change_signal,
    bus_job_track_sender,
};
use crate::dbus_scope::bus_scope_method_abandon;
use crate::dbus_service::{
    bus_service_method_bind_mount, bus_service_method_dump_file_descriptor_store,
    bus_service_method_mount_image,
};
use crate::dbus_unit::*;
use crate::dbus_util::*;
use crate::dynamic_user::{
    dynamic_user_current, dynamic_user_lookup_name, dynamic_user_lookup_uid,
};
use crate::job::{JobIdx, JobType, job_dbus_path, job_type_to_access_method};
use crate::manager::*;
use crate::manager_dump::manager_get_dump_string;
use crate::selinux_access::{mac_selinux_access_check, mac_selinux_unit_access_check};
use crate::taint::taint_string;
use crate::transaction::TransactionAddFlags;
use crate::unit::*;

const CAPABILITY_SYS_BOOT: u64 = SD_BUS_VTABLE_CAPABILITY(22);

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn limits_exceeded(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_LIMITS_EXCEEDED, message)
}

fn not_supported(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message)
}

fn read_string_list(message: &Message) -> BusResult<Vec<String>> {
    Ok(message.read_strv()?.into_iter().map(Into::into).collect())
}

// Properties

/// Empty for none, unlike in the output of systemd-detect-virt.
fn property_get_virtualization() -> &'static str {
    match detect_virtualization() {
        Ok(Virtualization::None) | Err(_) => "",
        Ok(v) => v.as_str(),
    }
}

fn property_get_confidential_virtualization() -> &'static str {
    match detect_confidential_virtualization() {
        ConfidentialVirtualization::None => "",
        v => v.as_str(),
    }
}

fn log_level_to_string_alloc() -> String {
    let level = log_get_max_level();
    log_level_to_string(level).map_or_else(|| level.to_string(), Into::into)
}

fn property_set_log_target(m: &mut Manager, value: &Message) -> BusResult {
    match value.read()? {
        "" => manager_restore_original_log_target(m),
        t => {
            let target = LogTarget::from_string(t)
                .ok_or_else(|| invalid_args(format!("Invalid log target '{t}'")))?;
            manager_override_log_target(m, target);
        }
    }
    Ok(())
}

fn property_set_log_level(m: &mut Manager, value: &Message) -> BusResult {
    match value.read()? {
        "" => manager_restore_original_log_level(m),
        t => {
            let level = log_level_from_string(t)
                .ok_or_else(|| invalid_args(format!("Invalid log level '{t}'")))?;
            manager_override_log_level(m, level);
        }
    }
    Ok(())
}

fn property_set_pretimeout_watchdog_governor(m: &mut Manager, value: &Message) -> BusResult {
    let governor = Some(value.read::<&str>()?).filter(|g| !g.is_empty());
    if governor.is_some_and(|g| !string_is_safe(g, StringSafeFlags::empty())) {
        return Err(Errno::EINVAL.into());
    }
    Ok(manager_override_watchdog_pretimeout_governor(m, governor)?)
}

fn property_set_service_watchdogs(m: &mut Manager, value: &Message) -> BusResult {
    m.service_watchdogs = value.read()?;
    Ok(())
}

fn property_get_oom_score_adjust(m: &Manager) -> i32 {
    if m.defaults.oom_score_adjust_set {
        return m.defaults.oom_score_adjust;
    }
    get_oom_score_adjust().unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to read current OOM score adjustment value, ignoring"
        );
        0
    })
}

fn property_get_transactions_with_cycle(m: &Manager) -> Vec<u64> {
    m.transactions_with_cycle.iter().copied().collect()
}

// Looking up units

/// An empty name stands for the unit of the client.
fn bus_get_unit_by_name(m: &Manager, message: &Message, name: &str) -> BusResult<UnitIdx> {
    if name.is_empty() {
        let pidref = bus_query_sender_pidref(message)?;
        return manager_get_unit_by_pidref(m, &pidref)
            .ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_UNIT, "Client not member of any unit."));
    }
    m.unit(name)
        .ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_UNIT, format!("Unit {name} not loaded.")))
}

/// Loads the unit if necessary.
fn bus_load_unit_by_name(m: &mut Manager, message: &Message, name: &str) -> BusResult<UnitIdx> {
    if name.is_empty() {
        return bus_get_unit_by_name(m, message, name);
    }
    manager_load_unit(m, Some(name), None)
}

fn reply_unit_path(m: &Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "status")?;
    Ok(message.reply_method_return(&(ObjectPath::new(unit_dbus_path(m, u)),))?)
}

fn method_get_unit(m: &mut Manager, message: &Message) -> BusResult {
    let u = bus_get_unit_by_name(m, message, message.read()?)?;
    reply_unit_path(m, u, message)
}

fn no_unit_for_pid(pidref: &PidRef) -> Error {
    Error::new(
        BUS_ERROR_NO_UNIT_FOR_PID,
        format!("PID {} does not belong to any loaded unit.", pidref.pid),
    )
}

fn method_get_unit_by_pid(m: &mut Manager, message: &Message) -> BusResult {
    let pid = message.read::<u32>()? as libc::pid_t;
    if pid < 0 {
        return Err(invalid_args(format!("Invalid PID {pid}")));
    }
    let pidref = if pid == 0 {
        bus_query_sender_pidref(message)?
    } else {
        PidRef::from_pid(pid)
    };
    let u = manager_get_unit_by_pidref(m, &pidref).ok_or_else(|| no_unit_for_pid(&pidref))?;
    reply_unit_path(m, u, message)
}

fn method_get_unit_by_invocation_id(m: &mut Manager, message: &Message) -> BusResult {
    let Ok(id) = bus_message_read_id128(message) else {
        return Err(invalid_args("Invalid invocation ID"));
    };
    let u = if id.is_null() {
        let pidref = bus_query_sender_pidref(message)?;
        manager_get_unit_by_pidref(m, &pidref).ok_or_else(|| {
            Error::new(
                BUS_ERROR_NO_SUCH_UNIT,
                format!("Client {} not member of any unit.", pidref.pid),
            )
        })?
    } else {
        m.units_by_invocation_id.get(&id).copied().ok_or_else(|| {
            Error::new(
                BUS_ERROR_NO_UNIT_FOR_INVOCATION_ID,
                format!("No unit with the specified invocation ID {id} known."),
            )
        })?
    };
    mac_selinux_unit_access_check!(m, u, message, "status")?;

    // The path that is only valid as long as the invocation is.
    let path = unit_dbus_path_invocation_id(m, u).ok_or(Errno::ENOMEM)?;
    Ok(message.reply_method_return(&(ObjectPath::new(path),))?)
}

fn method_get_unit_by_control_group(m: &mut Manager, message: &Message) -> BusResult {
    let cgroup: &str = message.read()?;
    if !path_is_absolute(cgroup) {
        return Err(invalid_args(format!(
            "Control group path is not absolute: {cgroup}"
        )));
    }
    if !path_is_normalized(cgroup) {
        return Err(invalid_args(format!(
            "Control group path is not normalized: {cgroup}"
        )));
    }

    let u = manager_get_unit_by_cgroup(m, cgroup).ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_UNIT,
            format!("Control group '{cgroup}' is not valid or not managed by this instance"),
        )
    })?;
    reply_unit_path(m, u, message)
}

fn method_get_unit_by_pidfd(m: &mut Manager, message: &Message) -> BusResult {
    let failed = |e| Error::from_errno(e, format!("Failed to get PID from PIDFD: {}", strerror(e)));
    let pidref = pidref_set_pidfd(message.read::<BorrowedFd<'_>>()?).map_err(failed)?;
    let u = manager_get_unit_by_pidref(m, &pidref).ok_or_else(|| no_unit_for_pid(&pidref))?;
    mac_selinux_unit_access_check!(m, u, message, "status")?;

    let mut reply = message.new_method_return()?;
    reply.append_args(&(
        ObjectPath::new(unit_dbus_path(m, u)),
        &m[u].id,
        &m[u].invocation_id.bytes[..],
    ))?;

    // The PID may belong to another process by now.
    match pidref_verify(&pidref) {
        Err(Errno::ESRCH) => Err(Error::new(
            BUS_ERROR_NO_SUCH_PROCESS,
            format!(
                "The PIDFD's PID {} changed during the lookup operation.",
                pidref.pid
            ),
        )),
        Err(e) => Err(failed(e)),
        Ok(_) => Ok(reply.send()?),
    }
}

fn method_load_unit(m: &mut Manager, message: &Message) -> BusResult {
    let u = bus_load_unit_by_name(m, message, message.read()?)?;
    reply_unit_path(m, u, message)
}

// Methods that are forwarded to the unit

fn method_start_unit_generic(
    m: &mut Manager,
    message: &Message,
    job_type: JobType,
    reload_if_possible: bool,
) -> BusResult {
    let u = manager_load_unit(m, Some(message.read()?), None)?;
    bus_unit_method_start_generic(m, u, message, job_type, reload_if_possible)
}

fn method_start_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::Start, false)
}

fn method_stop_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::Stop, false)
}

fn method_reload_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::Reload, false)
}

fn method_restart_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::Restart, false)
}

fn method_try_restart_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::TryRestart, false)
}

fn method_reload_or_restart_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::Restart, true)
}

fn method_reload_or_try_restart_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_start_unit_generic(m, message, JobType::TryRestart, true)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct GenericUnitOperationFlags: u32 {
        /// Load the unit if necessary.
        const LOAD = 1 << 0;
        /// Refuse if the unit could not be loaded properly.
        const VALIDATE_LOADED = 1 << 1;
    }
}

const LOAD: GenericUnitOperationFlags = GenericUnitOperationFlags::LOAD;
const VALIDATE_LOADED: GenericUnitOperationFlags = GenericUnitOperationFlags::VALIDATE_LOADED;

/// The first argument is the name of the unit, `handler` reads the rest.
fn method_generic_unit_operation(
    m: &mut Manager,
    message: &Message,
    unit_type: Option<UnitType>,
    handler: fn(&mut Manager, UnitIdx, &Message) -> BusResult,
    flags: GenericUnitOperationFlags,
) -> BusResult {
    let name: &str = message.read()?;
    let u = if !name.is_empty() && flags.contains(LOAD) {
        manager_load_unit(m, Some(name), None)?
    } else {
        bus_get_unit_by_name(m, message, name)?
    };

    if unit_type.is_some_and(|t| t != m[u].unit_type()) {
        return Err(not_supported(format!(
            "{} operation is not supported for unit type '{}'",
            message.member().unwrap_or(""),
            m[u].unit_type()
        )));
    }
    if flags.contains(VALIDATE_LOADED) {
        bus_unit_validate_load_state(m, u)?;
    }
    handler(m, u, message)
}

fn method_enqueue_unit_job(m: &mut Manager, message: &Message) -> BusResult {
    // Whether the unit is loaded properly is checked when the job is created.
    method_generic_unit_operation(m, message, None, bus_unit_method_enqueue_job, LOAD)
}

fn describe_job(
    m: &Manager,
    j: JobIdx,
) -> (
    u32,
    ObjectPath<'static>,
    &str,
    ObjectPath<'static>,
    &'static str,
) {
    let (job, unit) = (&m[j], &m[m[j].unit]);
    (
        job.id,
        ObjectPath::new(job_dbus_path(job)),
        &unit.id,
        ObjectPath::new(unit_dbus_path(m, job.unit)),
        job.job_type().as_str(),
    )
}

fn method_enqueue_unit_job_many(m: &mut Manager, message: &Message) -> BusResult {
    let names = read_string_list(message)?;
    if names.is_empty() {
        return Err(invalid_args("No units specified."));
    }
    if names.len() > MANAGER_MAX_NAMES / 2 {
        return Err(limits_exceeded("Too many unit names requested."));
    }

    let (jtype, smode, flags): (&str, &str, u64) = message.read_args()?;
    if flags != 0 {
        return Err(invalid_args("Invalid flags parameter, must be 0."));
    }
    let (t, reload_if_possible) = bus_unit_parse_job_type(jtype)?;
    let mode = JobMode::from_string(smode)
        .ok_or_else(|| invalid_args(format!("Job mode {smode} invalid")))?;

    mac_selinux_access_check!(m, message, job_type_to_access_method(t))?;
    if !bus_verify_manage_units_async(m, message)? {
        return Ok(());
    }

    let jobs: IndexSet<JobIdx> = manager_add_jobs(
        m,
        t,
        &names,
        reload_if_possible,
        mode,
        TransactionAddFlags::empty(),
        None,
    )?;
    let mut reply = message.new_method_return()?;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(uosos)")?;
    for j in jobs {
        bus_job_track_sender(m, j, message)?;
        bus_job_send_pending_change_signal(m, j, true);
        reply.append(&describe_job(m, j))?;
    }
    reply.close_container()?;
    Ok(reply.send()?)
}

/// Starts another unit, but only if the start of the first one is still queued.
fn method_start_unit_replace(m: &mut Manager, message: &Message) -> BusResult {
    let old_name: &str = message.read()?;
    let u = bus_get_unit_by_name(m, message, old_name)?;
    if !m[u].job.is_some_and(|j| m[j].job_type() == JobType::Start) {
        return Err(Error::new(
            BUS_ERROR_NO_SUCH_JOB,
            format!("No job queued for unit {old_name}"),
        ));
    }
    method_start_unit_generic(m, message, JobType::Start, false)
}

fn method_kill_unit(m: &mut Manager, message: &Message) -> BusResult {
    // Processes can be there no matter whether the unit could be loaded.
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_kill,
        GenericUnitOperationFlags::empty(),
    )
}

fn method_kill_unit_subgroup(m: &mut Manager, message: &Message) -> BusResult {
    let flags = GenericUnitOperationFlags::empty();
    method_generic_unit_operation(m, message, None, bus_unit_method_kill_subgroup, flags)
}

fn method_clean_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_clean,
        LOAD | VALIDATE_LOADED,
    )
}

fn method_freeze_unit(m: &mut Manager, message: &Message) -> BusResult {
    // Only active units can be frozen, and those are loaded.
    method_generic_unit_operation(m, message, None, bus_unit_method_freeze, VALIDATE_LOADED)
}

fn method_thaw_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_generic_unit_operation(m, message, None, bus_unit_method_thaw, VALIDATE_LOADED)
}

fn method_reset_failed_unit(m: &mut Manager, message: &Message) -> BusResult {
    // A unit that is not loaded cannot have failed, and one that failed may have lost its unit file.
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_reset_failed,
        GenericUnitOperationFlags::empty(),
    )
}

fn method_set_unit_properties(m: &mut Manager, message: &Message) -> BusResult {
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_set_properties,
        LOAD | VALIDATE_LOADED,
    )
}

fn method_bind_mount_unit(m: &mut Manager, message: &Message) -> BusResult {
    let t = Some(UnitType::Service);
    method_generic_unit_operation(
        m,
        message,
        t,
        bus_service_method_bind_mount,
        VALIDATE_LOADED,
    )
}

fn method_mount_image_unit(m: &mut Manager, message: &Message) -> BusResult {
    let t = Some(UnitType::Service);
    method_generic_unit_operation(
        m,
        message,
        t,
        bus_service_method_mount_image,
        VALIDATE_LOADED,
    )
}

fn method_dump_unit_descriptor_store(m: &mut Manager, message: &Message) -> BusResult {
    let t = Some(UnitType::Service);
    method_generic_unit_operation(
        m,
        message,
        t,
        bus_service_method_dump_file_descriptor_store,
        VALIDATE_LOADED,
    )
}

fn method_ref_unit(m: &mut Manager, message: &Message) -> BusResult {
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_ref,
        LOAD | VALIDATE_LOADED,
    )
}

fn method_unref_unit(m: &mut Manager, message: &Message) -> BusResult {
    // The reference has kept the unit loaded, its unit file may be gone.
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_unref,
        GenericUnitOperationFlags::empty(),
    )
}

fn method_get_unit_processes(m: &mut Manager, message: &Message) -> BusResult {
    // As for killing.
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_get_processes,
        GenericUnitOperationFlags::empty(),
    )
}

fn method_attach_processes_to_unit(m: &mut Manager, message: &Message) -> BusResult {
    // A unit that is not loaded is stopped, so there is nothing to attach to.
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_attach_processes,
        VALIDATE_LOADED,
    )
}

fn method_remove_subgroup_from_unit(m: &mut Manager, message: &Message) -> BusResult {
    // Cleaning up is possible after the unit stopped.
    method_generic_unit_operation(
        m,
        message,
        None,
        bus_unit_method_remove_subgroup,
        LOAD | VALIDATE_LOADED,
    )
}

// Lists of units

fn reply_unit_info(m: &Manager, reply: &mut Message, u: UnitIdx) -> BusResult {
    let unit = &m[u];
    let job = unit.job.map(|j| &m[j]);
    Ok(reply.append(&(
        &unit.id,
        unit_description(m, u),
        unit.load_state.as_str(),
        unit_active_state(m, u).as_str(),
        unit_sub_state_to_string(m, u),
        unit_following(m, u).map(|f| &m[f].id),
        ObjectPath::new(unit_dbus_path(m, u)),
        job.map_or(0, |j| j.id),
        job.map(|j| j.job_type().as_str()),
        ObjectPath::new(job.map_or_else(|| "/".into(), job_dbus_path)),
    ))?)
}

const UNIT_INFO: &str = "(ssssssouso)";

fn method_list_units_by_names(m: &mut Manager, message: &Message) -> BusResult {
    let units = message.read_strv()?;
    if units.len() > m.units.len().max(MANAGER_MAX_NAMES / 2) {
        return Err(limits_exceeded("Too many unit names requested."));
    }

    let mut reply = message.new_method_return()?;
    reply.open_container(SD_BUS_TYPE_ARRAY, UNIT_INFO)?;
    for unit in units {
        if !unit_name_is_valid(unit, UnitNameFlags::ANY) {
            continue;
        }
        let u = bus_load_unit_by_name(m, message, unit)?;
        reply_unit_info(m, &mut reply, u)?;
    }
    reply.close_container()?;
    Ok(reply.send()?)
}

fn check_filters(states: &[String], patterns: &[String]) -> BusResult {
    if states.len() > MANAGER_MAX_STATES_PER_CALL {
        return Err(limits_exceeded("Too many states in a single query."));
    }
    check_patterns(patterns)
}

fn check_patterns(patterns: &[String]) -> BusResult {
    if patterns.len() > MANAGER_MAX_PATTERNS_PER_CALL {
        return Err(limits_exceeded("Too many patterns in a single query."));
    }
    Ok(())
}

fn list_units_filtered(
    m: &mut Manager,
    message: &Message,
    states: &[String],
    patterns: &[String],
) -> BusResult {
    check_filters(states, patterns)?;

    let mut reply = message.new_method_return()?;
    reply.open_container(SD_BUS_TYPE_ARRAY, UNIT_INFO)?;
    for (name, u) in &m.units {
        // Without aliases, and without units the client may not see.
        if *name == m[*u].id
            && mac_selinux_unit_access_check!(m, *u, message, "status").is_ok()
            && unit_passes_filter(m, *u, states, patterns)
        {
            reply_unit_info(m, &mut reply, *u)?;
        }
    }
    reply.close_container()?;
    Ok(reply.send()?)
}

fn method_list_units(m: &mut Manager, message: &Message) -> BusResult {
    list_units_filtered(m, message, &[], &[])
}

fn method_list_units_filtered(m: &mut Manager, message: &Message) -> BusResult {
    let states = read_string_list(message)?;
    list_units_filtered(m, message, &states, &[])
}

fn method_list_units_by_patterns(m: &mut Manager, message: &Message) -> BusResult {
    let states = read_string_list(message)?;
    let patterns = read_string_list(message)?;
    list_units_filtered(m, message, &states, &patterns)
}

// Transient units

fn transient_unit_from_message(
    m: &mut Manager,
    message: &Message,
    name: &str,
) -> BusResult<UnitIdx> {
    let u = manager_setup_transient_unit(m, name)?;
    bus_unit_set_properties(m, u, message, UnitWriteFlags::RUNTIME, false)?;

    if m[u].bus_track_add {
        bus_unit_track_add_sender(m, u, message)
            .map_err(|e| log_error_errno!(e, "Failed to watch sender"))?;
    }

    // What the properties do not say.
    unit_add_to_load_queue(m, u);
    manager_dispatch_load_queue(m);
    Ok(u)
}

/// Units that are created together with the one that is started, `a(sa(sv))`.
fn transient_aux_units_from_message(m: &mut Manager, message: &Message) -> BusResult {
    message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sa(sv))"))?;
    while message.enter_container(SD_BUS_TYPE_STRUCT, Some("sa(sv)"))? {
        transient_unit_from_message(m, message, message.read()?)?;
        message.exit_container()?;
    }
    Ok(message.exit_container()?)
}

fn method_start_transient_unit(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "start")?;

    let (name, smode): (&str, &str) = message.read_args()?;
    let mode = JobMode::from_string(smode)
        .ok_or_else(|| invalid_args(format!("Job mode {smode} is invalid.")))?;

    if !bus_verify_manage_units_async_impl(
        m,
        Some(name),
        Some("start"),
        Some("Authentication is required to start transient unit '$(unit)'."),
        message,
    )? {
        return Ok(());
    }

    let u = transient_unit_from_message(m, message, name)?;
    transient_aux_units_from_message(m, message)?;
    bus_unit_queue_job(
        m,
        u,
        message,
        JobType::Start,
        mode,
        BusUnitQueueFlags::empty(),
    )
}

// Jobs

fn get_job(m: &Manager, message: &Message) -> BusResult<JobIdx> {
    let id: u32 = message.read()?;
    m.job(id)
        .ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_JOB, format!("Job {id} does not exist.")))
}

fn method_get_job(m: &mut Manager, message: &Message) -> BusResult {
    let j = get_job(m, message)?;
    mac_selinux_unit_access_check!(m, m[j].unit, message, "status")?;
    Ok(message.reply_method_return(&(ObjectPath::new(job_dbus_path(&m[j])),))?)
}

fn method_get_job_waiting(m: &mut Manager, message: &Message) -> BusResult {
    let j = get_job(m, message)?;
    bus_job_method_get_waiting_jobs(m, j, message)
}

fn method_cancel_job(m: &mut Manager, message: &Message) -> BusResult {
    let j = get_job(m, message)?;
    bus_job_method_cancel(m, j, message)
}

fn method_clear_jobs(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;
    if !bus_verify_manage_units_async(m, message)? {
        return Ok(());
    }
    manager_clear_jobs(m);
    Ok(message.reply_method_return(&())?)
}

fn method_list_jobs(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "status")?;

    let mut reply = message.new_method_return()?;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(usssoo)")?;
    for j in m.jobs.values() {
        let (id, job_path, unit_id, unit_path, t) = describe_job(m, *j);
        reply.append(&(id, unit_id, t, m[*j].state.as_str(), job_path, unit_path))?;
    }
    reply.close_container()?;
    Ok(reply.send()?)
}

/// Queues what the markers of all units ask for.
fn method_enqueue_marked_jobs(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "start")?;
    if !bus_verify_manage_units_async(m, message)? {
        return Ok(());
    }

    log_info!(
        "Queuing reload/restart jobs for marked units{}",
        glyph(Glyph::Ellipsis)
    );

    let mut reply = message.new_method_return()?;
    reply.open_container(SD_BUS_TYPE_ARRAY, "o")?;
    let mut ret: Result<(), Errno> = Ok(());
    let units: Vec<UnitIdx> = m
        .units
        .iter()
        .filter(|(name, u)| **name == m[**u].id)
        .map(|(_, u)| *u)
        .collect();
    for u in units {
        let markers = m[u].markers;
        let has = |marker: UnitMarker| markers & 1 << marker as u32 != 0;
        let (t, flags) = if has(UnitMarker::NeedsRestart) {
            (JobType::TryRestart, BusUnitQueueFlags::empty())
        } else if has(UnitMarker::NeedsReload) {
            (JobType::TryRestart, BusUnitQueueFlags::RELOAD_IF_POSSIBLE)
        } else if has(UnitMarker::NeedsStop) {
            (JobType::Stop, BusUnitQueueFlags::empty())
        } else if has(UnitMarker::NeedsStart) {
            (JobType::Start, BusUnitQueueFlags::empty())
        } else {
            continue;
        };

        let r = mac_selinux_unit_access_check!(m, u, message, job_type_to_access_method(t))
            .and_then(|()| {
                bus_unit_queue_job_one(m, u, message, t, JobMode::Fail, flags, &mut reply)
            });
        if let Err(e) = r {
            if errno_is_resource(e.errno()) {
                return Err(e);
            }
            log_unit_warning_errno_field!(m, u, e, "Failed to enqueue marked job: {e}");
            ret = ret.and(Err(e.errno()));
        }
    }
    ret.map_err(|e| {
        Error::from_errno(
            e,
            format!(
                "Failed to enqueue some jobs, see logs for details: {}",
                strerror(e)
            ),
        )
    })?;
    reply.close_container()?;
    Ok(reply.send()?)
}

// The manager itself

fn method_reset_failed(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;
    if !bus_verify_manage_units_async(m, message)? {
        return Ok(());
    }
    manager_reset_failed(m);
    Ok(message.reply_method_return(&())?)
}

fn method_subscribe(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "status")?;

    // Private connections get all signals without this.
    if let Some(bus) = message.bus().filter(|b| Some(b) == m.bus.api_bus.as_ref()) {
        if m.bus.subscribed.is_none() {
            bus_track_new(m, &bus, BusTrackOwner::Subscribed, false)?;
        }
        if !bus_track_add_sender(m, BusTrackOwner::Subscribed, message)? {
            return Err(Error::new(
                BUS_ERROR_ALREADY_SUBSCRIBED,
                "Client is already subscribed.",
            ));
        }
    }
    Ok(message.reply_method_return(&())?)
}

fn method_unsubscribe(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "status")?;

    if message.bus() == m.bus.api_bus
        && !bus_track_remove_sender(m, BusTrackOwner::Subscribed, message)?
    {
        return Err(Error::new(
            BUS_ERROR_NOT_SUBSCRIBED,
            "Client is not subscribed.",
        ));
    }
    Ok(message.reply_method_return(&())?)
}

fn dump_impl(
    m: &mut Manager,
    message: &Message,
    patterns: &[String],
    reply: fn(&Message, &str) -> sd_basic::Result,
) -> BusResult {
    check_patterns(patterns)?;
    mac_selinux_access_check!(m, message, "status")?;

    // A dump takes long. Who wants more of them than the limit allows has to be allowed to. That is
    // only checked then, since it means to ask polkit.
    if !m.dump_ratelimit.below() {
        // "reload" can take as long, and SELinux knows no permission for this in particular.
        let allowed = mac_selinux_access_check!(m, message, "reload")
            .and_then(|()| bus_verify_bypass_dump_ratelimit_async(m, message));
        match allowed {
            Ok(true) => (),
            Ok(false) => return Ok(()),
            Err(_) => {
                let text = format!(
                    "Dump request rejected due to rate limit on unprivileged callers, blocked for {}.",
                    format_timespan(m.dump_ratelimit.left(), USEC_PER_SEC)
                );
                log_warning!("{text}");
                return Err(limits_exceeded(text));
            }
        }
    }

    let dump = manager_get_dump_string(m, patterns)?;
    Ok(reply(message, &dump)?)
}

fn reply_dump(message: &Message, dump: &str) -> sd_basic::Result {
    message.reply_method_return(&(dump,))
}

/// For dumps that do not fit into a message.
fn reply_dump_by_fd(message: &Message, dump: &str) -> sd_basic::Result {
    message.reply_method_return(&(UnixFd(memfd_new_and_seal_string(Some("dump"), dump)?),))
}

fn method_dump(m: &mut Manager, message: &Message) -> BusResult {
    dump_impl(m, message, &[], reply_dump)
}

fn method_dump_by_fd(m: &mut Manager, message: &Message) -> BusResult {
    dump_impl(m, message, &[], reply_dump_by_fd)
}

fn method_dump_units_matching_patterns(m: &mut Manager, message: &Message) -> BusResult {
    dump_impl(m, message, &read_string_list(message)?, reply_dump)
}

fn method_dump_units_matching_patterns_by_fd(m: &mut Manager, message: &Message) -> BusResult {
    dump_impl(m, message, &read_string_list(message)?, reply_dump_by_fd)
}

fn method_refuse_snapshot(_m: &mut Manager, _message: &Message) -> BusResult {
    Err(not_supported("Support for snapshots has been removed."))
}

fn method_start_aux_scope(_m: &mut Manager, _message: &Message) -> BusResult {
    Err(not_supported(
        "StartAuxiliaryScope() method has been removed.",
    ))
}

fn log_caller(m: &Manager, message: &Message, method: &str) {
    let mask = SD_BUS_CREDS_PID | SD_BUS_CREDS_PIDFD | SD_BUS_CREDS_AUGMENT;
    let pidref = match message.query_sender_creds(mask) {
        Err(e) => {
            log_debug_errno!(e.errno(), "Failed to get dbus sender creds, ignoring");
            PidRef::NULL
        }
        Ok(creds) => bus_creds_get_pidref(&creds).unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to get peer pidref, ignoring");
            PidRef::NULL
        }),
    };
    manager_log_caller(m, &pidref, method);
}

fn method_reload(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;
    if !bus_verify_reload_daemon_async(m, message)? {
        return Ok(());
    }
    log_caller(m, message, "Reload");

    // Normally a reply is sent before the next call is looked at. Checked before the rate limit, which
    // counts only what is done.
    if m.bus.pending_reload_message_dbus.is_some() || m.varlink.pending_reload_message.is_some() {
        log_warning!("Reloading request rejected, reply to previous reload still pending.");
        return Err(Error::from_errno(
            Errno::EBUSY,
            "Reload() request rejected, previous reload still in progress.",
        ));
    }

    // After the authorization, so that nobody else can use up the limit.
    if !m.reload_reexec_ratelimit.below() {
        log_warning!("Reloading request rejected due to rate limit.");
        return Err(limits_exceeded(
            "Reload() request rejected due to rate limit.",
        ));
    }

    // The reply is sent when the reload is done, that is how clients can wait for it.
    m.bus.pending_reload_message_dbus = Some(message.new_method_return()?);
    m.objective = ManagerObjective::Reload;
    Ok(())
}

/// Clients can wait for the end of their connection, there is no reply.
fn method_reexecute(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;
    if !bus_verify_reload_daemon_async(m, message)? {
        return Ok(());
    }
    log_caller(m, message, "Reexecution");

    if !m.reload_reexec_ratelimit.below() {
        log_warning!("Reexecution request rejected due to rate limit.");
        return Err(limits_exceeded(
            "Reexecute() request rejected due to rate limit.",
        ));
    }

    m.objective = ManagerObjective::Reexecute;
    Ok(())
}

fn method_exit(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "halt")?;

    // Allowed on a host as well, where systemd-shutdown makes a reboot of it.
    log_caller(m, message, "Exit");
    m.objective = ManagerObjective::Exit;
    Ok(message.reply_method_return(&())?)
}

fn check_system_manager(m: &Manager, what: &str) -> BusResult {
    if !m.is_system() {
        return Err(not_supported(format!(
            "{what} is only supported by system manager."
        )));
    }
    Ok(())
}

fn method_reboot(m: &mut Manager, message: &Message) -> BusResult {
    check_system_manager(m, "Reboot")?;
    mac_selinux_access_check!(m, message, "reboot")?;
    log_caller(m, message, "Reboot");
    m.objective = ManagerObjective::Reboot;
    Ok(message.reply_method_return(&())?)
}

fn method_soft_reboot(m: &mut Manager, message: &Message) -> BusResult {
    check_system_manager(m, "Soft reboot")?;
    mac_selinux_access_check!(m, message, "reboot")?;

    let root = Some(message.read::<&str>()?).filter(|r| !r.is_empty());
    if let Some(root) = root {
        if !path_is_valid(root) {
            return Err(invalid_args(format!(
                "New root directory '{root}' must be a valid path."
            )));
        }
        if !path_is_absolute(root) {
            return Err(invalid_args(format!(
                "New root directory path '{root}' is not absolute."
            )));
        }
    }

    log_caller(m, message, "Soft reboot");
    m.switch_root = root.map(path_simplify);
    m.objective = ManagerObjective::SoftReboot;
    Ok(message.reply_method_return(&())?)
}

fn method_poweroff(m: &mut Manager, message: &Message) -> BusResult {
    check_system_manager(m, "Powering off")?;
    mac_selinux_access_check!(m, message, "halt")?;
    log_caller(m, message, "Poweroff");
    m.objective = ManagerObjective::Poweroff;
    Ok(message.reply_method_return(&())?)
}

fn method_halt(m: &mut Manager, message: &Message) -> BusResult {
    check_system_manager(m, "Halt")?;
    mac_selinux_access_check!(m, message, "halt")?;
    log_caller(m, message, "Halt");
    m.objective = ManagerObjective::Halt;
    Ok(message.reply_method_return(&())?)
}

fn method_kexec(m: &mut Manager, message: &Message) -> BusResult {
    check_system_manager(m, "KExec")?;
    mac_selinux_access_check!(m, message, "reboot")?;
    log_caller(m, message, "Kexec");
    m.objective = ManagerObjective::Kexec;
    Ok(message.reply_method_return(&())?)
}

fn check_switch_root_directory(root: &str) -> BusResult {
    if !path_is_valid(root) {
        return Err(invalid_args("New root directory must be a valid path."));
    }
    if !path_is_absolute(root) {
        return Err(invalid_args(format!(
            "New root path '{root}' is not absolute."
        )));
    }
    let is_root = path_is_root(root).map_err(|e| {
        Error::from_errno(
            e,
            format!(
                "Failed to check if new root directory '{root}' is the same as old root: {}",
                strerror(e)
            ),
        )
    })?;
    if is_root {
        return Err(invalid_args(
            "New root directory cannot be the old root directory.",
        ));
    }
    Ok(())
}

fn check_switch_root_init(root: &str, init: &str) -> BusResult {
    if !path_is_valid(init) {
        return Err(invalid_args(format!(
            "Path to init binary '{init}' is not a valid path."
        )));
    }
    if !path_is_absolute(init) {
        return Err(invalid_args(format!(
            "Path to init binary '{init}' not absolute."
        )));
    }
    match chase_and_access(init, Some(root), ChaseFlags::PREFIX_ROOT, libc::X_OK) {
        Ok(()) => Ok(()),
        Err(Errno::EACCES) => Err(invalid_args(format!(
            "Init binary {init} is not executable."
        ))),
        Err(e) => Err(Error::from_errno(
            e,
            format!("Could not resolve init executable {init}: {}", strerror(e)),
        )),
    }
}

fn method_switch_root(m: &mut Manager, message: &Message) -> BusResult {
    check_system_manager(m, "Root switching")?;
    mac_selinux_access_check!(m, message, "reboot")?;

    let (mut root, init): (&str, &str) = message.read_args()?;
    if root.is_empty() {
        root = "/sysroot";
    } else {
        check_switch_root_directory(root)?;
    }

    if !in_initrd() {
        return Err(invalid_args(
            "Not in initrd, refusing switch-root operation.",
        ));
    }
    let is_os_tree = path_is_os_tree(root).map_err(|e| {
        Error::from_errno(
            e,
            format!(
                "Failed to determine whether root path '{root}' contains an OS tree: {}",
                strerror(e)
            ),
        )
    })?;
    if !is_os_tree {
        return Err(invalid_args(format!(
            "Specified switch root path '{root}' does not seem to be an OS tree. os-release file is missing."
        )));
    }

    let init = Some(init).filter(|i| !i.is_empty());
    if let Some(init) = init {
        check_switch_root_init(root, init)?;
    }

    m.switch_root = Some(path_simplify(root));
    m.switch_root_init = init.map(path_simplify);
    m.objective = ManagerObjective::SwitchRoot;
    Ok(message.reply_method_return(&())?)
}

fn method_set_environment(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;

    let plus = read_string_list(message)?;
    if plus.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(limits_exceeded(
            "Too many environment assignments in a single query.",
        ));
    }
    if !strv_env_is_valid(&plus) {
        return Err(invalid_args("Invalid environment assignments"));
    }

    if !bus_verify_set_environment_async(m, message)? {
        return Ok(());
    }
    manager_client_environment_modify(m, &[], &plus)?;
    Ok(message.reply_method_return(&())?)
}

fn method_unset_environment(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;

    let minus = read_string_list(message)?;
    if minus.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(limits_exceeded(
            "Too many environment variable names in a single query.",
        ));
    }
    if !strv_env_name_or_assignment_is_valid(&minus) {
        return Err(invalid_args(
            "Invalid environment variable names or assignments",
        ));
    }

    if !bus_verify_set_environment_async(m, message)? {
        return Ok(());
    }
    manager_client_environment_modify(m, &minus, &[])?;
    Ok(message.reply_method_return(&())?)
}

fn method_unset_and_set_environment(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;

    let minus = read_string_list(message)?;
    let plus = read_string_list(message)?;
    if plus.len() > ENVIRONMENT_ASSIGNMENTS_MAX || minus.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(limits_exceeded(
            "Too many environment variable names or assignments in a single query.",
        ));
    }
    if !strv_env_name_or_assignment_is_valid(&minus) {
        return Err(invalid_args(
            "Invalid environment variable names or assignments",
        ));
    }
    if !strv_env_is_valid(&plus) {
        return Err(invalid_args("Invalid environment assignments"));
    }

    if !bus_verify_set_environment_async(m, message)? {
        return Ok(());
    }
    manager_client_environment_modify(m, &minus, &plus)?;
    Ok(message.reply_method_return(&())?)
}

fn method_set_exit_code(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "exit")?;
    m.return_value = message.read()?;
    Ok(message.reply_method_return(&())?)
}

fn method_set_show_status(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "reload")?;
    if !bus_verify_set_environment_async(m, message)? {
        return Ok(());
    }

    let mode = match message.read()? {
        "" => None,
        t => Some(
            ShowStatus::from_string(t)
                .ok_or_else(|| invalid_args(format!("Invalid show status '{t}'")))?,
        ),
    };
    manager_override_show_status(m, mode, "bus");
    Ok(message.reply_method_return(&())?)
}

fn method_abandon_scope(m: &mut Manager, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    let u = bus_get_unit_by_name(m, message, name)?;
    if m[u].unit_type() != UnitType::Scope {
        return Err(invalid_args(format!(
            "Unit '{name}' is not a scope unit, refusing."
        )));
    }
    bus_scope_method_abandon(m, u, message)
}

// Dynamic users

fn check_dynamic_users(m: &Manager) -> BusResult {
    if !m.is_system() {
        return Err(not_supported(
            "Dynamic users are only supported in the system instance.",
        ));
    }
    Ok(())
}

fn method_lookup_dynamic_user_by_name(m: &mut Manager, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    check_dynamic_users(m)?;
    if !valid_user_group_name(name, ValidUserFlags::RELAX) {
        return Err(invalid_args(format!("User name invalid: {name}")));
    }

    match dynamic_user_lookup_name(m, name) {
        Err(Errno::ESRCH) => Err(Error::new(
            BUS_ERROR_NO_SUCH_DYNAMIC_USER,
            format!("Dynamic user {name} does not exist."),
        )),
        r => Ok(message.reply_method_return(&(r?,))?),
    }
}

fn method_lookup_dynamic_user_by_uid(m: &mut Manager, message: &Message) -> BusResult {
    let uid: u32 = message.read()?;
    check_dynamic_users(m)?;
    if !uid_is_valid(uid) {
        return Err(invalid_args(format!("User ID invalid: {uid}")));
    }

    match dynamic_user_lookup_uid(m, uid) {
        Err(Errno::ESRCH) => Err(Error::new(
            BUS_ERROR_NO_SUCH_DYNAMIC_USER,
            format!("Dynamic user ID {uid} does not exist."),
        )),
        r => Ok(message.reply_method_return(&(r?,))?),
    }
}

fn method_get_dynamic_users(m: &mut Manager, message: &Message) -> BusResult {
    check_dynamic_users(m)?;

    let mut users = Vec::new();
    for d in m.dynamic_users.values().filter_map(|d| d.upgrade()) {
        match dynamic_user_current(&d) {
            Ok(uid) => users.push((uid, d.name.clone())),
            // Not realized yet.
            Err(Errno::EAGAIN) => (),
            Err(_) => {
                return Err(Error::new(
                    SD_BUS_ERROR_FAILED,
                    "Failed to look up a dynamic user.",
                ));
            }
        }
    }
    Ok(message.reply_method_return(&(users,))?)
}

// Unit files

fn list_unit_files_by_patterns(
    m: &mut Manager,
    message: &Message,
    states: &[String],
    patterns: &[String],
) -> BusResult {
    check_filters(states, patterns)?;
    mac_selinux_access_check!(m, message, "status")?;

    let list = unit_file_get_list(m.runtime_scope, None, states, patterns)?;
    let list: Vec<_> = list
        .values()
        .map(|i| (i.path.as_str(), i.state.as_str()))
        .collect();
    Ok(message.reply_method_return(&(list,))?)
}

fn method_list_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    list_unit_files_by_patterns(m, message, &[], &[])
}

fn method_list_unit_files_by_patterns(m: &mut Manager, message: &Message) -> BusResult {
    let states = read_string_list(message)?;
    let patterns = read_string_list(message)?;
    list_unit_files_by_patterns(m, message, &states, &patterns)
}

fn method_get_unit_file_state(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "status")?;
    let state = unit_file_get_state(m.runtime_scope, None, message.read()?)?;
    Ok(message.reply_method_return(&(state.as_str(),))?)
}

fn method_get_default_target(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "status")?;
    match unit_file_get_default(m.runtime_scope, None) {
        Err(Errno::ERFKILL) => Err(Error::new(
            BUS_ERROR_UNIT_MASKED,
            "Default target unit file is masked.",
        )),
        r => Ok(message.reply_method_return(&(r?,))?),
    }
}

fn manager_unit_files_changed(m: &mut Manager, changes: &[InstallChange]) {
    if !install_changes_have_modification(changes) {
        return;
    }
    m.unit_file_state_outdated = true;
    if let Err(e) = send_signal(m, "UnitFilesChanged", |_| Ok(())) {
        log_debug!("Failed to send UnitFilesChanged signal, ignoring: {e}");
    }
}

/// Describes the first change that failed, `e` is for when there is none.
fn install_error(e: Errno, changes: &[InstallChange]) -> Error {
    match changes.iter().find(|c| c.result.is_err()) {
        None => e.into(),
        Some(c) => match install_change_dump_error(c) {
            Ok((message, name)) => Error::new(name, message),
            Err(e) => Error::from_errno(e, format!("File {}: {}", c.path, strerror(e))),
        },
    }
}

fn reply_install_changes(
    message: &Message,
    carries_install_info: Option<bool>,
    changes: &[InstallChange],
) -> BusResult {
    let good: Vec<_> = changes
        .iter()
        .filter_map(|c| {
            Some((
                c.result.ok()?.as_str(),
                c.path.as_str(),
                c.source.as_deref(),
            ))
        })
        .collect();
    // An error for the whole call only if there is nothing to report besides it.
    if good.is_empty() && !changes.is_empty() {
        return Err(install_error(Errno::EINVAL, changes));
    }

    let mut reply = message.new_method_return()?;
    if let Some(b) = carries_install_info {
        reply.append(&b)?;
    }
    reply.append(&good)?;
    Ok(reply.send()?)
}

/// Does something to unit files, and tells everybody. `None` stands for an operation that does not
/// say whether the units had anything to install.
fn change_unit_files(
    m: &mut Manager,
    message: &Message,
    call: impl FnOnce(RuntimeScope, &mut Vec<InstallChange>) -> sd_basic::Result<Option<bool>>,
) -> BusResult {
    let mut changes = Vec::new();
    let r = call(m.runtime_scope, &mut changes);
    manager_unit_files_changed(m, &changes);
    match r {
        Err(e) => Err(install_error(e, &changes)),
        Ok(carries_install_info) => reply_install_changes(message, carries_install_info, &changes),
    }
}

type UnitFileCall = fn(
    RuntimeScope,
    UnitFileFlags,
    Option<&str>,
    &[String],
    &mut Vec<InstallChange>,
) -> sd_basic::Result<Option<bool>>;

fn unit_file_bools_to_flags(runtime: bool, force: bool) -> UnitFileFlags {
    let mut flags = UnitFileFlags::empty();
    flags.set(UnitFileFlags::RUNTIME, runtime);
    flags.set(UnitFileFlags::FORCE, force);
    flags
}

fn read_unit_file_flags(message: &Message) -> BusResult<UnitFileFlags> {
    let flags = u32::try_from(message.read::<u64>()?)
        .ok()
        .and_then(UnitFileFlags::from_bits)
        .filter(|f| UnitFileFlags::MASK_PUBLIC.contains(*f));
    Ok(flags.ok_or(Errno::EINVAL)?)
}

fn method_enable_unit_files_generic(
    m: &mut Manager,
    message: &Message,
    call: UnitFileCall,
) -> BusResult {
    let l = read_string_list(message)?;
    let flags = if message.is_method_call(None, Some("EnableUnitFilesWithFlags")) {
        read_unit_file_flags(message)?
    } else {
        let (runtime, force) = message.read_args()?;
        unit_file_bools_to_flags(runtime, force)
    };

    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }
    change_unit_files(m, message, |scope, changes| {
        call(scope, flags, None, &l, changes)
    })
}

fn method_enable_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_enable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_enable(scope, flags, root, l, changes).map(|n| Some(n != 0))
    })
}

fn method_enable_unit_files_with_flags(m: &mut Manager, message: &Message) -> BusResult {
    method_enable_unit_files(m, message)
}

fn method_reenable_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_enable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_reenable(scope, flags, root, l, changes).map(|n| Some(n != 0))
    })
}

fn method_link_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_enable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_link(scope, flags, root, l, changes).map(|()| None)
    })
}

fn method_preset_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_enable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_preset(scope, flags, root, l, UnitFilePresetMode::Full, changes)
            .map(|n| Some(n != 0))
    })
}

fn method_mask_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_enable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_mask(scope, flags, root, l, changes).map(|()| None)
    })
}

fn parse_preset_mode(mode: &str) -> BusResult<UnitFilePresetMode> {
    if mode.is_empty() {
        return Ok(UnitFilePresetMode::Full);
    }
    Ok(UnitFilePresetMode::from_string(mode).ok_or(Errno::EINVAL)?)
}

fn method_preset_unit_files_with_mode(m: &mut Manager, message: &Message) -> BusResult {
    let l = read_string_list(message)?;
    let (mode, runtime, force): (&str, bool, bool) = message.read_args()?;
    let flags = unit_file_bools_to_flags(runtime, force);
    let mode = parse_preset_mode(mode)?;

    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }
    change_unit_files(m, message, |scope, changes| {
        unit_file_preset(scope, flags, None, &l, mode, changes).map(|n| Some(n != 0))
    })
}

fn method_disable_unit_files_generic(
    m: &mut Manager,
    message: &Message,
    call: UnitFileCall,
) -> BusResult {
    let l = read_string_list(message)?;
    let with_flags = [
        "DisableUnitFilesWithFlags",
        "DisableUnitFilesWithFlagsAndInstallInfo",
    ];
    let flags = if message
        .member()
        .is_some_and(|member| with_flags.contains(&member))
    {
        let flags = read_unit_file_flags(message)?;
        if flags.contains(UnitFileFlags::FORCE) {
            return Err(Errno::EINVAL.into());
        }
        flags
    } else {
        unit_file_bools_to_flags(message.read()?, false)
    };

    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }
    change_unit_files(m, message, |scope, changes| {
        call(scope, flags, None, &l, changes)
    })
}

fn method_disable_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_disable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_disable(scope, flags, root, l, changes).map(|_| None)
    })
}

fn method_disable_unit_files_with_flags(m: &mut Manager, message: &Message) -> BusResult {
    method_disable_unit_files(m, message)
}

fn method_disable_unit_files_with_flags_and_install_info(
    m: &mut Manager,
    message: &Message,
) -> BusResult {
    method_disable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_disable(scope, flags, root, l, changes).map(Some)
    })
}

fn method_unmask_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    method_disable_unit_files_generic(m, message, |scope, flags, root, l, changes| {
        unit_file_unmask(scope, flags, root, l, changes).map(|()| None)
    })
}

fn method_revert_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    let l = read_string_list(message)?;
    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }
    change_unit_files(m, message, |scope, changes| {
        unit_file_revert(scope, None, &l, changes).map(|()| None)
    })
}

fn method_set_default_target(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "enable")?;

    let (name, force): (&str, bool) = message.read_args()?;
    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }
    let flags = unit_file_bools_to_flags(false, force);
    change_unit_files(m, message, |scope, changes| {
        unit_file_set_default(scope, flags, None, name, changes).map(|()| None)
    })
}

fn method_preset_all_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    mac_selinux_access_check!(m, message, "enable")?;

    let (mode, runtime, force): (&str, bool, bool) = message.read_args()?;
    let flags = unit_file_bools_to_flags(runtime, force);
    let mode = parse_preset_mode(mode)?;

    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }
    change_unit_files(m, message, |scope, changes| {
        unit_file_preset_all(scope, flags, None, mode, changes).map(|_| None)
    })
}

fn method_add_dependency_unit_files(m: &mut Manager, message: &Message) -> BusResult {
    if !bus_verify_manage_unit_files_async(m, message)? {
        return Ok(());
    }

    let l = read_string_list(message)?;
    let (target, t, runtime, force): (&str, &str, bool, bool) = message.read_args()?;
    let flags = unit_file_bools_to_flags(runtime, force);
    let dep = UnitDependency::from_string(t)
        .filter(|d| matches!(d, UnitDependency::Wants | UnitDependency::Requires))
        .ok_or(Errno::EINVAL)?;
    change_unit_files(m, message, |scope, changes| {
        unit_file_add_dependency(scope, flags, None, &l, target, dep, changes).map(|_| None)
    })
}

/// The symlinks that disabling the unit would remove.
fn method_get_unit_file_links(m: &mut Manager, message: &Message) -> BusResult {
    let (name, runtime): (&str, bool) = message.read_args()?;
    let flags = UnitFileFlags::DRY_RUN | unit_file_bools_to_flags(runtime, false);
    let mut changes = Vec::new();
    unit_file_disable(
        m.runtime_scope,
        flags,
        None,
        &[name.to_owned()],
        &mut changes,
    )
    .map_err(|e| log_error_errno!(e, "Failed to get file links for {name}"))?;

    let links: Vec<_> = changes
        .iter()
        .filter(|c| c.result == Ok(InstallChangeType::Unlink))
        .map(|c| c.path.as_str())
        .collect();
    Ok(message.reply_method_return(&(links,))?)
}

macro_rules! manager_property {
    ($name:expr, $signature:expr, |$m:ident| $value:expr, $flags:expr) => {
        BusVtable::property(
            $name,
            $signature,
            |$m, _, reply| Ok(reply.append(&$value)?),
            $flags,
        )
    };
}

macro_rules! writable_property {
    ($name:expr, $signature:expr, |$m:ident| $value:expr, $set:expr, $flags:expr) => {
        BusVtable::writable_property(
            $name,
            $signature,
            |$m, _, reply| Ok(reply.append(&$value)?),
            |m, _, value| $set(m, value),
            $flags,
        )
    };
}

macro_rules! timestamp_property {
    ($name:expr, $timestamp:ident, $clock:ident) => {
        manager_property!(
            $name,
            "t",
            |m| m.timestamps[ManagerTimestamp::$timestamp as usize].$clock,
            CONST
        )
    };
}

macro_rules! rlimit_property {
    ($name:expr, $resource:ident, $is_soft:expr) => {
        BusVtable::property(
            $name,
            "t",
            |m, _, reply| {
                let resource = libc::$resource;
                bus_property_get_rlimit(
                    reply,
                    m.defaults.rlimit[resource as usize].as_ref(),
                    resource,
                    $is_soft,
                )
            },
            CONST,
        )
    };
}

macro_rules! watchdog_property {
    ($name:expr, $watchdog:ident, $flags:expr) => {
        writable_property!(
            $name,
            "t",
            |m| manager_get_watchdog(m, WatchdogType::$watchdog),
            |m: &mut Manager, value: &Message| -> BusResult {
                manager_override_watchdog(m, WatchdogType::$watchdog, value.read()?);
                Ok(())
            },
            $flags
        )
    };
}

macro_rules! pressure_threshold_property {
    ($name:expr, $resource:ident) => {
        manager_property!(
            $name,
            "t",
            |m| m.defaults.pressure[PressureResource::$resource as usize].threshold_usec,
            0
        )
    };
}

macro_rules! pressure_watch_property {
    ($name:expr, $resource:ident) => {
        manager_property!(
            $name,
            "s",
            |m| m.defaults.pressure[PressureResource::$resource as usize]
                .watch
                .map(|w| w.as_str()),
            0
        )
    };
}

pub static BUS_MANAGER_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        manager_property!("Version", "s", |_m| GIT_VERSION, CONST),
        manager_property!("Features", "s", |_m| SYSTEMD_FEATURES, CONST),
        manager_property!(
            "Virtualization",
            "s",
            |_m| property_get_virtualization(),
            CONST
        ),
        manager_property!(
            "ConfidentialVirtualization",
            "s",
            |_m| property_get_confidential_virtualization(),
            CONST
        ),
        manager_property!(
            "Architecture",
            "s",
            |_m| uname_architecture().as_str(),
            CONST
        ),
        manager_property!("Tainted", "s", |_m| taint_string(), CONST),
        timestamp_property!("FirmwareTimestamp", Firmware, realtime),
        timestamp_property!("FirmwareTimestampMonotonic", Firmware, monotonic),
        timestamp_property!("LoaderTimestamp", Loader, realtime),
        timestamp_property!("LoaderTimestampMonotonic", Loader, monotonic),
        timestamp_property!("KernelTimestamp", Kernel, realtime),
        timestamp_property!("KernelTimestampMonotonic", Kernel, monotonic),
        timestamp_property!("InitRDTimestamp", Initrd, realtime),
        timestamp_property!("InitRDTimestampMonotonic", Initrd, monotonic),
        timestamp_property!("UserspaceTimestamp", Userspace, realtime),
        timestamp_property!("UserspaceTimestampMonotonic", Userspace, monotonic),
        timestamp_property!("FinishTimestamp", Finish, realtime),
        timestamp_property!("FinishTimestampMonotonic", Finish, monotonic),
        timestamp_property!("ShutdownStartTimestamp", ShutdownStart, realtime),
        timestamp_property!("ShutdownStartTimestampMonotonic", ShutdownStart, monotonic),
        timestamp_property!("ShutdownFinishTimestamp", ShutdownFinish, realtime),
        timestamp_property!(
            "ShutdownFinishTimestampMonotonic",
            ShutdownFinish,
            monotonic
        ),
        timestamp_property!(
            "PreviousShutdownStartTimestamp",
            PreviousShutdownStart,
            realtime
        ),
        timestamp_property!(
            "PreviousShutdownStartTimestampMonotonic",
            PreviousShutdownStart,
            monotonic
        ),
        timestamp_property!(
            "PreviousShutdownFinishTimestamp",
            PreviousShutdownFinish,
            realtime
        ),
        timestamp_property!(
            "PreviousShutdownFinishTimestampMonotonic",
            PreviousShutdownFinish,
            monotonic
        ),
        timestamp_property!(
            "PreviousShutdownLateStartTimestamp",
            PreviousShutdownLateStart,
            realtime
        ),
        timestamp_property!(
            "PreviousShutdownLateStartTimestampMonotonic",
            PreviousShutdownLateStart,
            monotonic
        ),
        timestamp_property!(
            "PreviousShutdownLateFinishTimestamp",
            PreviousShutdownLateFinish,
            realtime
        ),
        timestamp_property!(
            "PreviousShutdownLateFinishTimestampMonotonic",
            PreviousShutdownLateFinish,
            monotonic
        ),
        timestamp_property!("SecurityStartTimestamp", SecurityStart, realtime),
        timestamp_property!("SecurityStartTimestampMonotonic", SecurityStart, monotonic),
        timestamp_property!("SecurityFinishTimestamp", SecurityFinish, realtime),
        timestamp_property!(
            "SecurityFinishTimestampMonotonic",
            SecurityFinish,
            monotonic
        ),
        timestamp_property!("GeneratorsStartTimestamp", GeneratorsStart, realtime),
        timestamp_property!(
            "GeneratorsStartTimestampMonotonic",
            GeneratorsStart,
            monotonic
        ),
        timestamp_property!("GeneratorsFinishTimestamp", GeneratorsFinish, realtime),
        timestamp_property!(
            "GeneratorsFinishTimestampMonotonic",
            GeneratorsFinish,
            monotonic
        ),
        timestamp_property!("UnitsLoadStartTimestamp", UnitsLoadStart, realtime),
        timestamp_property!(
            "UnitsLoadStartTimestampMonotonic",
            UnitsLoadStart,
            monotonic
        ),
        timestamp_property!("UnitsLoadFinishTimestamp", UnitsLoadFinish, realtime),
        timestamp_property!(
            "UnitsLoadFinishTimestampMonotonic",
            UnitsLoadFinish,
            monotonic
        ),
        timestamp_property!("UnitsLoadTimestamp", UnitsLoad, realtime),
        timestamp_property!("UnitsLoadTimestampMonotonic", UnitsLoad, monotonic),
        timestamp_property!(
            "InitRDSecurityStartTimestamp",
            InitrdSecurityStart,
            realtime
        ),
        timestamp_property!(
            "InitRDSecurityStartTimestampMonotonic",
            InitrdSecurityStart,
            monotonic
        ),
        timestamp_property!(
            "InitRDSecurityFinishTimestamp",
            InitrdSecurityFinish,
            realtime
        ),
        timestamp_property!(
            "InitRDSecurityFinishTimestampMonotonic",
            InitrdSecurityFinish,
            monotonic
        ),
        timestamp_property!(
            "InitRDGeneratorsStartTimestamp",
            InitrdGeneratorsStart,
            realtime
        ),
        timestamp_property!(
            "InitRDGeneratorsStartTimestampMonotonic",
            InitrdGeneratorsStart,
            monotonic
        ),
        timestamp_property!(
            "InitRDGeneratorsFinishTimestamp",
            InitrdGeneratorsFinish,
            realtime
        ),
        timestamp_property!(
            "InitRDGeneratorsFinishTimestampMonotonic",
            InitrdGeneratorsFinish,
            monotonic
        ),
        timestamp_property!(
            "InitRDUnitsLoadStartTimestamp",
            InitrdUnitsLoadStart,
            realtime
        ),
        timestamp_property!(
            "InitRDUnitsLoadStartTimestampMonotonic",
            InitrdUnitsLoadStart,
            monotonic
        ),
        timestamp_property!(
            "InitRDUnitsLoadFinishTimestamp",
            InitrdUnitsLoadFinish,
            realtime
        ),
        timestamp_property!(
            "InitRDUnitsLoadFinishTimestampMonotonic",
            InitrdUnitsLoadFinish,
            monotonic
        ),
        writable_property!(
            "LogLevel",
            "s",
            |_m| log_level_to_string_alloc(),
            property_set_log_level,
            0
        ),
        writable_property!(
            "LogTarget",
            "s",
            |_m| log_get_target().as_str(),
            property_set_log_target,
            0
        ),
        manager_property!("NNames", "u", |m| m.units.len() as u32, 0),
        manager_property!(
            "NFailedUnits",
            "u",
            |m| m.failed_units.len() as u32,
            EMITS_CHANGE
        ),
        manager_property!("NJobs", "u", |m| m.jobs.len() as u32, 0),
        manager_property!("NInstalledJobs", "u", |m| m.n_installed_jobs, 0),
        manager_property!("NFailedJobs", "u", |m| m.n_failed_jobs, 0),
        manager_property!(
            "TransactionsWithOrderingCycle",
            "at",
            |m| property_get_transactions_with_cycle(m),
            0
        ),
        manager_property!("Progress", "d", |m| manager_get_progress(m), 0),
        manager_property!(
            "Environment",
            "as",
            |m| manager_get_effective_environment(m),
            0
        ),
        manager_property!("ConfirmSpawn", "b", |m| m.confirm_spawn.is_some(), CONST),
        manager_property!("ShowStatus", "b", |m| manager_get_show_status_on(m), 0),
        manager_property!("UnitPath", "as", |m| m.lookup_paths.search_path, CONST),
        manager_property!(
            "DefaultStandardOutput",
            "s",
            |m| m.defaults.std_output.as_str(),
            CONST
        ),
        manager_property!(
            "DefaultStandardError",
            "s",
            |m| m.defaults.std_error.as_str(),
            CONST
        ),
        manager_property!("WatchdogDevice", "s", |_m| watchdog_get_device(), CONST),
        manager_property!(
            "WatchdogLastPingTimestamp",
            "t",
            |_m| watchdog_get_last_ping(libc::CLOCK_REALTIME),
            0
        ),
        manager_property!(
            "WatchdogLastPingTimestampMonotonic",
            "t",
            |_m| watchdog_get_last_ping(libc::CLOCK_MONOTONIC),
            0
        ),
        watchdog_property!("RuntimeWatchdogUSec", Runtime, 0),
        watchdog_property!("RuntimeWatchdogPreUSec", Pretimeout, 0),
        writable_property!(
            "RuntimeWatchdogPreGovernor",
            "s",
            |m| m.watchdog_pretimeout_governor,
            property_set_pretimeout_watchdog_governor,
            0
        ),
        watchdog_property!("RebootWatchdogUSec", Reboot, 0),
        // Former names.
        watchdog_property!("ShutdownWatchdogUSec", Reboot, HIDDEN),
        watchdog_property!("KExecWatchdogUSec", Kexec, 0),
        writable_property!(
            "ServiceWatchdogs",
            "b",
            |m| m.service_watchdogs,
            property_set_service_watchdogs,
            0
        ),
        manager_property!("ControlGroup", "s", |m| m.cgroup_root, 0),
        manager_property!("SystemState", "s", |m| manager_state(m).as_str(), 0),
        manager_property!("ExitCode", "y", |m| m.return_value, 0),
        manager_property!(
            "DefaultTimerAccuracyUSec",
            "t",
            |m| m.defaults.timer_accuracy_usec,
            CONST
        ),
        manager_property!(
            "DefaultTimeoutStartUSec",
            "t",
            |m| m.defaults.timeout_start_usec,
            CONST
        ),
        manager_property!(
            "DefaultTimeoutStopUSec",
            "t",
            |m| m.defaults.timeout_stop_usec,
            CONST
        ),
        manager_property!(
            "DefaultTimeoutAbortUSec",
            "t",
            |m| m.defaults.default_timeout_abort_usec(),
            0
        ),
        manager_property!(
            "DefaultDeviceTimeoutUSec",
            "t",
            |m| m.defaults.device_timeout_usec,
            CONST
        ),
        manager_property!(
            "DefaultRestartUSec",
            "t",
            |m| m.defaults.restart_usec,
            CONST
        ),
        manager_property!(
            "DefaultStartLimitIntervalUSec",
            "t",
            |m| m.defaults.start_limit.interval,
            CONST
        ),
        // Former names.
        manager_property!(
            "DefaultStartLimitIntervalSec",
            "t",
            |m| m.defaults.start_limit.interval,
            CONST | HIDDEN
        ),
        manager_property!(
            "DefaultStartLimitInterval",
            "t",
            |m| m.defaults.start_limit.interval,
            CONST | HIDDEN
        ),
        manager_property!(
            "DefaultStartLimitBurst",
            "u",
            |m| m.defaults.start_limit.burst,
            CONST
        ),
        manager_property!(
            "EventLoopRateLimitIntervalUSec",
            "t",
            |m| m.event_loop_ratelimit.interval,
            CONST
        ),
        manager_property!(
            "EventLoopRateLimitBurst",
            "u",
            |m| m.event_loop_ratelimit.burst,
            CONST
        ),
        manager_property!(
            "DefaultIOAccounting",
            "b",
            |m| m.defaults.io_accounting,
            CONST
        ),
        manager_property!(
            "DefaultIPAccounting",
            "b",
            |m| m.defaults.ip_accounting,
            CONST
        ),
        manager_property!(
            "DefaultMemoryAccounting",
            "b",
            |m| m.defaults.memory_accounting,
            CONST
        ),
        manager_property!(
            "DefaultTasksAccounting",
            "b",
            |m| m.defaults.tasks_accounting,
            CONST
        ),
        rlimit_property!("DefaultLimitCPU", RLIMIT_CPU, false),
        rlimit_property!("DefaultLimitCPUSoft", RLIMIT_CPU, true),
        rlimit_property!("DefaultLimitFSIZE", RLIMIT_FSIZE, false),
        rlimit_property!("DefaultLimitFSIZESoft", RLIMIT_FSIZE, true),
        rlimit_property!("DefaultLimitDATA", RLIMIT_DATA, false),
        rlimit_property!("DefaultLimitDATASoft", RLIMIT_DATA, true),
        rlimit_property!("DefaultLimitSTACK", RLIMIT_STACK, false),
        rlimit_property!("DefaultLimitSTACKSoft", RLIMIT_STACK, true),
        rlimit_property!("DefaultLimitCORE", RLIMIT_CORE, false),
        rlimit_property!("DefaultLimitCORESoft", RLIMIT_CORE, true),
        rlimit_property!("DefaultLimitRSS", RLIMIT_RSS, false),
        rlimit_property!("DefaultLimitRSSSoft", RLIMIT_RSS, true),
        rlimit_property!("DefaultLimitNOFILE", RLIMIT_NOFILE, false),
        rlimit_property!("DefaultLimitNOFILESoft", RLIMIT_NOFILE, true),
        rlimit_property!("DefaultLimitAS", RLIMIT_AS, false),
        rlimit_property!("DefaultLimitASSoft", RLIMIT_AS, true),
        rlimit_property!("DefaultLimitNPROC", RLIMIT_NPROC, false),
        rlimit_property!("DefaultLimitNPROCSoft", RLIMIT_NPROC, true),
        rlimit_property!("DefaultLimitMEMLOCK", RLIMIT_MEMLOCK, false),
        rlimit_property!("DefaultLimitMEMLOCKSoft", RLIMIT_MEMLOCK, true),
        rlimit_property!("DefaultLimitLOCKS", RLIMIT_LOCKS, false),
        rlimit_property!("DefaultLimitLOCKSSoft", RLIMIT_LOCKS, true),
        rlimit_property!("DefaultLimitSIGPENDING", RLIMIT_SIGPENDING, false),
        rlimit_property!("DefaultLimitSIGPENDINGSoft", RLIMIT_SIGPENDING, true),
        rlimit_property!("DefaultLimitMSGQUEUE", RLIMIT_MSGQUEUE, false),
        rlimit_property!("DefaultLimitMSGQUEUESoft", RLIMIT_MSGQUEUE, true),
        rlimit_property!("DefaultLimitNICE", RLIMIT_NICE, false),
        rlimit_property!("DefaultLimitNICESoft", RLIMIT_NICE, true),
        rlimit_property!("DefaultLimitRTPRIO", RLIMIT_RTPRIO, false),
        rlimit_property!("DefaultLimitRTPRIOSoft", RLIMIT_RTPRIO, true),
        rlimit_property!("DefaultLimitRTTIME", RLIMIT_RTTIME, false),
        rlimit_property!("DefaultLimitRTTIMESoft", RLIMIT_RTTIME, true),
        manager_property!(
            "DefaultTasksMax",
            "t",
            |m| cgroup_tasks_max_resolve(&m.defaults.tasks_max),
            0
        ),
        pressure_threshold_property!("DefaultMemoryPressureThresholdUSec", Memory),
        pressure_watch_property!("DefaultMemoryPressureWatch", Memory),
        pressure_threshold_property!("DefaultCPUPressureThresholdUSec", Cpu),
        pressure_watch_property!("DefaultCPUPressureWatch", Cpu),
        pressure_threshold_property!("DefaultIOPressureThresholdUSec", Io),
        pressure_watch_property!("DefaultIOPressureWatch", Io),
        manager_property!("TimerSlackNSec", "t", |_m| proc_get_timerslack(), CONST),
        manager_property!(
            "DefaultOOMPolicy",
            "s",
            |m| m.defaults.oom_policy.as_str(),
            CONST
        ),
        manager_property!(
            "DefaultOOMScoreAdjust",
            "i",
            |m| property_get_oom_score_adjust(m),
            CONST
        ),
        manager_property!(
            "DefaultRestrictSUIDSGID",
            "b",
            |m| m.defaults.restrict_suid_sgid,
            CONST
        ),
        manager_property!(
            "CtrlAltDelBurstAction",
            "s",
            |m| m.cad_burst_action.as_str(),
            CONST
        ),
        manager_property!("SoftRebootsCount", "u", |m| m.soft_reboots_count, CONST),
        manager_property!("KExecCount", "u", |m| m.kexec_count, CONST),
        manager_property!("ReloadCount", "t", |m| m.reload_count, 0),
        manager_property!(
            "DefaultMemoryZSwapWriteback",
            "b",
            |m| m.defaults.memory_zswap_writeback,
            CONST
        ),
        // Settings that do not exist anymore.
        manager_property!(
            "DefaultBlockIOAccounting",
            "b",
            |_m| false,
            CONST | DEPRECATED | HIDDEN
        ),
        manager_property!(
            "DefaultCPUAccounting",
            "b",
            |_m| true,
            CONST | DEPRECATED | HIDDEN
        ),
        BusVtable::method(
            "GetUnit",
            &[("s", "name")],
            &[("o", "unit")],
            |m, _, message| method_get_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitByPID",
            &[("u", "pid")],
            &[("o", "unit")],
            |m, _, message| method_get_unit_by_pid(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitByInvocationID",
            &[("ay", "invocation_id")],
            &[("o", "unit")],
            |m, _, message| method_get_unit_by_invocation_id(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitByControlGroup",
            &[("s", "cgroup")],
            &[("o", "unit")],
            |m, _, message| method_get_unit_by_control_group(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitByPIDFD",
            &[("h", "pidfd")],
            &[("o", "unit"), ("s", "unit_id"), ("ay", "invocation_id")],
            |m, _, message| method_get_unit_by_pidfd(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "LoadUnit",
            &[("s", "name")],
            &[("o", "unit")],
            |m, _, message| method_load_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "StartUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_start_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "StartUnitWithFlags",
            &[("s", "name"), ("s", "mode"), ("t", "flags")],
            &[("o", "job")],
            |m, _, message| method_start_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "StartUnitReplace",
            &[("s", "old_unit"), ("s", "new_unit"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_start_unit_replace(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "StopUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_stop_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ReloadUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_reload_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "RestartUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_restart_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "TryRestartUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_try_restart_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ReloadOrRestartUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_reload_or_restart_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ReloadOrTryRestartUnit",
            &[("s", "name"), ("s", "mode")],
            &[("o", "job")],
            |m, _, message| method_reload_or_try_restart_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "EnqueueUnitJob",
            &[("s", "name"), ("s", "job_type"), ("s", "job_mode")],
            &[
                ("u", "job_id"),
                ("o", "job_path"),
                ("s", "unit_id"),
                ("o", "unit_path"),
                ("s", "job_type"),
                ("a(uosos)", "affected_jobs"),
            ],
            |m, _, message| method_enqueue_unit_job(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "EnqueueUnitJobMany",
            &[
                ("as", "units"),
                ("s", "job_type"),
                ("s", "job_mode"),
                ("t", "flags"),
            ],
            &[("a(uosos)", "jobs")],
            |m, _, message| method_enqueue_unit_job_many(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "KillUnit",
            &[("s", "name"), ("s", "whom"), ("i", "signal")],
            &[],
            |m, _, message| method_kill_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "KillUnitSubgroup",
            &[
                ("s", "name"),
                ("s", "whom"),
                ("s", "subgroup"),
                ("i", "signal"),
            ],
            &[],
            |m, _, message| method_kill_unit_subgroup(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "QueueSignalUnit",
            &[
                ("s", "name"),
                ("s", "whom"),
                ("i", "signal"),
                ("i", "value"),
            ],
            &[],
            |m, _, message| method_kill_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "CleanUnit",
            &[("s", "name"), ("as", "mask")],
            &[],
            |m, _, message| method_clean_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "FreezeUnit",
            &[("s", "name")],
            &[],
            |m, _, message| method_freeze_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ThawUnit",
            &[("s", "name")],
            &[],
            |m, _, message| method_thaw_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ResetFailedUnit",
            &[("s", "name")],
            &[],
            |m, _, message| method_reset_failed_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "SetUnitProperties",
            &[("s", "name"), ("b", "runtime"), ("a(sv)", "properties")],
            &[],
            |m, _, message| method_set_unit_properties(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "BindMountUnit",
            &[
                ("s", "name"),
                ("s", "source"),
                ("s", "destination"),
                ("b", "read_only"),
                ("b", "mkdir"),
            ],
            &[],
            |m, _, message| method_bind_mount_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "MountImageUnit",
            &[
                ("s", "name"),
                ("s", "source"),
                ("s", "destination"),
                ("b", "read_only"),
                ("b", "mkdir"),
                ("a(ss)", "options"),
            ],
            &[],
            |m, _, message| method_mount_image_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "RefUnit",
            &[("s", "name")],
            &[],
            |m, _, message| method_ref_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "UnrefUnit",
            &[("s", "name")],
            &[],
            |m, _, message| method_unref_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "StartTransientUnit",
            &[
                ("s", "name"),
                ("s", "mode"),
                ("a(sv)", "properties"),
                ("a(sa(sv))", "aux"),
            ],
            &[("o", "job")],
            |m, _, message| method_start_transient_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitProcesses",
            &[("s", "name")],
            &[("a(sus)", "processes")],
            |m, _, message| method_get_unit_processes(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "AttachProcessesToUnit",
            &[("s", "unit_name"), ("s", "subcgroup"), ("au", "pids")],
            &[],
            |m, _, message| method_attach_processes_to_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "RemoveSubgroupFromUnit",
            &[("s", "unit_name"), ("s", "subcgroup"), ("t", "flags")],
            &[],
            |m, _, message| method_remove_subgroup_from_unit(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "AbandonScope",
            &[("s", "name")],
            &[],
            |m, _, message| method_abandon_scope(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetJob",
            &[("u", "id")],
            &[("o", "job")],
            |m, _, message| method_get_job(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetJobAfter",
            &[("u", "id")],
            &[("a(usssoo)", "jobs")],
            |m, _, message| method_get_job_waiting(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetJobBefore",
            &[("u", "id")],
            &[("a(usssoo)", "jobs")],
            |m, _, message| method_get_job_waiting(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "CancelJob",
            &[("u", "id")],
            &[],
            |m, _, message| method_cancel_job(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ClearJobs",
            &[],
            &[],
            |m, _, message| method_clear_jobs(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ResetFailed",
            &[],
            &[],
            |m, _, message| method_reset_failed(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "SetShowStatus",
            &[("s", "mode")],
            &[],
            |m, _, message| method_set_show_status(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListUnits",
            &[],
            &[("a(ssssssouso)", "units")],
            |m, _, message| method_list_units(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListUnitsFiltered",
            &[("as", "states")],
            &[("a(ssssssouso)", "units")],
            |m, _, message| method_list_units_filtered(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListUnitsByPatterns",
            &[("as", "states"), ("as", "patterns")],
            &[("a(ssssssouso)", "units")],
            |m, _, message| method_list_units_by_patterns(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListUnitsByNames",
            &[("as", "names")],
            &[("a(ssssssouso)", "units")],
            |m, _, message| method_list_units_by_names(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListJobs",
            &[],
            &[("a(usssoo)", "jobs")],
            |m, _, message| method_list_jobs(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "Subscribe",
            &[],
            &[],
            |m, _, message| method_subscribe(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "Unsubscribe",
            &[],
            &[],
            |m, _, message| method_unsubscribe(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "Dump",
            &[],
            &[("s", "output")],
            |m, _, message| method_dump(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DumpUnitsMatchingPatterns",
            &[("as", "patterns")],
            &[("s", "output")],
            |m, _, message| method_dump_units_matching_patterns(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DumpByFileDescriptor",
            &[],
            &[("h", "fd")],
            |m, _, message| method_dump_by_fd(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DumpUnitsMatchingPatternsByFileDescriptor",
            &[("as", "patterns")],
            &[("h", "fd")],
            |m, _, message| method_dump_units_matching_patterns_by_fd(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "CreateSnapshot",
            &[("s", "name"), ("b", "cleanup")],
            &[("o", "unit")],
            |m, _, message| method_refuse_snapshot(m, message),
            UNPRIVILEGED | HIDDEN,
        ),
        BusVtable::method(
            "RemoveSnapshot",
            &[("s", "name")],
            &[],
            |m, _, message| method_refuse_snapshot(m, message),
            UNPRIVILEGED | HIDDEN,
        ),
        BusVtable::method(
            "Reload",
            &[],
            &[],
            |m, _, message| method_reload(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "Reexecute",
            &[],
            &[],
            |m, _, message| method_reexecute(m, message),
            UNPRIVILEGED | NO_REPLY,
        ),
        BusVtable::method("Exit", &[], &[], |m, _, message| method_exit(m, message), 0),
        BusVtable::method(
            "Reboot",
            &[],
            &[],
            |m, _, message| method_reboot(m, message),
            CAPABILITY_SYS_BOOT,
        ),
        BusVtable::method(
            "SoftReboot",
            &[("s", "new_root")],
            &[],
            |m, _, message| method_soft_reboot(m, message),
            CAPABILITY_SYS_BOOT,
        ),
        BusVtable::method(
            "PowerOff",
            &[],
            &[],
            |m, _, message| method_poweroff(m, message),
            CAPABILITY_SYS_BOOT,
        ),
        BusVtable::method(
            "Halt",
            &[],
            &[],
            |m, _, message| method_halt(m, message),
            CAPABILITY_SYS_BOOT,
        ),
        BusVtable::method(
            "KExec",
            &[],
            &[],
            |m, _, message| method_kexec(m, message),
            CAPABILITY_SYS_BOOT,
        ),
        BusVtable::method(
            "SwitchRoot",
            &[("s", "new_root"), ("s", "init")],
            &[],
            |m, _, message| method_switch_root(m, message),
            CAPABILITY_SYS_BOOT,
        ),
        BusVtable::method(
            "SetEnvironment",
            &[("as", "assignments")],
            &[],
            |m, _, message| method_set_environment(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "UnsetEnvironment",
            &[("as", "names")],
            &[],
            |m, _, message| method_unset_environment(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "UnsetAndSetEnvironment",
            &[("as", "names"), ("as", "assignments")],
            &[],
            |m, _, message| method_unset_and_set_environment(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "EnqueueMarkedJobs",
            &[],
            &[("ao", "jobs")],
            |m, _, message| method_enqueue_marked_jobs(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListUnitFiles",
            &[],
            &[("a(ss)", "unit_files")],
            |m, _, message| method_list_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ListUnitFilesByPatterns",
            &[("as", "states"), ("as", "patterns")],
            &[("a(ss)", "unit_files")],
            |m, _, message| method_list_unit_files_by_patterns(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitFileState",
            &[("s", "file")],
            &[("s", "state")],
            |m, _, message| method_get_unit_file_state(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "EnableUnitFiles",
            &[("as", "files"), ("b", "runtime"), ("b", "force")],
            &[("b", "carries_install_info"), ("a(sss)", "changes")],
            |m, _, message| method_enable_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DisableUnitFiles",
            &[("as", "files"), ("b", "runtime")],
            &[("a(sss)", "changes")],
            |m, _, message| method_disable_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "EnableUnitFilesWithFlags",
            &[("as", "files"), ("t", "flags")],
            &[("b", "carries_install_info"), ("a(sss)", "changes")],
            |m, _, message| method_enable_unit_files_with_flags(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DisableUnitFilesWithFlags",
            &[("as", "files"), ("t", "flags")],
            &[("a(sss)", "changes")],
            |m, _, message| method_disable_unit_files_with_flags(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DisableUnitFilesWithFlagsAndInstallInfo",
            &[("as", "files"), ("t", "flags")],
            &[("b", "carries_install_info"), ("a(sss)", "changes")],
            |m, _, message| method_disable_unit_files_with_flags_and_install_info(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "ReenableUnitFiles",
            &[("as", "files"), ("b", "runtime"), ("b", "force")],
            &[("b", "carries_install_info"), ("a(sss)", "changes")],
            |m, _, message| method_reenable_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "LinkUnitFiles",
            &[("as", "files"), ("b", "runtime"), ("b", "force")],
            &[("a(sss)", "changes")],
            |m, _, message| method_link_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "PresetUnitFiles",
            &[("as", "files"), ("b", "runtime"), ("b", "force")],
            &[("b", "carries_install_info"), ("a(sss)", "changes")],
            |m, _, message| method_preset_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "PresetUnitFilesWithMode",
            &[
                ("as", "files"),
                ("s", "mode"),
                ("b", "runtime"),
                ("b", "force"),
            ],
            &[("b", "carries_install_info"), ("a(sss)", "changes")],
            |m, _, message| method_preset_unit_files_with_mode(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "MaskUnitFiles",
            &[("as", "files"), ("b", "runtime"), ("b", "force")],
            &[("a(sss)", "changes")],
            |m, _, message| method_mask_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "UnmaskUnitFiles",
            &[("as", "files"), ("b", "runtime")],
            &[("a(sss)", "changes")],
            |m, _, message| method_unmask_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "RevertUnitFiles",
            &[("as", "files")],
            &[("a(sss)", "changes")],
            |m, _, message| method_revert_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "SetDefaultTarget",
            &[("s", "name"), ("b", "force")],
            &[("a(sss)", "changes")],
            |m, _, message| method_set_default_target(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetDefaultTarget",
            &[],
            &[("s", "name")],
            |m, _, message| method_get_default_target(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "PresetAllUnitFiles",
            &[("s", "mode"), ("b", "runtime"), ("b", "force")],
            &[("a(sss)", "changes")],
            |m, _, message| method_preset_all_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "AddDependencyUnitFiles",
            &[
                ("as", "files"),
                ("s", "target"),
                ("s", "type"),
                ("b", "runtime"),
                ("b", "force"),
            ],
            &[("a(sss)", "changes")],
            |m, _, message| method_add_dependency_unit_files(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetUnitFileLinks",
            &[("s", "name"), ("b", "runtime")],
            &[("as", "links")],
            |m, _, message| method_get_unit_file_links(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "SetExitCode",
            &[("y", "number")],
            &[],
            |m, _, message| method_set_exit_code(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "LookupDynamicUserByName",
            &[("s", "name")],
            &[("u", "uid")],
            |m, _, message| method_lookup_dynamic_user_by_name(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "LookupDynamicUserByUID",
            &[("u", "uid")],
            &[("s", "name")],
            |m, _, message| method_lookup_dynamic_user_by_uid(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetDynamicUsers",
            &[],
            &[("a(us)", "users")],
            |m, _, message| method_get_dynamic_users(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "DumpUnitFileDescriptorStore",
            &[("s", "name")],
            &[("a(suuutuusu)", "entries")],
            |m, _, message| method_dump_unit_descriptor_store(m, message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "StartAuxiliaryScope",
            &[
                ("s", "name"),
                ("ah", "pidfds"),
                ("t", "flags"),
                ("a(sv)", "properties"),
            ],
            &[("o", "job")],
            |m, _, message| method_start_aux_scope(m, message),
            DEPRECATED | UNPRIVILEGED | HIDDEN,
        ),
        BusVtable::signal("UnitNew", &[("s", "id"), ("o", "unit")], 0),
        BusVtable::signal("UnitRemoved", &[("s", "id"), ("o", "unit")], 0),
        BusVtable::signal("JobNew", &[("u", "id"), ("o", "job"), ("s", "unit")], 0),
        BusVtable::signal(
            "JobRemoved",
            &[("u", "id"), ("o", "job"), ("s", "unit"), ("s", "result")],
            0,
        ),
        BusVtable::signal(
            "StartupFinished",
            &[
                ("t", "firmware"),
                ("t", "loader"),
                ("t", "kernel"),
                ("t", "initrd"),
                ("t", "userspace"),
                ("t", "total"),
            ],
            0,
        ),
        BusVtable::signal("UnitFilesChanged", &[], 0),
        BusVtable::signal("Reloading", &[("b", "active")], 0),
    ],
);

/// The interface every service has, with setters of our own: what is set here has to survive a reload,
/// and can be undone with an empty string.
pub static BUS_MANAGER_LOG_CONTROL_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        writable_property!(
            "LogLevel",
            "s",
            |_m| log_level_to_string_alloc(),
            property_set_log_level,
            0
        ),
        writable_property!(
            "LogTarget",
            "s",
            |_m| log_get_target().as_str(),
            property_set_log_target,
            0
        ),
        manager_property!("SyslogIdentifier", "s", |_m| program_name(), 0),
    ],
);

// Signals

/// Sends a signal of the manager to everybody who is subscribed.
fn send_signal(
    m: &mut Manager,
    member: &str,
    append: impl Fn(&mut Message) -> sd_basic::Result,
) -> BusResult {
    bus_foreach_bus(m, None, &mut |_, bus| {
        let mut signal = bus.new_signal(
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            member,
        )?;
        append(&mut signal)?;
        bus.send(signal)?;
        Ok(())
    })
}

pub fn bus_manager_send_finished(
    m: &mut Manager,
    firmware_usec: Usec,
    loader_usec: Usec,
    kernel_usec: Usec,
    initrd_usec: Usec,
    userspace_usec: Usec,
    total_usec: Usec,
) {
    let times = (
        firmware_usec,
        loader_usec,
        kernel_usec,
        initrd_usec,
        userspace_usec,
        total_usec,
    );
    if let Err(e) = send_signal(m, "StartupFinished", |signal| signal.append_args(&times)) {
        log_debug!("Failed to send finished signal: {e}");
    }
}

pub fn bus_manager_send_reloading(m: &mut Manager, active: bool) {
    if let Err(e) = send_signal(m, "Reloading", |signal| signal.append(&active)) {
        log_debug!("Failed to send reloading signal: {e}");
    }
}

pub fn bus_manager_send_change_signal(m: &mut Manager) {
    let r = bus_foreach_bus(m, None, &mut |m, bus| {
        let objects = m.bus.objects.clone();
        objects.emit_properties_changed(
            m,
            bus,
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            None,
        )
    });
    if let Err(e) = r {
        log_debug!("Failed to send manager change signal: {e}");
    }
}
