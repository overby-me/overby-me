//! `src/core/manager-serialize.c`: the state of the manager across a reload.
//!
//! The format is upstream's, so that either implementation can be executed in
//! place of the other.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};

use indexmap::IndexMap;
use sd_basic::fd_util::{borrow_fd, fd_get_path};
use sd_basic::fdset::FdSet;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::{sd_id128_from_string, sd_id128_randomize};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{
    LOG_DEBUG, LogTarget, log_enabled, log_get_max_level, log_get_target, log_level_from_string,
};
use sd_basic::parse_util::{parse_boolean, safe_atou, safe_atou64};
use sd_basic::serialize::{
    deserialize_dual_timestamp, deserialize_environment, deserialize_fd, deserialize_fd_many,
    deserialize_ratelimit, deserialize_usec, open_serialization_fd, serialize_bool,
    serialize_dual_timestamp, serialize_fd, serialize_fd_many, serialize_item,
    serialize_item_format, serialize_ratelimit, serialize_strv, serialize_usec,
};
use sd_basic::string_util::strstrip;
use sd_basic::unit_def::UnitLoadState;
use sd_basic::unit_name::unit_name_to_type;
use sd_basic::user_util::parse_uid;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_notice, log_notice_errno,
    log_warning, log_warning_errno,
};

use crate::bpf::{RESTRICT_FSACCESS_LINK_NAMES, bpf_restrict_fsaccess_serialize};
use crate::dbus::{bus_fdset_add_all, bus_track_serialize};
use crate::dynamic_user::{dynamic_user_deserialize_one, dynamic_user_serialize};
use crate::execute::{exec_shared_runtime_deserialize_one, exec_shared_runtime_serialize};
use crate::job::{JobResult, JobType, job_finish_and_invalidate};
use crate::manager::{
    IdRef, Manager, ManagerObjective, ManagerTimestamp, WatchdogType, manager_load_unit,
    manager_override_log_level, manager_override_log_target, manager_override_show_status,
    manager_override_watchdog, manager_reloading_start, manager_reloading_stop,
};
use crate::show_status::show_status_from_string;
use crate::unit::{CollectMode, unit_free, unit_new_for_name, unit_type_vtable};
use crate::unit_serialize::{
    unit_deserialize_state, unit_deserialize_state_skip, unit_serialize_state,
};
use crate::varlink::{manager_varlink_deserialize_one, manager_varlink_serialize};

pub fn manager_open_serialization(_m: &Manager) -> Result<File> {
    open_serialization_fd("systemd-state").map(File::from)
}

/// The phases of the boot that a new instance runs through again after a
/// soft-reboot or after leaving the initrd.
fn is_early_boot_timestamp(t: ManagerTimestamp) -> bool {
    use ManagerTimestamp as T;

    matches!(
        t,
        T::Userspace
            | T::Finish
            | T::SecurityStart
            | T::SecurityFinish
            | T::GeneratorsStart
            | T::GeneratorsFinish
            | T::UnitsLoadStart
            | T::UnitsLoadFinish
    )
}

/// The field for the timestamp `t` of the previous instance, `None` to drop it.
fn map_timestamp_serialization(
    previous_objective: Option<ManagerObjective>,
    t: ManagerTimestamp,
) -> Option<ManagerTimestamp> {
    use ManagerObjective as O;

    if matches!(previous_objective, Some(O::SoftReboot | O::SwitchRoot))
        && is_early_boot_timestamp(t)
    {
        return None;
    }
    // That was the shutdown of the boot before the present one.
    if previous_objective == Some(O::SoftReboot) {
        match t {
            ManagerTimestamp::ShutdownStart => {
                return Some(ManagerTimestamp::PreviousShutdownStart);
            }
            ManagerTimestamp::ShutdownFinish => {
                return Some(ManagerTimestamp::PreviousShutdownFinish);
            }
            _ => {}
        }
    }
    Some(t)
}

/// Only whether to destroy IPC objects. The units count the references anew.
fn serialize_uid_refs(f: &mut String, refs: &IndexMap<u32, IdRef>, field_name: &str) {
    for id in refs.iter().filter(|(_, r)| r.destroy_ipc).map(|(id, _)| id) {
        let _ = serialize_item_format(f, field_name, id);
    }
}

