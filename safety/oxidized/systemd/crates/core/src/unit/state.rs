//! Questions about the state of a unit.

use std::cmp::Ordering;

use sd_basic::condition::ConditionResult;
use sd_basic::env_util::getenv_bool;
use sd_basic::exit_status::EXIT_EXCEPTION;
use sd_basic::log_debug_errno;
use sd_basic::special::{SPECIAL_DBUS_SERVICE, SPECIAL_DBUS_SOCKET};
use sd_basic::strv::strv_fnmatch_or_empty;
use sd_basic::unit_def::{ExecDirectoryType, UnitMarker};
use sd_bus::Error as BusError;
use sd_bus::names::{
    BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_ONLY_BY_DEPENDENCY, BUS_ERROR_SHUTTING_DOWN,
};

use super::*;
use crate::cgroup::{CGROUP_WEIGHT_DEFAULT, cgroup_context_cpu_weight, unit_cgroup_is_empty};
use crate::execute::{
    ExecPreserveMode, exec_context_destroy_runtime_directory, exec_context_may_touch_console,
};
use crate::job::job_type_collapse;
use crate::manager::manager_state;
use crate::service::ServiceType;

pub fn unit_active_state(m: &Manager, u: UnitIdx) -> UnitActiveState {
    let u = unit_follow_merge(m, u);
    // Regardless of the load state: after a reload there can be processes of
    // a unit whose file is gone.
    (unit_vtable(m, u).active_state)(m, u)
}

pub fn unit_sub_state_to_string(m: &Manager, u: UnitIdx) -> &'static str {
    (unit_vtable(m, u).sub_state_to_string)(m, u)
}

/// Whether the manager does not control the unit, but only follows it.
pub fn unit_is_extrinsic(m: &Manager, u: UnitIdx) -> bool {
    m[u].perpetual || unit_vtable(m, u).is_extrinsic.is_some_and(|f| f(m, u))
}

pub fn unit_status_text(m: &Manager, u: UnitIdx) -> Option<&str> {
    unit_vtable(m, u).status_text.and_then(|f| f(m, u))
}

fn unit_success_failure_handler_has_jobs(m: &Manager, u: UnitIdx) -> bool {
    m.unit_dependencies(
        u,
        UnitDependencyAtom::ON_SUCCESS | UnitDependencyAtom::ON_FAILURE,
    )
    .into_iter()
    .any(|other| m[other].job.is_some() || m[other].nop_job.is_some())
}

/// Whether nothing but references from other units keeps the unit loaded.
/// Those are looked at by unit_gc_sweep(), with markers because of loops.
pub fn unit_may_gc(m: &mut Manager, u: UnitIdx) -> bool {
    if m[u].job.is_some() || m[u].nop_job.is_some() || m[u].perpetual {
        return false;
    }
    // Pending events are processed first, or the cgroup would never be
    // removed, and clients would not hear of the last changes.
    if m.cgroup_empty_queue.contains(u)
        || m.cgroup_oom_queue.contains(u)
        || m.dbus_unit_queue.contains(u)
    {
        return false;
    }
    if m[u].bus_track.as_ref().is_some_and(|t| t.count() > 0) {
        return false;
    }

    let state = unit_active_state(m, u);
    let is_done = match m[u].collect_mode {
        CollectMode::Inactive => state == UnitActiveState::Inactive,
        CollectMode::InactiveOrFailed => state.is_inactive_or_failed(),
    };
    if !is_done || unit_success_failure_handler_has_jobs(m, u) {
        return false;
    }

    // Never drop a unit that still has processes. These errors say that there
    // is no cgroup.
    if !matches!(
        unit_cgroup_is_empty(m, u),
        Ok(true) | Err(Errno::ENXIO | Errno::EOWNERDEAD)
    ) {
        return false;
    }

    if unit_can_start(m, u) && m[u].markers & marker_bit(UnitMarker::NeedsStart) != 0 {
        return false;
    }

    unit_vtable(m, u).may_gc.is_none_or(|f| f(m, u))
}

