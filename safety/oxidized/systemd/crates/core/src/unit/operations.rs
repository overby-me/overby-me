//! Starting, stopping and killing units, and what follows from a change of
//! their state.

use std::collections::HashSet;

use sd_basic::cgroup_util::{
    CGROUP_LIMIT_MAX, CGroupFlags, cg_get_attribute_as_uint64, cg_kill_kernel_sigkill,
    cg_kill_recursive, cg_set_attribute,
};
use sd_basic::condition::{
    ConditionToString, assert_type_to_string, condition_test_list, condition_type_to_string,
};
use sd_basic::log_debug;
use sd_basic::path_util::{empty_or_root, empty_to_root, path_join};
use sd_basic::pidref::{pidref_is_set, pidref_kill, pidref_kill_and_sigcont, pidref_sigqueue};
use sd_basic::process_util::pidref_get_comm;
use sd_basic::signal_util::signal_to_string;
use sd_basic::string_util::strna;
use sd_basic::unit_def::UnitMarker;
use sd_bus::Error as BusError;
use sd_bus::names::{
    BUS_ERROR_NO_SUCH_PROCESS, BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_UNIT_BUSY,
    BUS_ERROR_UNIT_INACTIVE, SD_BUS_ERROR_NOT_SUPPORTED,
};

use super::*;
use crate::cgroup::{unit_cgroup_delegate, unit_prune_cgroup};
use crate::emergency_action::{EmergencyActionFlags, emergency_action};
use crate::job::{JobState, job_add_to_run_queue, job_finish_and_invalidate};
use crate::kill::{KillMode, KillWhom};
use crate::manager::{
    manager_add_job, manager_get_effective_environment, manager_recheck_dbus,
    manager_recheck_journal, manager_ref_console, manager_send_unit_audit,
    manager_send_unit_plymouth, manager_send_unit_supervisor, manager_unref_console,
    manager_update_failed_units,
};
use crate::slice::{
    slice_activating_concurrency_max_reached, slice_concurrency_hard_max_reached,
    slice_concurrency_soft_max_reached,
};
use crate::varlink::manager_varlink_send_managed_oom_update;

/// Tests the conditions or the asserts of the unit.
fn test_conditions(
    m: &mut Manager,
    u: UnitIdx,
    conditions: fn(&mut Unit) -> &mut Vec<Condition>,
    to_string: ConditionToString,
) -> bool {
    let env = manager_get_effective_environment(m);
    let mut list = std::mem::take(conditions(&mut m[u]));
    let holds = condition_test_list(
        &mut list,
        &env,
        to_string,
        Some(&mut |level, _, message| {
            log_unit_full!(m, u, level, "{message}");
        }),
    );
    *conditions(&mut m[u]) = list;
    holds == Ok(true)
}

fn unit_test_condition(m: &mut Manager, u: UnitIdx) -> bool {
    m[u].condition_timestamp = DualTimestamp::now();
    m[u].condition_result =
        test_conditions(m, u, |unit| &mut unit.conditions, condition_type_to_string);
    unit_add_to_dbus_queue(m, u);
    m[u].condition_result
}

fn unit_test_assert(m: &mut Manager, u: UnitIdx) -> bool {
    m[u].assert_timestamp = DualTimestamp::now();
    m[u].assert_result = test_conditions(m, u, |unit| &mut unit.asserts, assert_type_to_string);
    unit_add_to_dbus_queue(m, u);
    m[u].assert_result
}

/// Counts a start. Fails with `ECANCELED` if there were too many.
pub fn unit_test_start_limit(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].start_ratelimit.below() {
        m[u].start_limit_hit = false;
        return Ok(());
    }

    log_unit_warning!(m, u, "Start request repeated too quickly.");
    m[u].start_limit_hit = true;

    let (action, reboot_arg) = (m[u].start_limit_action, m[u].reboot_arg.clone());
    let reason = format!("unit {} failed", m[u].id);
    emergency_action(
        m,
        action,
        EmergencyActionFlags::IS_WATCHDOG
            | EmergencyActionFlags::WARN
            | EmergencyActionFlags::SLEEP_5S
            | EmergencyActionFlags::IS_FAILURE,
        reboot_arg.as_deref(),
        None,
        &reason,
    );
    Err(Errno::ECANCELED)
}

/// Whether what BindsTo= names is active, as far as we are ordered after it.
/// Without the order such a check would be a race.
fn unit_verify_deps(m: &Manager, u: UnitIdx) -> bool {
    for other in m.unit_dependencies(u, UnitDependencyAtom::CANNOT_BE_ACTIVE_WITHOUT) {
        if m[u].has_dependency(UnitDependencyAtom::AFTER, other)
            && !unit_active_state(m, other).is_active_or_reloading()
        {
            log_unit_notice!(
                m,
                u,
                "Bound to unit {}, but unit isn't active.",
                m[other].id
            );
            return false;
        }
    }
    true
}