fn serialize_socket_pair(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    pair: &Option<[OwnedFd; 2]>,
) -> Result {
    if let Some([a, b]) = pair {
        serialize_fd_many(f, fds, key, &[a.as_fd(), b.as_fd()])?;
    }
    Ok(())
}

fn manager_serialize_fields(
    m: &mut Manager,
    f: &mut String,
    fds: &mut FdSet,
    switching_root: bool,
) -> Result {
    // Failing to write one of the simple fields, for being too long, is logged
    // and does not matter to the others.
    let _ = serialize_item_format(f, "last-transaction-id", m.last_transaction_id);
    let _ = serialize_item_format(f, "current-job-id", m.current_job_id);
    let _ = serialize_item_format(f, "n-installed-jobs", m.n_installed_jobs);
    let _ = serialize_item_format(f, "n-failed-jobs", m.n_failed_jobs);
    let _ = serialize_bool(f, "taint-logged", m.taint_logged);
    let _ = serialize_bool(f, "service-watchdogs", m.service_watchdogs);

    let _ = serialize_item(
        f,
        "show-status-overridden",
        m.show_status_overridden.map(|s| s.as_str()),
    );
    if m.log_level_overridden {
        let _ = serialize_item_format(f, "log-level-override", log_get_max_level());
    }
    if m.log_target_overridden {
        let _ = serialize_item(f, "log-target-override", log_get_target().as_str());
    }

    let watchdog = |t: WatchdogType| m.watchdog_overridden[t as usize];
    let _ = serialize_usec(
        f,
        "runtime-watchdog-overridden",
        watchdog(WatchdogType::Runtime),
    );
    let _ = serialize_usec(
        f,
        "reboot-watchdog-overridden",
        watchdog(WatchdogType::Reboot),
    );
    let _ = serialize_usec(
        f,
        "kexec-watchdog-overridden",
        watchdog(WatchdogType::Kexec),
    );
    let _ = serialize_usec(
        f,
        "pretimeout-watchdog-overridden",
        watchdog(WatchdogType::Pretimeout),
    );
    let governor = m.watchdog_pretimeout_governor_overridden.as_deref();
    let _ = serialize_item(f, "pretimeout-watchdog-governor-overridden", governor);

    let _ = serialize_item(f, "previous-objective", m.objective.as_str());
    let _ = serialize_item_format(f, "soft-reboots-count", m.soft_reboots_count);
    let _ = serialize_item_format(f, "kexec-count", m.kexec_count);
    let _ = serialize_item_format(
        f,
        "fd-store-upstream-next-index",
        m.fd_store_upstream_next_index,
    );

    // The host takes the timestamps of its early boot itself.
    for q in ManagerTimestamp::ALL
        .iter()
        .filter(|q| !in_initrd() || !is_early_boot_timestamp(**q))
    {
        let _ = serialize_dual_timestamp(f, &format!("{q}-timestamp"), &m.timestamps[*q as usize]);
    }

    if !switching_root {
        let _ = serialize_strv(f, "env", &m.client_environment);
    }

    if let Some(fd) = &m.notify_fd {
        serialize_fd(f, fds, "notify-fd", fd.as_fd())?;
        let _ = serialize_item(f, "notify-socket", m.notify_socket.as_deref());
    }
    serialize_socket_pair(f, fds, "user-lookup", &m.user_lookup_fds)?;
    serialize_socket_pair(f, fds, "handoff-timestamp-fds", &m.handoff_timestamp_fds)?;

    let _ = serialize_ratelimit(f, "dump-ratelimit", &m.dump_ratelimit);
    let _ = serialize_ratelimit(f, "reload-reexec-ratelimit", &m.reload_reexec_ratelimit);
    let _ = serialize_ratelimit(f, "event-loop-ratelimit", &m.event_loop_ratelimit);

    let bus_id = if m.bus.bus_id.is_null() {
        m.bus.deserialized_bus_id
    } else {
        m.bus.bus_id
    };
    if !bus_id.is_null() {
        let _ = serialize_item_format(f, "bus-id", bus_id);
    }
    bus_track_serialize(m.bus.subscribed.as_ref(), f, "subscribed");
    let _ = serialize_strv(f, "subscribed", &m.bus.subscribed_as_strv);

    dynamic_user_serialize(m, f, fds)?;
    serialize_uid_refs(f, &m.uid_refs, "destroy-ipc-uid");
    serialize_uid_refs(f, &m.gid_refs, "destroy-ipc-gid");
    exec_shared_runtime_serialize(m, f, fds)?;
    manager_varlink_serialize(m, f, fds)?;
    bpf_restrict_fsaccess_serialize(m, f, fds)?;
    f.push('\n');
    Ok(())
}