pub fn unit_release_resources(m: &mut Manager, u: UnitIdx) {
    if m[u].job.is_some()
        || m[u].nop_job.is_some()
        || m[u].perpetual
        || !unit_active_state(m, u).is_inactive_or_failed()
        || unit_will_restart(m, u)
    {
        return;
    }
    if let Some(ec) = &m[u].exec_context
        && ec.runtime_directory_preserve_mode == ExecPreserveMode::Restart
    {
        let _ = exec_context_destroy_runtime_directory(
            ec,
            m.prefix[ExecDirectoryType::Runtime as usize].as_deref(),
        );
    }
    if let Some(release_resources) = unit_vtable(m, u).release_resources {
        release_resources(m, u);
    }
}

pub fn unit_can_reload(m: &mut Manager, u: UnitIdx) -> bool {
    let vtable = unit_vtable(m, u);
    match vtable.can_reload {
        Some(can_reload) => can_reload(m, u),
        None => {
            m[u].first_dependency(UnitDependencyAtom::PROPAGATES_RELOAD_TO)
                .is_some()
                || vtable.reload.is_some()
        }
    }
}

pub fn unit_can_start(m: &Manager, u: UnitIdx) -> bool {
    let vtable = unit_vtable(m, u);
    m[u].load_state == UnitLoadState::Loaded
        && unit_type_supported(m[u].unit_type())
        && !(vtable.once_only && m[u].inactive_exit_timestamp.is_set())
        && vtable.start.is_some()
}

/// Extrinsic units cannot be stopped by us, but they can stop.
pub fn unit_can_stop(m: &Manager, u: UnitIdx) -> bool {
    unit_type_supported(m[u].unit_type()) && !m[u].perpetual && unit_vtable(m, u).stop.is_some()
}

pub fn unit_can_isolate(m: &Manager, u: UnitIdx) -> bool {
    unit_can_start(m, u) && m[u].allow_isolate
}

pub fn unit_can_start_refuse_manual(m: &Manager, u: UnitIdx) -> bool {
    unit_can_start(m, u) && !m[u].refuse_manual_start
}

pub fn unit_can_stop_refuse_manual(m: &Manager, u: UnitIdx) -> bool {
    unit_can_stop(m, u) && !m[u].refuse_manual_stop
}

pub fn unit_can_isolate_refuse_manual(m: &Manager, u: UnitIdx) -> bool {
    unit_can_isolate(m, u) && !m[u].refuse_manual_start
}

pub fn unit_job_is_applicable(m: &mut Manager, u: UnitIdx, t: JobType) -> bool {
    match t {
        // Regardless of unit_can_start(): a device can appear, and that is
        // what a job for it waits for.
        JobType::VerifyActive | JobType::Start | JobType::Nop => true,
        JobType::Stop => !m[u].perpetual,
        JobType::Restart | JobType::TryRestart => unit_can_stop(m, u) && unit_can_start(m, u),
        JobType::Reload | JobType::TryReload => unit_can_reload(m, u),
        JobType::ReloadOrStart => unit_can_reload(m, u) && unit_can_start(m, u),
    }
}

fn unit_has_job_type(m: &Manager, u: UnitIdx, t: JobType) -> bool {
    m[u].job.is_some_and(|j| m[j].job_type() == t)
}

/// Goes by the job only, so it can be used while the state changes.
pub fn unit_stop_pending(m: &Manager, u: UnitIdx) -> bool {
    unit_has_job_type(m, u, JobType::Stop)
}

pub fn unit_inactive_or_pending(m: &Manager, u: UnitIdx) -> bool {
    unit_active_state(m, u).is_inactive_or_deactivating() || unit_stop_pending(m, u)
}

pub fn unit_active_or_pending(m: &Manager, u: UnitIdx) -> bool {
    unit_active_state(m, u).is_active_or_activating()
        || unit_has_job_type(m, u, JobType::Start)
        || unit_has_job_type(m, u, JobType::Restart)
}

pub fn unit_will_restart_default(m: &Manager, u: UnitIdx) -> bool {
    unit_has_job_type(m, u, JobType::Start)
}

pub fn unit_will_restart(m: &Manager, u: UnitIdx) -> bool {
    unit_vtable(m, u).will_restart.is_some_and(|f| f(m, u))
}

/// Whether StopWhenUnneeded= applies.
pub fn unit_is_unneeded(m: &Manager, u: UnitIdx) -> bool {
    if !m[u].stop_when_unneeded
        || unit_active_state(m, u) != UnitActiveState::Active
        || m[u].job.is_some()
    {
        return false;
    }
    m.unit_dependencies(u, UnitDependencyAtom::PINS_STOP_WHEN_UNNEEDED)
        .into_iter()
        .all(|other| {
            m[other].job.is_none()
                && unit_active_state(m, other).is_inactive_or_failed()
                && !unit_will_restart(m, other)
        })
}