/// Returns true if something was initiated. Not really errors are:
///
/// * `EALREADY`: the unit is started already
/// * `ECOMM`: a condition does not hold
/// * `EAGAIN`: something is in progress, try again later
///
/// And these are:
///
/// * `EBADR`: units of this type cannot be started
/// * `ECANCELED`: start limit hit
/// * `EPROTO`: an assert does not hold
/// * `EINVAL`: not loaded
/// * `EOPNOTSUPP`: the unit type does not work here
/// * `ENOLINK`: a dependency is not active
/// * `ESTALE`: started before, and that is possible only once
/// * `EDEADLK`: frozen
/// * `ENOENT`: the unit to trigger is not loaded
/// * `ETOOMANYREFS`: the hard concurrency limit of a slice is reached
pub fn unit_start(
    m: &mut Manager,
    u: UnitIdx,
    details: Option<&ActivationDetails>,
) -> Result<bool> {
    let vtable = unit_vtable(m, u);
    let loaded = m[u].load_state == UnitLoadState::Loaded;
    // C lets the job of a unit that is gone wait as well. A new unit of the same name then inherits it, and
    // starts without the jobs for its dependencies.
    if loaded && vtable.subsystem_ratelimited.is_some_and(|f| f(m)) {
        return Err(Errno::EAGAIN);
    }

    // Even for units that nobody can start: this is how waiting for them ends.
    let state = unit_active_state(m, u);
    if state.is_active_or_reloading() {
        return Err(Errno::EALREADY);
    }
    if matches!(
        state,
        UnitActiveState::Deactivating | UnitActiveState::Maintenance
    ) {
        return Err(Errno::EAGAIN);
    }

    if !loaded {
        return Err(Errno::EINVAL);
    }
    if vtable.once_only && m[u].inactive_enter_timestamp.is_set() {
        return Err(Errno::ESTALE);
    }

    // An activating unit may wait for something, and this call can cut that
    // short. The conditions held already then.
    if state != UnitActiveState::Activating {
        if !unit_test_condition(m, u) {
            log_unit_debug!(
                m,
                u,
                "Starting requested but condition not met. Not starting unit."
            );
            return Err(Errno::ECOMM);
        }
        if !unit_test_assert(m, u) {
            log_unit_notice!(m, u, "Starting requested but asserts failed.");
            return Err(Errno::EPROTO);
        }
    }

    // After the conditions, since only this one counts as a failure.
    if !unit_type_supported(m[u].unit_type()) {
        return Err(Errno::EOPNOTSUPP);
    }

    // The jobs took care of that, but the dependencies may have changed since.
    if !unit_verify_deps(m, u) {
        return Err(Errno::ENOLINK);
    }

    if let Some(following) = unit_following(m, u) {
        log_unit_debug!(
            m,
            u,
            "Redirecting start request from {} to {}.",
            m[u].id,
            m[following].id
        );
        return unit_start(m, following, details);
    }

    if m[u].freezer_state != FreezerState::Running {
        return Err(Errno::EDEADLK);
    }

    if let Some(test_startable) = vtable.test_startable
        && !test_startable(m, u)?
    {
        return Ok(false);
    }

    let start = vtable.start.ok_or(Errno::EBADR)?;

    if state.is_inactive_or_failed()
        && let Some(slice) = m[u].slice_idx()
    {
        // Checked when the job was enqueued, but things may have changed.
        if slice_concurrency_hard_max_reached(m, slice, Some(u)) {
            return Err(Errno::ETOOMANYREFS);
        }
        if slice_concurrency_soft_max_reached(m, slice, Some(u))
            || slice_activating_concurrency_max_reached(m, slice, Some(u))
        {
            return Err(Errno::EAGAIN);
        }
    }

    unit_add_to_dbus_queue(m, u);

    // The oldest details win.
    if m[u].activation_details.is_none() {
        m[u].activation_details = details.cloned();
    }

    start(m, u)
}

/// Fails with `EBADR` if units of this type cannot be stopped, `EALREADY` if
/// it is stopped, `EAGAIN` if something is in progress, `EDEADLK` if frozen.
pub fn unit_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if unit_active_state(m, u).is_inactive_or_failed() {
        return Err(Errno::EALREADY);
    }
    if let Some(following) = unit_following(m, u) {
        log_unit_debug!(
            m,
            u,
            "Redirecting stop request from {} to {}.",
            m[u].id,
            m[following].id
        );
        return unit_stop(m, following);
    }
    if m[u].freezer_state != FreezerState::Running {
        return Err(Errno::EDEADLK);
    }
    let stop = unit_vtable(m, u).stop.ok_or(Errno::EBADR)?;
    unit_add_to_dbus_queue(m, u);
    stop(m, u)
}

/// Fails with `EBADR` if units of this type cannot be reloaded, `ENOEXEC` if
/// it is not started, `EAGAIN` if something is in progress, `EDEADLK` if frozen.
pub fn unit_reload(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if m[u].load_state != UnitLoadState::Loaded {
        return Err(Errno::EINVAL);
    }
    if !unit_can_reload(m, u) {
        return Err(Errno::EBADR);
    }

    let state = unit_active_state(m, u);
    // A refresh of the mounts of a service precedes its reload, usually.
    if matches!(
        state,
        UnitActiveState::Reloading | UnitActiveState::Refreshing
    ) {
        return Err(Errno::EAGAIN);
    }
    if state != UnitActiveState::Active {
        log_unit_warning!(m, u, "Unit cannot be reloaded because it is inactive.");
        return Err(Errno::ENOEXEC);
    }

    if let Some(following) = unit_following(m, u) {
        log_unit_debug!(
            m,
            u,
            "Redirecting reload request from {} to {}.",
            m[u].id,
            m[following].id
        );
        return unit_reload(m, following);
    }
    if m[u].freezer_state != FreezerState::Running {
        return Err(Errno::EDEADLK);
    }

    unit_add_to_dbus_queue(m, u);

    match unit_vtable(m, u).reload {
        Some(reload) => reload(m, u),
        None => {
            // Only the units that the reload is propagated to have to do something.
            let state = unit_active_state(m, u);
            unit_notify(m, u, state, state, true);
            Ok(false)
        }
    }
}