fn manager_serialize_to_string(
    m: &mut Manager,
    fds: &mut FdSet,
    switching_root: bool,
) -> Result<String> {
    let mut f = String::new();
    manager_serialize_fields(m, &mut f, fds, switching_root)?;
    for u in m.all_units() {
        unit_serialize_state(m, u, &mut f, fds, switching_root)?;
    }
    bus_fdset_add_all(m, fds)
        .map_err(|e| log_error_errno!(e, "Failed to add bus sockets to serialization"))?;
    Ok(f)
}

/// The caller rewinds the file, or seals it.
pub fn manager_serialize(
    m: &mut Manager,
    f: &mut File,
    fds: &mut FdSet,
    switching_root: bool,
) -> Result {
    manager_reloading_start(m);
    let r = manager_serialize_to_string(m, fds, switching_root);
    manager_reloading_stop(m);
    f.write_all(r?.as_bytes()).map_err(|e| {
        log_error_errno!(
            sd_basic::errno::errno_of(&e),
            "Failed to write serialization"
        )
    })
}

/// The lines of a serialization, without surrounding whitespace.
type Lines<'a> = std::iter::Map<std::str::Lines<'a>, fn(&'a str) -> &'a str>;

fn serialization_lines(text: &str) -> Lines<'_> {
    text.lines().map(strstrip as fn(&str) -> &str)
}

fn manager_collect_serialized_unit_names(mut lines: Lines<'_>) -> HashSet<String> {
    let mut names = HashSet::new();
    while let Some(name) = lines.next() {
        names.insert(name.to_owned());
        unit_deserialize_state_skip(&mut lines);
    }
    names
}

/// Gives the processes of a unit that has become an alias of another one a
/// unit of their own, which goes away together with them.
///
/// The messages here are looked for by TEST-07-PID1.alias-corruption.sh.
fn manager_synthesize_orphaned_unit(
    m: &mut Manager,
    original_name: &str,
    canonical_name: &str,
    lines: &mut Lines<'_>,
    fds: &mut FdSet,
) -> Result {
    let refuse = |why: &str| {
        log_warning!(
            "Cannot synthesize unit for '{original_name}' (overridden by alias to '{canonical_name}'): {why}. \
             Skipping stale state."
        );
    };
    let Some(t) = unit_name_to_type(original_name) else {
        refuse("invalid unit type");
        return Err(Errno::EINVAL);
    };
    // Others, such as timers, have nothing outside of us to keep track of.
    if !unit_type_vtable(t).track_orphaned {
        refuse("unsupported unit type");
        return Err(Errno::EOPNOTSUPP);
    }

    let orphaned_name = format!("orphaned-r{}.{t}", sd_id128_randomize());
    let u = unit_new_for_name(m, &orphaned_name)
        .map_err(|e| log_warning_errno!(e, "Failed to allocate orphan unit '{orphaned_name}'"))?;
    // There is no unit file, so it is collected as soon as nothing runs, also
    // if it fails.
    m[u].load_state = UnitLoadState::NotFound;
    m[u].collect_mode = CollectMode::InactiveOrFailed;

    if let Err(e) = unit_deserialize_state(m, u, lines, fds) {
        unit_free(m, u);
        return Err(log_notice_errno!(
            e,
            "Failed to deserialize state into orphan unit '{orphaned_name}'"
        ));
    }
    log_warning!(
        "Unit file for '{original_name}' was overridden by a symlink to '{canonical_name}'. Synthesized orphan unit \
         '{orphaned_name}' to retain tracking of the previous unit's processes."
    );
    m[u].description = Some(format!(
        "Orphaned resources adopted from aliased unit {original_name}"
    ));

    // The jobs were about the original unit. Stopping is still wanted here.
    if let Some(j) = m[u].job.filter(|j| m[*j].job_type() != JobType::Stop) {
        job_finish_and_invalidate(m, j, JobResult::Canceled, false, false);
    }
    if let Some(j) = m[u].nop_job {
        job_finish_and_invalidate(m, j, JobResult::Canceled, false, false);
    }
    Ok(())
}