/// Returns the unit whose Upholds= wants this one to be started.
pub fn unit_is_upheld_by_active(m: &Manager, u: UnitIdx) -> Option<UnitIdx> {
    if !unit_active_state(m, u).is_inactive_or_failed() || m[u].job.is_some() {
        return None;
    }
    m.unit_dependencies(u, UnitDependencyAtom::START_STEADILY)
        .into_iter()
        .find(|other| {
            m[*other].job.is_none() && unit_active_state(m, *other).is_active_or_reloading()
        })
}

/// Returns the unit whose absence wants this one, with BindsTo=, to be stopped.
pub fn unit_is_bound_by_inactive(m: &Manager, u: UnitIdx) -> Option<UnitIdx> {
    if unit_active_state(m, u) != UnitActiveState::Active || m[u].job.is_some() {
        return None;
    }
    m.unit_dependencies(u, UnitDependencyAtom::CANNOT_BE_ACTIVE_WITHOUT)
        .into_iter()
        .find(|other| {
            m[*other].job.is_none() && unit_active_state(m, *other).is_inactive_or_failed()
        })
}

pub fn unit_needs_console(m: &Manager, u: UnitIdx) -> bool {
    if unit_active_state(m, u).is_inactive_or_failed() {
        return false;
    }
    match unit_vtable(m, u).needs_console {
        Some(needs_console) => needs_console(m, u),
        None => m[u]
            .exec_context
            .as_deref()
            .is_some_and(exec_context_may_touch_console),
    }
}

/// `EOPNOTSUPP` if units of the type have none, `ENODATA` if it is not known
/// yet, `EBADE` if the main process did not exit by itself.
pub fn unit_exit_status(m: &Manager, u: UnitIdx) -> Result<u8> {
    unit_vtable(m, u).exit_status.ok_or(Errno::EOPNOTSUPP)?(m, u)
}

fn exit_status_to_propagate(m: &Manager, u: UnitIdx, setting: Option<u8>) -> Option<u8> {
    setting.or_else(|| match unit_exit_status(m, u) {
        Err(Errno::EBADE) => Some(EXIT_EXCEPTION as u8),
        r => r.ok(),
    })
}

pub fn unit_failure_action_exit_status(m: &Manager, u: UnitIdx) -> Option<u8> {
    exit_status_to_propagate(m, u, m[u].failure_action_exit_status)
}

pub fn unit_success_action_exit_status(m: &Manager, u: UnitIdx) -> Option<u8> {
    exit_status_to_propagate(m, u, m[u].success_action_exit_status)
}

/// By the priority in the run queue.
pub fn unit_compare_priority(m: &Manager, a: UnitIdx, b: UnitIdx) -> Ordering {
    let cpu_weight = |u: UnitIdx| {
        m[u].cgroup_context
            .as_deref()
            .map_or(CGROUP_WEIGHT_DEFAULT, |c| {
                cgroup_context_cpu_weight(c, manager_state(m))
            })
    };
    let nice = |u: UnitIdx| m[u].exec_context.as_ref().map_or(0, |c| c.nice);

    m[b].unit_type()
        .cmp(&m[a].unit_type())
        .then_with(|| cpu_weight(b).cmp(&cpu_weight(a)))
        .then_with(|| nice(a).cmp(&nice(b)))
        .then_with(|| m[a].id.cmp(&m[b].id))
}

/// Empty lists match everything.
pub fn unit_passes_filter(m: &Manager, u: UnitIdx, states: &[String], patterns: &[String]) -> bool {
    if !states.is_empty() {
        let unit_states = [
            m[u].load_state.as_str(),
            unit_active_state(m, u).as_str(),
            unit_sub_state_to_string(m, u),
        ];
        if !states.iter().any(|s| unit_states.contains(&s.as_str())) {
            return false;
        }
    }
    strv_fnmatch_or_empty(patterns, &m[u].id, libc::FNM_NOESCAPE)
}