/// Queues a job whose failure does not matter.
fn add_job(m: &mut Manager, t: JobType, u: UnitIdx, mode: JobMode) {
    let _ = manager_add_job(m, t, u, mode);
}

fn retroactively_start_dependencies(m: &mut Manager, u: UnitIdx) {
    for (atom, mode) in [
        (
            UnitDependencyAtom::RETROACTIVE_START_REPLACE,
            JobMode::Replace,
        ),
        (UnitDependencyAtom::RETROACTIVE_START_FAIL, JobMode::Fail),
    ] {
        for other in m.unit_dependencies(u, atom) {
            if !m[u].has_dependency(UnitDependencyAtom::AFTER, other)
                && !unit_active_state(m, other).is_active_or_activating()
            {
                add_job(m, JobType::Start, other, mode);
            }
        }
    }
    retroactively_stop(m, u, UnitDependencyAtom::RETROACTIVE_STOP_ON_START);
}

fn retroactively_stop(m: &mut Manager, u: UnitIdx, atom: UnitDependencyAtom) {
    for other in m.unit_dependencies(u, atom) {
        if !unit_active_state(m, other).is_inactive_or_deactivating() {
            add_job(m, JobType::Stop, other, JobMode::Replace);
        }
    }
}

/// Acts on OnSuccess= or OnFailure=.
pub fn unit_start_on_termination_deps(m: &mut Manager, u: UnitIdx, atom: UnitDependencyAtom) {
    let (job_mode, dependency_name) = if atom == UnitDependencyAtom::ON_SUCCESS {
        (m[u].on_success_job_mode, "OnSuccess=")
    } else {
        debug_assert_eq!(
            atom,
            UnitDependencyAtom::ON_FAILURE,
            "no job mode for other dependencies"
        );
        (m[u].on_failure_job_mode, "OnFailure=")
    };

    let others = m.unit_dependencies(u, atom);
    if others.is_empty() {
        return;
    }
    log_unit_info!(m, u, "Triggering {dependency_name} dependencies.");
    let n_jobs = others.len();
    for other in others {
        if let Err(e) = manager_add_job(m, JobType::Start, other, job_mode) {
            log_unit_warning_errno_field!(
                m,
                u,
                e,
                "Failed to enqueue {dependency_name}{} job, ignoring: {}",
                m[other].id,
                e.bus_error_message()
            );
        }
    }
    log_unit_debug!(
        m,
        u,
        "Triggering {dependency_name} dependencies done ({n_jobs} {}).",
        if n_jobs == 1 { "job" } else { "jobs" }
    );
}

/// Tells the units that trigger this one that its state or job changed.
pub fn unit_trigger_notify(m: &mut Manager, u: UnitIdx) {
    for other in m.unit_dependencies(u, UnitDependencyAtom::TRIGGERED_BY) {
        if let Some(trigger_notify) = unit_vtable(m, other).trigger_notify {
            trigger_notify(m, other, u);
        }
    }
}

fn unit_update_on_console(m: &mut Manager, u: UnitIdx) {
    let b = unit_needs_console(m, u);
    if m[u].on_console == b {
        return;
    }
    m[u].on_console = b;
    if b {
        manager_ref_console(m);
    } else {
        manager_unref_console(m);
    }
}

fn unit_emit_audit_start(m: &mut Manager, u: UnitIdx) {
    let t = unit_vtable(m, u).audit_start_message_type;
    if t > 0 {
        manager_send_unit_audit(m, u, t, true);
        m[u].in_audit = true;
    }
}

fn unit_emit_audit_stop(m: &mut Manager, u: UnitIdx, state: UnitActiveState) {
    let vtable = unit_vtable(m, u);
    if vtable.audit_start_message_type <= 0 {
        return;
    }
    let success = state == UnitActiveState::Inactive;
    if std::mem::take(&mut m[u].in_audit) {
        manager_send_unit_audit(m, u, vtable.audit_stop_message_type, success);
    } else {
        // The unit never came up. There is a pair of records anyway.
        manager_send_unit_audit(m, u, vtable.audit_start_message_type, success);
        if success {
            manager_send_unit_audit(m, u, vtable.audit_stop_message_type, true);
        }
    }
}