/// On an error the state is still to be skipped.
fn manager_deserialize_one_unit(
    m: &mut Manager,
    name: &str,
    lines: &mut Lines<'_>,
    fds: &mut FdSet,
    serialized_units: &mut HashSet<String>,
) -> Result {
    let u = manager_load_unit(m, Some(name), None).map_err(|e| {
        log_notice_errno!(
            e.errno(),
            "Failed to load unit \"{name}\", skipping deserialization"
        )
    })?;

    if m[u].id != name && serialized_units.contains(&m[u].id) {
        // This was a unit of its own when the state was written, but is an alias
        // now of one that has a state itself, and which must not be overwritten.
        //
        // Without a state of the other unit it was merely renamed, and this is
        // the only state there is.
        let canonical_name = m[u].id.clone();
        if manager_synthesize_orphaned_unit(m, name, &canonical_name, lines, fds).is_err() {
            unit_deserialize_state_skip(lines);
        }
        return Ok(());
    }

    unit_deserialize_state(m, u, lines, fds)
        .map_err(|e| log_notice_errno!(e, "Failed to deserialize unit \"{name}\", skipping"))?;

    // Any further alias of the renamed unit is one too many.
    if m[u].id != name {
        serialized_units.insert(m[u].id.clone());
    }
    Ok(())
}

fn manager_deserialize_units(m: &mut Manager, mut lines: Lines<'_>, fds: &mut FdSet) {
    let mut serialized_units = manager_collect_serialized_unit_names(lines.clone());
    while let Some(name) = lines.next() {
        if manager_deserialize_one_unit(m, name, &mut lines, fds, &mut serialized_units).is_err() {
            unit_deserialize_state_skip(&mut lines);
        }
    }
}

fn deserialize_uid_refs_one(refs: &mut IndexMap<u32, IdRef>, value: &str) {
    match parse_uid(value) {
        Ok(id) if id != 0 => refs.entry(id).or_default().destroy_ipc = true,
        _ => log_debug!("Unable to parse UID/GID reference serialization: {value}"),
    }
}

fn deserialize_restrict_fsaccess(m: &mut Manager, key: &str, value: &str, fds: &mut FdSet) {
    let mut take_fd = |what: &str| {
        deserialize_fd(fds, value)
            .inspect_err(|e| {
                log_warning_errno!(
                    *e,
                    "bpf-restrict-fsaccess: Failed to deserialize FD for {what}"
                );
            })
            .ok()
    };
    if RESTRICT_FSACCESS_LINK_NAMES.contains(&key) {
        if let Some(fd) = take_fd(key) {
            m.bpf
                .restrict_fsaccess_link_fds
                .retain(|(name, _)| name != key);
            m.bpf.restrict_fsaccess_link_fds.push((key.to_owned(), fd));
        }
    } else if key == "restrict-fsaccess-ptrace-filter" {
        match parse_boolean(value) {
            Ok(b) => m.bpf.restrict_fsaccess_ptrace_filter = b,
            Err(e) => drop(log_warning_errno!(
                e,
                "bpf-restrict-fsaccess: Failed to parse ptrace filter state '{value}', ignoring"
            )),
        }
    } else if key == "restrict-fsaccess-bss-map"
        && let Some(fd) = take_fd(".bss map")
    {
        m.bpf.restrict_fsaccess_bss_map_fd = Some(fd);
    }
}

/// Logs that the value is ignored if it could not be parsed.
fn parsed<T, E>(r: std::result::Result<T, E>, what: &str, value: &str) -> Option<T> {
    if r.is_err() {
        log_notice!("Failed to parse {what} '{value}', ignoring.");
    }
    r.ok()
}

fn deserialize_socket_pair(value: &str, fds: &mut FdSet, what: &str) -> Option<[OwnedFd; 2]> {
    deserialize_fd_many(fds, value, 2)
        .inspect_err(|e| {
            log_warning_errno!(*e, "Failed to parse {what} fds: \"{value}\", ignoring");
        })
        .ok()
        .and_then(|pair| pair.try_into().ok())
}

fn deserialize_watchdog(m: &mut Manager, t: WatchdogType, key: &str, value: &str) {
    if let Some(usec) = parsed(deserialize_usec(value), &format!("{key} value"), value) {
        manager_override_watchdog(m, t, usec);
    }
}