/// The condition to blame if the unit was skipped. Of the triggering ones the
/// first one is, if none of them holds.
pub fn unit_find_failed_condition(u: &Unit) -> Option<&Condition> {
    if u.condition_result {
        return None;
    }
    let holds = |c: &&Condition| c.result == ConditionResult::Succeeded;
    u.conditions
        .iter()
        .find(|c| !c.trigger && !holds(c))
        .or_else(|| {
            let mut triggers = u.conditions.iter().filter(|c| c.trigger);
            if triggers.clone().any(|c| holds(&c)) {
                None
            } else {
                triggers.next()
            }
        })
}

/// Can be turned off with $SYSTEMD_SUPPORT_DEVICE=0 and the like.
pub fn unit_type_supported(t: UnitType) -> bool {
    static ENABLED: [std::sync::OnceLock<bool>; UnitType::COUNT] =
        [const { std::sync::OnceLock::new() }; UnitType::COUNT];
    let enabled = *ENABLED[t as usize].get_or_init(|| {
        let e = format!("SYSTEMD_SUPPORT_{}", t.as_str().to_ascii_uppercase());
        match getenv_bool(&e) {
            Ok(b) => b,
            Err(Errno::ENXIO) => true,
            Err(error) => {
                log_debug_errno!(error, "Failed to parse ${e}, ignoring");
                true
            }
        }
    });
    enabled
        && unit_type_vtable(t)
            .supported
            .is_none_or(|supported| supported())
}

pub fn unit_following(m: &Manager, u: UnitIdx) -> Option<UnitIdx> {
    unit_vtable(m, u).following.and_then(|f| f(m, u))
}

pub fn unit_following_set(m: &Manager, u: UnitIdx) -> Vec<UnitIdx> {
    unit_vtable(m, u)
        .following_set
        .map_or_else(Vec::new, |f| f(m, u))
}

pub fn unit_control_pid(m: &Manager, u: UnitIdx) -> Option<&PidRef> {
    unit_vtable(m, u).control_pid.and_then(|f| f(m, u))
}

pub fn unit_main_pid(m: &Manager, u: UnitIdx) -> Option<&PidRef> {
    unit_main_pid_full(m, u).map(|(pid, _)| pid)
}

/// The second value is true if the process is not our child.
pub fn unit_main_pid_full(m: &Manager, u: UnitIdx) -> Option<(&PidRef, bool)> {
    unit_vtable(m, u).main_pid.and_then(|f| f(m, u))
}

pub fn unit_test_trigger_loaded(m: &Manager, u: UnitIdx) -> Result {
    let Some(trigger) = m[u].trigger() else {
        log_unit_error!(m, u, "Refusing to start, no unit to trigger.");
        return Err(Errno::ENOENT);
    };
    if m[trigger].load_state != UnitLoadState::Loaded {
        log_unit_error!(
            m,
            u,
            "Refusing to start, unit {} to trigger not loaded.",
            m[trigger].id
        );
        return Err(Errno::ENOENT);
    }
    Ok(())
}

/// Whether a client may enqueue such a job. Turns a restart into a reload if
/// that is what the client prefers.
pub fn unit_queue_job_check_and_mangle_type(
    m: &mut Manager,
    u: UnitIdx,
    t: &mut JobType,
    reload_if_possible: bool,
) -> std::result::Result<(), BusError> {
    let mangled = match *t {
        JobType::Restart if reload_if_possible && unit_can_reload(m, u) => JobType::ReloadOrStart,
        JobType::TryRestart if reload_if_possible && unit_can_reload(m, u) => JobType::TryReload,
        t => t,
    };
    let unit = &m[u];

    // Stopping such a unit is fine, unless there is nothing to stop.
    if mangled == JobType::Stop
        && unit.load_state.is_error()
        && unit_active_state(m, u) == UnitActiveState::Inactive
    {
        return Err(BusError::new(
            BUS_ERROR_NO_SUCH_UNIT,
            format!("Unit {} not loaded.", unit.id),
        ));
    }

    let refused = match mangled {
        JobType::Start => unit.refuse_manual_start,
        JobType::Stop => unit.refuse_manual_stop,
        JobType::Restart | JobType::TryRestart => {
            unit.refuse_manual_start || unit.refuse_manual_stop
        }
        JobType::ReloadOrStart => {
            unit.refuse_manual_start && job_type_collapse(m, mangled, u) == JobType::Start
        }
        _ => false,
    };
    if refused {
        return Err(BusError::new(
            BUS_ERROR_ONLY_BY_DEPENDENCY,
            format!(
                "Operation refused, unit {} may be requested by dependency only (it is configured to refuse manual start/stop).",
                unit.id
            ),
        ));
    }

    // dbus-broker asks us to start services. Those with Type=dbus depend on
    // dbus.socket, so if that is about to stop the jobs would conflict.
    if mangled == JobType::Start
        && unit.unit_type() == UnitType::Service
        && unit.service().kind == Some(ServiceType::Dbus)
        && [SPECIAL_DBUS_SOCKET, SPECIAL_DBUS_SERVICE]
            .into_iter()
            .any(|dbus| m.unit(dbus).is_some_and(|dbus| unit_stop_pending(m, dbus)))
    {
        return Err(BusError::new(
            BUS_ERROR_SHUTTING_DOWN,
            format!(
                "Operation for unit {} refused, D-Bus is shutting down.",
                unit.id
            ),
        ));
    }

    *t = mangled;
    Ok(())
}