/// Finishes the job of a unit if it is done, or if the new state contradicts
/// it. Returns true if the job was not about reaching this state.
fn unit_process_job(m: &mut Manager, j: JobIdx, ns: UnitActiveState, reload_success: bool) -> bool {
    use UnitActiveState as S;

    debug_assert!(m[j].installed, "the job of a unit is not installed");

    let is_running = m[j].state == JobState::Running;
    if m[j].state == JobState::Waiting {
        // It may have been held back with EAGAIN because of the old state.
        job_add_to_run_queue(m, j);
    }

    let (result, unexpected) = match m[j].job_type() {
        JobType::Start | JobType::VerifyActive => match ns {
            ns if ns.is_active_or_reloading() => (Some(JobResult::Done), false),
            S::Activating => (None, false),
            _ if !is_running => (None, false),
            S::Failed => (Some(JobResult::Failed), true),
            S::Inactive => (Some(JobResult::Done), true),
            _ => (None, true),
        },
        JobType::Reload => match ns {
            _ if !is_running => (None, false),
            S::Active => (
                Some(if reload_success {
                    JobResult::Done
                } else {
                    JobResult::Failed
                }),
                false,
            ),
            S::Activating | S::Reloading | S::Refreshing => (None, false),
            _ => (
                Some(if reload_success {
                    JobResult::Canceled
                } else {
                    JobResult::Failed
                }),
                true,
            ),
        },
        JobType::Stop | JobType::Restart => match ns {
            ns if ns.is_inactive_or_failed() => (Some(JobResult::Done), false),
            S::Deactivating => (None, false),
            _ if !is_running => (None, false),
            _ => (Some(JobResult::Failed), true),
        },
        #[expect(
            clippy::unreachable,
            reason = "job_install() installs the merged types only, C has assert_not_reached() here"
        )]
        t => unreachable!("{t} installed as the job of a unit"),
    };
    if let Some(result) = result {
        job_finish_and_invalidate(m, j, result, true, false);
    }
    unexpected
}

fn unit_recursive_add_to_run_queue(m: &mut Manager, u: UnitIdx) {
    if let Some(j) = m[u].job {
        job_add_to_run_queue(m, j);
    }
    for child in m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF) {
        if m[child].job.is_some() {
            unit_recursive_add_to_run_queue(m, child);
        }
    }
}

/// Runs jobs of siblings again that a limit of a slice may have held back.
fn unit_check_concurrency_limit(m: &mut Manager, u: UnitIdx) {
    let mut slice = m[u].slice_idx();
    while let Some(s) = slice {
        if m[s].slice().concurrency_soft_max != u32::MAX
            || m[s].slice().activating_concurrency_max != u32::MAX
        {
            for member in m.unit_dependencies(s, UnitDependencyAtom::SLICE_OF) {
                if member != u {
                    unit_recursive_add_to_run_queue(m, member);
                }
            }
        }
        slice = m[s].slice_idx();
    }
}

fn update_timestamps(unit: &mut Unit, os: UnitActiveState, ns: UnitActiveState) {
    let now = DualTimestamp::now();
    unit.state_change_timestamp = now;

    match (os.is_inactive_or_failed(), ns.is_inactive_or_failed()) {
        (true, false) => unit.inactive_exit_timestamp = now,
        (false, true) => unit.inactive_enter_timestamp = now,
        _ => {}
    }
    match (os.is_active_or_reloading(), ns.is_active_or_reloading()) {
        (false, true) => unit.active_enter_timestamp = now,
        (true, false) => unit.active_exit_timestamp = now,
        _ => {}
    }
}

/// The part of [`unit_notify`] that a reload must not do: there the state is
/// only restored, so nothing has happened.
fn propagate_state_change(
    m: &mut Manager,
    u: UnitIdx,
    os: UnitActiveState,
    ns: UnitActiveState,
    reload_success: bool,
) {
    let unexpected = match m[u].job {
        Some(j) => unit_process_job(m, j, ns, reload_success),
        None => true,
    };

    // Otherwise the job took care of the dependencies.
    if unexpected {
        if os.is_inactive_or_failed() && ns.is_active_or_activating() {
            retroactively_start_dependencies(m, u);
        } else if os.is_active_or_activating() && ns.is_inactive_or_deactivating() {
            retroactively_stop(m, u, UnitDependencyAtom::RETROACTIVE_STOP_ON_STOP);
        }
    }

    if ns.is_active_or_reloading() && !os.is_active_or_reloading() {
        unit_emit_audit_start(m, u);
        manager_send_unit_plymouth(m, u);
        manager_send_unit_supervisor(m, u, true);
    } else if ns.is_inactive_or_failed() && !os.is_inactive_or_failed() {
        unit_emit_audit_stop(m, u, ns);
        manager_send_unit_supervisor(m, u, false);
        unit_log_resources(m, u);
    }

    if ns == UnitActiveState::Inactive
        && !matches!(
            os,
            UnitActiveState::Failed | UnitActiveState::Inactive | UnitActiveState::Maintenance
        )
    {
        unit_start_on_termination_deps(m, u, UnitDependencyAtom::ON_SUCCESS);
    } else if ns != os && ns == UnitActiveState::Failed {
        unit_start_on_termination_deps(m, u, UnitDependencyAtom::ON_FAILURE);
    }
}

fn act_on_result(m: &mut Manager, u: UnitIdx, os: UnitActiveState, ns: UnitActiveState) {
    let (action, flags, exit_status, what) =
        if os != UnitActiveState::Failed && ns == UnitActiveState::Failed {
            (
                m[u].failure_action,
                EmergencyActionFlags::WARN
                    | EmergencyActionFlags::SLEEP_5S
                    | EmergencyActionFlags::IS_FAILURE,
                unit_failure_action_exit_status(m, u),
                "failed",
            )
        } else if !os.is_inactive_or_failed() && ns == UnitActiveState::Inactive {
            (
                m[u].success_action,
                EmergencyActionFlags::empty(),
                unit_success_action_exit_status(m, u),
                "succeeded",
            )
        } else {
            return;
        };
    let reboot_arg = m[u].reboot_arg.clone();
    let reason = format!("unit {} {what}", m[u].id);
    emergency_action(
        m,
        action,
        flags,
        reboot_arg.as_deref(),
        exit_status,
        &reason,
    );
}