fn manager_deserialize_varlink(m: &mut Manager, metrics: bool, value: &str, fds: &mut FdSet) {
    // The servers survive a reload, unlike a reexecution.
    if m.objective == ManagerObjective::Reload {
        return;
    }
    if let Err(e) = manager_varlink_deserialize_one(m, metrics, value, fds) {
        let which = if metrics {
            "metrics varlink"
        } else {
            "varlink"
        };
        log_warning_errno!(e, "Failed to setup {which} server, ignoring");
    }
}

/// The part of a line behind `NAME-timestamp=`, if it is one of those.
fn split_timestamp(l: &str) -> Option<(ManagerTimestamp, &str)> {
    ManagerTimestamp::ALL.iter().find_map(|q| {
        let value = l.strip_prefix(q.as_str())?.strip_prefix("-timestamp=")?;
        Some((*q, value))
    })
}

fn log_unknown_item(l: &str) {
    log_notice!("Unknown serialization item '{l}', ignoring.");
}

/// One line of the manager's own state.
fn manager_deserialize_line(m: &mut Manager, l: &str, fds: &mut FdSet) -> Result {
    if let Some(value) = l.strip_prefix("varlink-server-metrics-") {
        manager_deserialize_varlink(m, true, value, fds);
        return Ok(());
    }
    if let Some(value) = l.strip_prefix("varlink-server-") {
        manager_deserialize_varlink(m, false, value, fds);
        return Ok(());
    }
    if let Some((q, value)) = split_timestamp(l) {
        if let Some(target) = map_timestamp_serialization(m.previous_objective, q)
            && let Ok(t) = deserialize_dual_timestamp(value)
        {
            m.timestamps[target as usize] = t;
        }
        return Ok(());
    }

    let Some((key, val)) = l.split_once('=') else {
        log_unknown_item(l);
        return Ok(());
    };
    match key {
        "last-transaction-id" => {
            if let Some(id) = parsed(safe_atou64(val), "last transaction id value", val) {
                m.last_transaction_id = m.last_transaction_id.max(id);
            }
        }
        "current-job-id" => {
            if let Some(id) = parsed(safe_atou(val), "current job id value", val) {
                m.current_job_id = m.current_job_id.max(id);
            }
        }
        "n-installed-jobs" => {
            if let Some(n) = parsed(safe_atou(val), "installed jobs counter", val) {
                m.n_installed_jobs = m.n_installed_jobs.wrapping_add(n);
            }
        }
        "n-failed-jobs" => {
            if let Some(n) = parsed(safe_atou(val), "failed jobs counter", val) {
                m.n_failed_jobs = m.n_failed_jobs.wrapping_add(n);
            }
        }
        "taint-logged" => {
            m.taint_logged |= parsed(parse_boolean(val), "taint-logged flag", val).unwrap_or(false);
        }
        "service-watchdogs" => {
            if let Some(b) = parsed(parse_boolean(val), "service-watchdogs flag", val) {
                m.service_watchdogs = b;
            }
        }
        "show-status-overridden" => {
            let s = show_status_from_string(val).ok_or(());
            if let Some(s) = parsed(s, "show-status-overridden flag", val) {
                manager_override_show_status(m, Some(s), "deserialize");
            }
        }
        "log-level-override" => {
            let level = log_level_from_string(val).ok_or(());
            if let Some(level) = parsed(level, "log-level-override value", val) {
                manager_override_log_level(m, level);
            }
        }
        "log-target-override" => {
            let target = LogTarget::from_string(val).ok_or(());
            if let Some(target) = parsed(target, "log-target-override value", val) {
                manager_override_log_target(m, target);
            }
        }
        "runtime-watchdog-overridden" => deserialize_watchdog(m, WatchdogType::Runtime, key, val),
        "reboot-watchdog-overridden" => deserialize_watchdog(m, WatchdogType::Reboot, key, val),
        "kexec-watchdog-overridden" => deserialize_watchdog(m, WatchdogType::Kexec, key, val),
        "pretimeout-watchdog-overridden" => {
            deserialize_watchdog(m, WatchdogType::Pretimeout, key, val)
        }
        "pretimeout-watchdog-governor-overridden" => {
            m.watchdog_pretimeout_governor_overridden = Some(val.to_owned());
        }
        "env" => {
            if let Err(e) = deserialize_environment(val, &mut m.client_environment) {
                log_notice_errno!(e, "Failed to parse environment entry: \"{val}\", ignoring");
            }
        }
        "notify-fd" => {
            if let Ok(fd) = deserialize_fd(fds, val) {
                m.event.drop_source(&mut m.notify_event_source);
                m.notify_fd = Some(fd);
            }
        }
        "notify-socket" => m.notify_socket = Some(val.to_owned()),
        "user-lookup" => {
            m.event.drop_source(&mut m.user_lookup_event_source);
            m.user_lookup_fds = None;
            m.user_lookup_fds = deserialize_socket_pair(val, fds, "user-lookup");
        }
        "handoff-timestamp-fds" => {
            m.event.drop_source(&mut m.handoff_timestamp_event_source);
            m.handoff_timestamp_fds = None;
            m.handoff_timestamp_fds = deserialize_socket_pair(val, fds, "handoff-timestamp");
        }
        "dynamic-user" => dynamic_user_deserialize_one(m, val, fds),
        "destroy-ipc-uid" => deserialize_uid_refs_one(&mut m.uid_refs, val),
        "destroy-ipc-gid" => deserialize_uid_refs_one(&mut m.gid_refs, val),
        "exec-runtime" => {
            let _ = exec_shared_runtime_deserialize_one(m, val, fds);
        }
        "bus-id" => m.bus.deserialized_bus_id = sd_id128_from_string(val)?,
        "subscribed" => m.bus.subscribed_as_strv.push(val.to_owned()),
        "dump-ratelimit" => deserialize_ratelimit(&mut m.dump_ratelimit, key, val),
        "reload-reexec-ratelimit" => {
            deserialize_ratelimit(&mut m.reload_reexec_ratelimit, key, val)
        }
        "event-loop-ratelimit" => deserialize_ratelimit(&mut m.event_loop_ratelimit, key, val),
        "soft-reboots-count" => {
            if let Some(n) = parsed(safe_atou(val), "soft reboots counter", val) {
                m.soft_reboots_count = n;
            }
        }
        // The latter was written by some version.
        "kexec-count" | "kexecs-count" => {
            if let Some(n) = parsed(safe_atou(val), "kexec counter", val) {
                m.kexec_count = n;
            }
        }
        "fd-store-upstream-next-index" => {
            if let Some(n) = parsed(safe_atou64(val), "fd-store-upstream-next-index", val) {
                m.fd_store_upstream_next_index = n;
            }
        }
        "previous-objective" => {
            let objective = ManagerObjective::from_string(val).ok_or(());
            if let Some(objective) = parsed(objective, "previous objective", val) {
                m.previous_objective = Some(objective);
            }
        }
        _ if key.starts_with("restrict-fsaccess-") => {
            deserialize_restrict_fsaccess(m, key, val, fds)
        }
        // From old versions.
        "kdbus-fd" | "honor-device-enumeration" | "ready-sent" | "cgroups-agent-fd" => {}
        _ => log_unknown_item(l),
    }
    Ok(())
}