pub(super) fn marker_bit(marker: UnitMarker) -> u32 {
    1 << marker as u32
}

/// Returns the bits to set and the ones to change. `is_relative` is true for
/// markers with a sign: without one, a marker replaces all earlier ones.
pub fn parse_unit_marker(marker: &str, settings: &mut u32, mask: &mut u32) -> Result<bool> {
    let (is_relative, set, name) = if let Some(name) = marker.strip_prefix('+') {
        (true, true, name)
    } else if let Some(name) = marker.strip_prefix('-') {
        (true, false, name)
    } else {
        (false, true, marker)
    };
    let bit = marker_bit(UnitMarker::from_string(name).ok_or(Errno::EINVAL)?);
    if !is_relative {
        *settings = 0;
    }
    if set {
        *settings |= bit;
    } else {
        *settings &= !bit;
    }
    *mask |= bit;
    Ok(is_relative)
}

/// Combines markers like jobs are merged: new ones win.
pub fn unit_normalize_markers(existing_markers: u32, new_markers: u32) -> u32 {
    let reload = marker_bit(UnitMarker::NeedsReload);
    let restart = marker_bit(UnitMarker::NeedsRestart);
    let stop = marker_bit(UnitMarker::NeedsStop);
    let start = marker_bit(UnitMarker::NeedsStart);

    let mut existing = existing_markers;
    if new_markers & stop != 0 {
        existing &= !(restart | start | reload);
    }
    if new_markers & start != 0 {
        existing &= !stop;
    }
    if new_markers & restart != 0 {
        existing &= !(start | reload);
    }

    let mut markers = existing | new_markers;
    if markers & (restart | start | stop) != 0 {
        markers &= !reload;
    }
    if markers & stop != 0 {
        markers &= !(restart | reload);
    }
    if markers & start != 0 {
        markers &= !stop;
    }
    if markers & restart != 0 {
        markers &= !start;
    }
    markers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_without_sign_replaces_the_others() {
        let (mut settings, mut mask) = (0, 0);
        assert_eq!(
            parse_unit_marker("+needs-reload", &mut settings, &mut mask),
            Ok(true)
        );
        assert_eq!(
            parse_unit_marker("-needs-stop", &mut settings, &mut mask),
            Ok(true)
        );
        let (reload, stop) = (
            marker_bit(UnitMarker::NeedsReload),
            marker_bit(UnitMarker::NeedsStop),
        );
        assert_eq!((settings, mask), (reload, reload | stop));

        assert_eq!(
            parse_unit_marker("needs-restart", &mut settings, &mut mask),
            Ok(false)
        );
        assert_eq!(settings, marker_bit(UnitMarker::NeedsRestart));
        assert_eq!(
            parse_unit_marker("nonsense", &mut settings, &mut mask),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn new_markers_win() {
        let bit = marker_bit;
        use UnitMarker::{NeedsReload, NeedsRestart, NeedsStart, NeedsStop};
        for (existing, new, expected) in [
            (NeedsRestart, NeedsStop, NeedsStop),
            (NeedsStop, NeedsStart, NeedsStart),
            (NeedsStart, NeedsRestart, NeedsRestart),
            (NeedsRestart, NeedsReload, NeedsRestart),
            (NeedsReload, NeedsStart, NeedsStart),
            (NeedsStop, NeedsReload, NeedsStop),
        ] {
            assert_eq!(
                unit_normalize_markers(bit(existing), bit(new)),
                bit(expected),
                "{existing} + {new}"
            );
        }
    }
}