/// To be called by the unit types for every change of their own state, even if
/// `os` and `ns`, the old and the new general one, are the same.
pub fn unit_notify(
    m: &mut Manager,
    u: UnitIdx,
    os: UnitActiveState,
    ns: UnitActiveState,
    reload_success: bool,
) {
    // Early, so that this change is announced before that of the job.
    unit_add_to_dbus_queue(m, u);

    // Also for units that never asked for systemd-oomd: a reload may have
    // taken that away, and it does not know about the old setting.
    if os != ns && (ns.is_inactive_or_failed() || ns.is_active_or_reloading()) {
        let _ = manager_varlink_send_managed_oom_update(m, u);
    }

    if !m.is_reloading() {
        update_timestamps(&mut m[u], os, ns);
    }

    manager_update_failed_units(m, u, ns == UnitActiveState::Failed);

    if ns.is_inactive_or_failed() {
        for marker in [
            UnitMarker::NeedsReload,
            UnitMarker::NeedsRestart,
            UnitMarker::NeedsStop,
        ] {
            m[u].markers &= !state::marker_bit(marker);
        }
        unit_prune_cgroup(m, u);
        unit_unlink_state_files(m, u);
    } else if ns.is_active_or_activating() {
        // Upstream has another branch that drops NeedsReload for a reloading
        // unit, but this condition covers that state too, so it never runs.
        m[u].markers &= !state::marker_bit(UnitMarker::NeedsStart);
    }

    unit_update_on_console(m, u);

    if !m.is_reloading() {
        propagate_state_change(m, u, os, ns, reload_success);
    }

    manager_recheck_journal(m);
    manager_recheck_dbus(m);

    unit_trigger_notify(m, u);

    if !m.is_reloading() {
        act_on_result(m, u, os, ns);
    }

    // All that follows is about a lasting state and not about the change, may
    // concern several units, and is not to be done during a reload. Hence the
    // queues.
    if ns.is_inactive_or_failed() {
        for other in m.unit_dependencies(u, UnitDependencyAtom::ADD_STOP_WHEN_UNNEEDED_QUEUE) {
            unit_submit_to_stop_when_unneeded_queue(m, other);
        }
        for other in m.unit_dependencies(u, UnitDependencyAtom::ADD_CANNOT_BE_ACTIVE_WITHOUT_QUEUE)
        {
            unit_submit_to_stop_when_bound_queue(m, other);
        }
        unit_submit_to_start_when_upheld_queue(m, u);
        unit_add_to_gc_queue(m, u);
        unit_submit_to_release_resources_queue(m, u);
        unit_check_concurrency_limit(m, u);
        m.may_dispatch_stop_notify_queue = Some(true);
    } else if ns.is_active_or_reloading() {
        for other in m.unit_dependencies(u, UnitDependencyAtom::ADD_START_WHEN_UPHELD_QUEUE) {
            unit_submit_to_start_when_upheld_queue(m, other);
        }
        unit_submit_to_stop_when_unneeded_queue(m, u);
        // Something we need may have vanished since. A Type=oneshot service,
        // for example, never is active at all.
        unit_submit_to_stop_when_bound_queue(m, u);
        unit_check_concurrency_limit(m, u);
    }

    // This makes room for ActivatingConcurrencyMax=.
    if os == UnitActiveState::Activating && ns != UnitActiveState::Activating {
        unit_check_concurrency_limit(m, u);
    }
}

pub fn unit_reset_failed(m: &mut Manager, u: UnitIdx) {
    if let Some(reset_failed) = unit_vtable(m, u).reset_failed {
        reset_failed(m, u);
    }
    m[u].start_ratelimit.reset();
    m[u].start_limit_hit = false;
    let _ = unit_set_debug_invocation(m, u, false);
}

pub fn unit_notify_cgroup_oom(m: &mut Manager, u: UnitIdx, managed_oom: bool) {
    if let Some(notify_cgroup_oom) = unit_vtable(m, u).notify_cgroup_oom {
        notify_cgroup_oom(m, u, managed_oom);
    }
}

/// Main and control process, which get signals by themselves.
fn unit_pid_set(m: &Manager, u: UnitIdx) -> HashSet<i32> {
    [unit_main_pid(m, u), unit_control_pid(m, u)]
        .into_iter()
        .flatten()
        .filter(|pid| pidref_is_set(pid))
        .map(|pid| pid.pid)
        .collect()
}

fn kill_or_sigqueue(pidref: &PidRef, signo: i32, code: i32, value: i32) -> Result {
    let signal = signal_to_string(signo);
    if code == libc::SI_QUEUE {
        log_debug!(
            "Enqueuing value {value} to {} on signal SIG{signal}.",
            pidref.pid
        );
        pidref_sigqueue(pidref, signo, value)
    } else {
        log_debug!("Killing {} with signal SIG{signal}.", pidref.pid);
        pidref_kill(pidref, signo)
    }
}