fn log_received_fds(fds: &FdSet) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    if fds.is_empty() {
        log_debug!("No file descriptors passed");
    }
    let arrow = glyph(Glyph::ArrowRight);
    for fd in fds.iter() {
        // SAFETY: the set owns the descriptor.
        match fd_get_path(unsafe { borrow_fd(fd) }) {
            Ok(path) => log_debug!("Received serialized fd {fd} {arrow} {path}"),
            Err(e) => drop(log_debug_errno!(
                e,
                "Received serialized fd {fd} {arrow} unknown"
            )),
        }
    }
}

fn manager_deserialize_text(m: &mut Manager, text: &str, fds: &mut FdSet) -> Result {
    let mut lines = serialization_lines(text);
    // The state of the manager ends with an empty line.
    for l in lines.by_ref().take_while(|l| !l.is_empty()) {
        manager_deserialize_line(m, l, fds)?;
    }
    manager_deserialize_units(m, lines, fds);
    Ok(())
}

#[expect(
    clippy::verbose_file_reads,
    reason = "a memory file that the previous instance left open, there is no path to read"
)]
pub fn manager_deserialize(m: &mut Manager, f: &mut File, fds: &mut FdSet) -> Result {
    log_received_fds(fds);
    log_debug!("Deserializing state...");

    let mut text = Vec::new();
    f.read_to_end(&mut text).map_err(|e| {
        log_error_errno!(
            sd_basic::errno::errno_of(&e),
            "Failed to read serialization"
        )
    })?;
    let text = String::from_utf8_lossy(&text);

    // The caller may have entered this state already.
    manager_reloading_start(m);
    let r = manager_deserialize_text(m, &text, fds);
    manager_reloading_stop(m);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_told_apart_by_the_whole_name() {
        // "units-load" is a prefix of two others.
        assert_eq!(
            split_timestamp("units-load-timestamp=1 2"),
            Some((ManagerTimestamp::UnitsLoad, "1 2"))
        );
        assert_eq!(
            split_timestamp("units-load-start-timestamp=1 2"),
            Some((ManagerTimestamp::UnitsLoadStart, "1 2"))
        );
        assert_eq!(split_timestamp("units-load=1 2"), None);
    }

    /// Put together by hand after upstream's manager_serialize(), not recorded from a real one.
    const UPSTREAM: &str = "last-transaction-id=42\n\
        current-job-id=1234\n\
        n-installed-jobs=7\n\
        n-failed-jobs=1\n\
        taint-logged=yes\n\
        service-watchdogs=yes\n\
        previous-objective=reexecute\n\
        soft-reboots-count=2\n\
        kexec-count=3\n\
        fd-store-upstream-next-index=9\n\
        kernel-timestamp=1700000000000000 0\n\
        finish-timestamp=1700000005000000 5000000\n\
        env=FOO=a\\x20b\n\
        notify-socket=/run/systemd/notify\n\
        dump-ratelimit=1 600000000 3 10\n\
        bus-id=0123456789abcdef0123456789abcdef\n\
        subscribed=:1.5\n\
        subscribed=:1.7\n\
        destroy-ipc-uid=1000\n\
        cgroups-agent-fd=12\n\
        \n";

    #[test]
    fn upstream_format_is_understood() {
        let mut m = crate::manager::test_manager();
        let m = &mut *m;
        manager_deserialize_text(m, UPSTREAM, &mut FdSet::new()).unwrap();

        assert_eq!((m.last_transaction_id, m.current_job_id), (42, 1234));
        assert_eq!((m.n_installed_jobs, m.n_failed_jobs), (7, 1));
        assert!(m.taint_logged && m.service_watchdogs);
        assert_eq!(m.previous_objective, Some(ManagerObjective::Reexecute));
        assert_eq!(
            (
                m.soft_reboots_count,
                m.kexec_count,
                m.fd_store_upstream_next_index
            ),
            (2, 3, 9)
        );
        assert_eq!(
            m.timestamps[ManagerTimestamp::Finish as usize].monotonic,
            5_000_000
        );
        assert_eq!(m.client_environment, ["FOO=a b"]);
        assert_eq!(m.notify_socket.as_deref(), Some("/run/systemd/notify"));
        assert_eq!((m.dump_ratelimit.begin, m.dump_ratelimit.num), (1, 3));
        assert_eq!(
            m.bus.deserialized_bus_id.to_string(),
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(m.bus.subscribed_as_strv, [":1.5", ":1.7"]);
        assert_eq!(
            m.uid_refs[&1000],
            IdRef {
                n_ref: 0,
                destroy_ipc: true
            }
        );
        assert!(!m.is_reloading());
    }

    #[test]
    fn soft_reboot_turns_the_shutdown_into_the_previous_one() {
        let map = |o, t| map_timestamp_serialization(Some(o), t);
        use {ManagerObjective as O, ManagerTimestamp as T};

        assert_eq!(
            map(O::SoftReboot, T::ShutdownStart),
            Some(T::PreviousShutdownStart)
        );
        assert_eq!(map(O::SoftReboot, T::Userspace), None);
        assert_eq!(map(O::SoftReboot, T::Kernel), Some(T::Kernel));
        assert_eq!(map(O::SwitchRoot, T::Finish), None);
        assert_eq!(map(O::SwitchRoot, T::ShutdownStart), Some(T::ShutdownStart));
        assert_eq!(map(O::Reexecute, T::Finish), Some(T::Finish));
    }
}