/// Returns true if the process got the signal.
fn unit_kill_one(
    m: &Manager,
    u: UnitIdx,
    pidref: Option<&PidRef>,
    what: &str,
    signo: i32,
    code: i32,
    value: i32,
) -> std::result::Result<bool, BusError> {
    let Some(pidref) = pidref.filter(|p| pidref_is_set(p)) else {
        return Ok(false);
    };
    let (pid, comm, signal) = (
        pidref.pid,
        pidref_get_comm(pidref).ok(),
        signal_to_string(signo),
    );
    let comm = strna(comm.as_deref());

    match kill_or_sigqueue(pidref, signo, code, value) {
        Ok(()) => {
            log_unit_info!(
                m,
                u,
                "Sent signal SIG{signal} to {what} process {pid} ({comm}) on client request."
            );
            Ok(true)
        }
        Err(Errno::ESRCH) => Ok(false),
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to send signal SIG{signal} to {what} process {pid} ({comm}) on client request"
            );
            Err(BusError::from_errno(
                e,
                format!(
                    "Failed to send signal SIG{signal} to {what} process {pid} ({comm}): {}",
                    sd_basic::errno::strerror(e)
                ),
            ))
        }
    }
}

/// Returns true if a process got the signal.
fn unit_kill_cgroup(
    m: &Manager,
    u: UnitIdx,
    path: &str,
    whom: KillWhom,
    signo: i32,
) -> std::result::Result<bool, BusError> {
    let mut pids = HashSet::new();
    if signo == libc::SIGKILL {
        match cg_kill_kernel_sigkill(path) {
            Ok(()) => {
                log_unit_info!(
                    m,
                    u,
                    "Killed unit cgroup '{path}' with SIGKILL on client request."
                );
                return Ok(true);
            }
            // An old kernel, so do it one by one.
            Err(Errno::EOPNOTSUPP) => {}
            Err(e) => {
                log_unit_warning_errno!(m, u, e, "Failed to kill unit cgroup '{path}'");
                let message = format!(
                    "Failed to kill unit cgroup: {}",
                    sd_basic::errno::strerror(e)
                );
                return Err(BusError::from_errno(e, message));
            }
        }
    } else if matches!(whom, KillWhom::All | KillWhom::AllFail) {
        pids = unit_pid_set(m, u);
    }

    let mut log = |pid: &PidRef, signo: i32| {
        log_unit_info!(
            m,
            u,
            "Sending signal SIG{} to process {} ({}) on client request.",
            signal_to_string(signo),
            pid.pid,
            strna(pidref_get_comm(pid).ok().as_deref())
        );
        true
    };
    match cg_kill_recursive(
        path,
        signo,
        CGroupFlags::empty(),
        Some(&mut pids),
        Some(&mut log),
    ) {
        Ok(killed) => Ok(killed),
        Err(Errno::ESRCH | Errno::ENOENT) => Ok(false),
        Err(e) => {
            let signal = signal_to_string(signo);
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to send signal SIG{signal} to processes in unit cgroup '{path}' on client request"
            );
            Err(BusError::from_errno(
                e,
                format!(
                    "Failed to send signal SIG{signal} to processes in unit cgroup '{path}': {}",
                    sd_basic::errno::strerror(e)
                ),
            ))
        }
    }
}

/// Sends a signal on behalf of a client, unlike [`unit_kill_context`]. `code`
/// is `SI_USER`, or `SI_QUEUE` to send `value` along.
pub fn unit_kill(
    m: &mut Manager,
    u: UnitIdx,
    whom: KillWhom,
    subgroup: Option<&str>,
    signo: i32,
    code: i32,
    value: i32,
) -> std::result::Result<(), BusError> {
    use KillWhom as W;

    let m = &*m;
    if subgroup.is_some() {
        if !matches!(whom, W::Cgroup | W::CgroupFail) {
            return Err(BusError::new(
                SD_BUS_ERROR_NOT_SUPPORTED,
                "Killing by subgroup is only supported for 'cgroup' or 'cgroup-kill' modes.",
            ));
        }
        if !unit_cgroup_delegate(m, u) {
            return Err(BusError::new(
                SD_BUS_ERROR_NOT_SUPPORTED,
                "Killing by subgroup is only available for units with control group delegation enabled.",
            ));
        }
    }

    let (main_pid, control_pid) = (unit_main_pid(m, u), unit_control_pid(m, u));
    if m[u].cgroup_context.is_none() && main_pid.is_none() && control_pid.is_none() {
        return Err(BusError::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Unit type does not support process killing.",
        ));
    }
    for (wanted, pid, what) in [
        (matches!(whom, W::Main | W::MainFail), main_pid, "main"),
        (
            matches!(whom, W::Control | W::ControlFail),
            control_pid,
            "control",
        ),
    ] {
        let message = match pid {
            _ if !wanted => continue,
            None => format!("{} units have no {what} processes", m[u].unit_type()),
            Some(pid) if !pidref_is_set(pid) => format!("No {what} process to kill"),
            Some(_) => continue,
        };
        return Err(BusError::new(BUS_ERROR_NO_SUCH_PROCESS, message));
    }

    let mut results = Vec::new();
    if matches!(whom, W::Control | W::ControlFail | W::All | W::AllFail) {
        results.push(unit_kill_one(
            m,
            u,
            control_pid,
            "control",
            signo,
            code,
            value,
        ));
    }
    if matches!(whom, W::Main | W::MainFail | W::All | W::AllFail) {
        results.push(unit_kill_one(m, u, main_pid, "main", signo, code, value));
    }
    // Not with values: they are a limited resource, and mean little to a crowd.
    if matches!(whom, W::All | W::AllFail | W::Cgroup | W::CgroupFail)
        && code == libc::SI_USER
        && let Some(path) = m[u]
            .cgroup_runtime
            .as_ref()
            .and_then(|rt| rt.cgroup_path.as_deref())
    {
        let path = if empty_or_root(subgroup) {
            path.to_owned()
        } else {
            path_join(&[path, subgroup.unwrap_or("")])
        };
        results.push(unit_kill_cgroup(m, u, &path, whom, signo));
    }

    // The first error, if any, and else whether there was anything to kill.
    let mut killed = false;
    for r in results {
        killed |= r?;
    }
    if !killed
        && matches!(
            whom,
            W::AllFail | W::ControlFail | W::MainFail | W::CgroupFail
        )
    {
        return Err(BusError::new(
            BUS_ERROR_NO_SUCH_PROCESS,
            "No matching processes to kill",
        ));
    }
    Ok(())
}

/// Most likely a helper process of our own, e.g. the one for PAM.
fn ignore_leftover_process(comm: Option<&str>) -> bool {
    comm.is_some_and(|c| c.starts_with('('))
}

/// Returns true in any case, since the process does get the signal.
fn log_kill(m: &Manager, u: UnitIdx, pid: &PidRef, sig: i32) -> bool {
    let comm = pidref_get_comm(pid).ok();
    if !ignore_leftover_process(comm.as_deref()) {
        log_unit_notice!(
            m,
            u,
            "Killing process {} ({}) with signal SIG{}.",
            pid.pid,
            strna(comm.as_deref()),
            signal_to_string(sig)
        );
    }
    true
}

#[derive(Clone, Copy)]
struct StopSignal {
    sig: i32,
    send_sighup: bool,
    noteworthy: bool,
}

/// Returns true if SIGCHLD can be waited for.
fn unit_kill_context_one(
    m: &Manager,
    u: UnitIdx,
    pidref: Option<&PidRef>,
    what: &str,
    is_alien: bool,
    StopSignal {
        sig,
        send_sighup,
        noteworthy,
    }: StopSignal,
) -> bool {
    let Some(pidref) = pidref.filter(|p| pidref_is_set(p)) else {
        return false;
    };
    if noteworthy {
        log_kill(m, u, pidref, sig);
    }
    match pidref_kill_and_sigcont(pidref, sig) {
        Ok(()) => {}
        Err(Errno::ESRCH) => return !is_alien,
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to kill {what} process {} ({}), ignoring",
                pidref.pid,
                strna(pidref_get_comm(pidref).ok().as_deref())
            );
            return false;
        }
    }
    if send_sighup {
        let _ = pidref_kill(pidref, libc::SIGHUP);
    }
    !is_alien
}

/// Keeps a cgroup from getting new processes until it is dropped.
struct PidsMaxRestore<'a> {
    m: &'a Manager,
    u: UnitIdx,
    path: &'a str,
    max: u64,
}

impl<'a> PidsMaxRestore<'a> {
    fn new(m: &'a Manager, u: UnitIdx, path: &'a str) -> Option<Self> {
        let max = cg_get_attribute_as_uint64(path, "pids.max")
            .map_err(|e| {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to read pids.max for control group {}, ignoring",
                    empty_to_root(Some(path))
                )
            })
            .ok()?;
        cg_set_attribute(path, "pids.max", "0")
            .map_err(|e| {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to set pids.max to 0 for control group {}, ignoring",
                    empty_to_root(Some(path))
                )
            })
            .ok()?;
        Some(Self { m, u, path, max })
    }
}

impl Drop for PidsMaxRestore<'_> {
    fn drop(&mut self) {
        let value = if self.max == CGROUP_LIMIT_MAX {
            "max".to_owned()
        } else {
            self.max.to_string()
        };
        if let Err(e) = cg_set_attribute(self.path, "pids.max", &value) {
            log_unit_warning_errno!(
                self.m,
                self.u,
                e,
                "Failed to restore pids.max to {value} for control group {}, ignoring",
                empty_to_root(Some(self.path))
            );
        }
    }
}

/// Kills the processes of the unit in order to stop it. Returns true if there
/// is something to wait for.
pub fn unit_kill_context(m: &mut Manager, u: UnitIdx, k: KillOperation) -> Result<bool> {
    let m = &*m;
    let Some(c) = m[u]
        .kill_context
        .as_deref()
        .filter(|c| c.kill_mode != KillMode::None)
    else {
        return Ok(false);
    };

    let (sig, noteworthy) = match k {
        KillOperation::Terminate => (c.kill_signal, false),
        KillOperation::TerminateAndLog => (c.kill_signal, true),
        KillOperation::Restart => (c.restart_kill_signal(), false),
        KillOperation::Kill => (c.final_kill_signal, true),
        KillOperation::Watchdog => (c.watchdog_signal, true),
    };
    let send_sighup = c.send_sighup
        && matches!(k, KillOperation::Terminate | KillOperation::TerminateAndLog)
        && sig != libc::SIGHUP;

    let (main_pid, is_alien) =
        unit_main_pid_full(m, u).map_or((None, false), |(pid, alien)| (Some(pid), alien));
    let signal = StopSignal {
        sig,
        send_sighup,
        noteworthy,
    };
    let mut wait_for_exit = unit_kill_context_one(m, u, main_pid, "main", is_alien, signal);
    wait_for_exit |= unit_kill_context_one(m, u, unit_control_pid(m, u), "control", false, signal);

    let kill_cgroup = c.kill_mode == KillMode::ControlGroup
        || (c.kill_mode == KillMode::Mixed && k == KillOperation::Kill);
    if kill_cgroup
        && let Some(path) = m[u]
            .cgroup_runtime
            .as_ref()
            .and_then(|rt| rt.cgroup_path.as_deref())
    {
        let _restore = if sig == libc::SIGKILL {
            PidsMaxRestore::new(m, u, path)
        } else {
            None
        };

        let mut log = |pid: &PidRef, sig: i32| log_kill(m, u, pid, sig);
        let r = cg_kill_recursive(
            path,
            sig,
            CGroupFlags::SIGCONT | CGroupFlags::IGNORE_SELF,
            Some(&mut unit_pid_set(m, u)),
            if noteworthy { Some(&mut log) } else { None },
        );
        match r {
            Ok(true) => {
                wait_for_exit = true;
                if send_sighup {
                    let _ = cg_kill_recursive(
                        path,
                        libc::SIGHUP,
                        CGroupFlags::IGNORE_SELF,
                        Some(&mut unit_pid_set(m, u)),
                        None,
                    );
                }
            }
            Ok(false) | Err(Errno::EAGAIN | Errno::ESRCH | Errno::ENOENT) => {}
            Err(e) => {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to kill control group {}, ignoring",
                    empty_to_root(Some(path))
                );
            }
        }
    }
    Ok(wait_for_exit)
}

/// Returns true if there are any.
pub fn unit_warn_leftover_processes(m: &mut Manager, u: UnitIdx, start: bool) -> Result<bool> {
    let m = &*m;
    let cgroup = crate::cgroup::unit_get_cgroup_path_with_fallback(m, u)?;
    let mut log = |pid: &PidRef, _: i32| {
        let comm = pidref_get_comm(pid).ok();
        if ignore_leftover_process(comm.as_deref()) {
            return false;
        }
        let (pid, comm) = (pid.pid, strna(comm.as_deref()));
        if start {
            log_unit_warning!(
                m,
                u,
                "Found left-over process {pid} ({comm}) in control group while starting unit. Ignoring.\n\
                 This usually indicates unclean termination of a previous run, or service implementation deficiencies."
            );
        } else {
            log_unit_info!(
                m,
                u,
                "Unit process {pid} ({comm}) remains running after unit stopped."
            );
        }
        true
    };
    cg_kill_recursive(&cgroup, 0, CGroupFlags::empty(), None, Some(&mut log))
}

/// Without a source yet, creates one. Returns the source to keep.
pub fn unit_arm_timer(
    m: &mut Manager,
    source: Option<SourceId>,
    relative: bool,
    usec: Usec,
    handler: sd_event::Handler<Manager>,
) -> Result<Option<SourceId>> {
    if let Some(s) = source {
        if usec == USEC_INFINITY {
            m.event.set_enabled(s, sd_event::Enabled::Off)?;
        } else {
            if relative {
                m.event.set_time_relative(s, usec)?;
            } else {
                m.event.set_time(s, usec)?;
            }
            m.event.set_enabled(s, sd_event::Enabled::OneShot)?;
        }
        return Ok(Some(s));
    }
    if usec == USEC_INFINITY {
        return Ok(None);
    }

    let s = if relative {
        m.event
            .add_time_relative(libc::CLOCK_MONOTONIC, usec, 0, handler)?
    } else {
        m.event.add_time(libc::CLOCK_MONOTONIC, usec, 0, handler)?
    };
    m.event.set_description(s, "unit-timer");
    Ok(Some(s))
}

pub fn unit_can_live_mount(m: &mut Manager, u: UnitIdx) -> std::result::Result<(), BusError> {
    let vtable = unit_vtable(m, u);
    if vtable.live_mount.is_none() {
        return Err(BusError::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            format!(
                "Live mounting not supported by unit type '{}'",
                m[u].unit_type()
            ),
        ));
    }
    if m[u].load_state != UnitLoadState::Loaded {
        return Err(BusError::new(
            BUS_ERROR_NO_SUCH_UNIT,
            format!("Unit '{}' not loaded, cannot live mount", m[u].id),
        ));
    }
    vtable.can_live_mount.map_or(Ok(()), |f| f(m, u))
}

/// # Panics
///
/// Unless [`unit_can_live_mount`] succeeds for units of this type.
pub fn unit_live_mount(
    m: &mut Manager,
    u: UnitIdx,
    mount: &LiveMount,
) -> std::result::Result<(), BusError> {
    #[expect(clippy::expect_used, reason = "C asserts this as well")]
    let live_mount = unit_vtable(m, u)
        .live_mount
        .expect("unit type without live mounts");
    let refuse = |name, reason| {
        Err(BusError::new(
            name,
            format!(
                "Live mounting '{}' on '{}' for unit '{}' cannot be scheduled: {reason}",
                mount.source, mount.destination, m[u].id
            ),
        ))
    };

    let state = unit_active_state(m, u);
    if !state.is_active_or_reloading() {
        log_unit_debug!(m, u, "Unit not active, cannot perform live mount.");
        return refuse(BUS_ERROR_UNIT_INACTIVE, "unit not active");
    }
    if state == UnitActiveState::Refreshing {
        log_unit_debug!(
            m,
            u,
            "Unit already live mounting, refusing further requests."
        );
        return refuse(BUS_ERROR_UNIT_BUSY, "another live mount in progress");
    }
    if m[u].job.is_some() {
        log_unit_debug!(
            m,
            u,
            "Unit already has a job in progress, cannot live mount"
        );
        return refuse(BUS_ERROR_UNIT_BUSY, "another operation in progress");
    }
    live_mount(m, u, mount)
}
