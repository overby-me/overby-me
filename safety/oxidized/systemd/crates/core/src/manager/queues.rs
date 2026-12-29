//! What is left to do between two events, and the main loop.

use std::rc::Rc;

use sd_basic::unit_def::JobMode;
use sd_basic::watchdog::{watchdog_ping, watchdog_runtime_wait};
use sd_basic::{Result, log_error_errno, log_warning};
use sd_event::Enabled;

use super::jobs::manager_add_job;
use super::status::manager_check_finished;
use super::{Manager, ManagerObjective};
use crate::cgroup::manager_dispatch_cgroup_realize_queue;
use crate::dbus::{bus_send_pending_reload_message, manager_bus_n_queued_write};
use crate::dbus_job::bus_job_send_change_signal;
use crate::dbus_manager::bus_manager_send_reloading;
use crate::dbus_unit::bus_unit_send_change_signal;
use crate::job::{JobResult, JobType, job_finish_and_invalidate, job_may_gc};
use crate::unit::{
    UnitIdx, unit_add_default_target_dependency, unit_add_to_cleanup_queue, unit_add_to_gc_queue,
    unit_free, unit_is_bound_by_inactive, unit_is_unneeded, unit_is_upheld_by_active, unit_load,
    unit_may_gc, unit_release_resources, unit_submit_to_start_when_upheld_queue,
    unit_submit_to_stop_when_bound_queue, unit_submit_to_stop_when_unneeded_queue, unit_vtable,
};
use crate::unit_dependency_atom::UnitDependencyAtom;
use crate::varlink::manager_varlink_send_pending_reload_message;
use crate::varlink_job::varlink_job_send_change_signal;
use crate::varlink_unit::varlink_unit_send_change_signal;

/// With more messages than that waiting to be sent nothing is added.
const MANAGER_BUS_BUSY_THRESHOLD: u64 = 1024;
/// How many units and jobs are announced before events are handled again.
const MANAGER_BUS_MESSAGE_BUDGET: u32 = 100;

// Relative to the marker of the current run. The first three are transient.
/// On the path that is being followed.
const GC_OFFSET_IN_PATH: u32 = 0;
const GC_OFFSET_UNSURE: u32 = 1;
/// Still needed.
const GC_OFFSET_GOOD: u32 = 2;
const GC_OFFSET_BAD: u32 = 3;
const GC_OFFSET_MAX: u32 = 4;

pub(super) fn manager_dispatch_cleanup_queue(m: &mut Manager) -> u32 {
    let mut n = 0;
    while let Some(u) = m.cleanup_queue.head() {
        unit_free(m, u);
        n += 1;
    }
    n
}

fn manager_dispatch_release_resources_queue(m: &mut Manager) -> u32 {
    let mut n = 0;
    while let Some(u) = m.release_resources_queue.pop() {
        n += 1;
        unit_release_resources(m, u);
    }
    n
}

/// Whatever a needed unit refers to is needed as well.
fn unit_gc_mark_good(m: &mut Manager, u: UnitIdx, gc_marker: u32) {
    m[u].gc_marker = gc_marker + GC_OFFSET_GOOD;
    for other in m.unit_dependencies(u, UnitDependencyAtom::REFERENCES) {
        if m[other].gc_marker == gc_marker + GC_OFFSET_UNSURE {
            unit_gc_mark_good(m, other, gc_marker);
        }
    }
}

/// What the units that refer to `u` say about it.
fn gc_verdict_of_referrers(m: &mut Manager, u: UnitIdx, gc_marker: u32) -> u32 {
    let mut verdict = GC_OFFSET_BAD;
    let dependencies = m.unit_dependencies(u, UnitDependencyAtom::REFERENCED_BY);
    let refs: Vec<_> = m[u]
        .refs_by_target
        .iter()
        .map(|(source, _)| *source)
        .collect();
    for other in dependencies.into_iter().chain(refs) {
        unit_gc_sweep(m, other, gc_marker);
        match m[other].gc_marker.wrapping_sub(gc_marker) {
            GC_OFFSET_GOOD => return GC_OFFSET_GOOD,
            GC_OFFSET_BAD => {}
            _ => verdict = GC_OFFSET_UNSURE,
        }
    }
    verdict
}

fn unit_gc_sweep(m: &mut Manager, u: UnitIdx, gc_marker: u32) {
    if m[u].gc_marker.wrapping_sub(gc_marker) < GC_OFFSET_MAX {
        return;
    }

    let verdict = if m.cleanup_queue.contains(u) {
        GC_OFFSET_BAD
    } else if !unit_may_gc(m, u) {
        GC_OFFSET_GOOD
    } else {
        m[u].gc_marker = gc_marker + GC_OFFSET_IN_PATH;
        gc_verdict_of_referrers(m, u, gc_marker)
    };

    match verdict {
        GC_OFFSET_GOOD => unit_gc_mark_good(m, u, gc_marker),
        GC_OFFSET_BAD => {
            m[u].gc_marker = gc_marker + GC_OFFSET_BAD;
            unit_add_to_cleanup_queue(m, u);
        }
        _ => {
            // Part of a cycle, to be looked at later.
            m[u].gc_marker = gc_marker + GC_OFFSET_UNSURE;
            unit_add_to_gc_queue(m, u);
        }
    }
}

pub(super) fn manager_dispatch_gc_unit_queue(m: &mut Manager) -> u32 {
    m.gc_marker = m.gc_marker.wrapping_add(GC_OFFSET_MAX);
    if m.gc_marker.wrapping_add(GC_OFFSET_MAX) <= GC_OFFSET_MAX {
        m.gc_marker = 1;
    }
    let gc_marker = m.gc_marker;

    let mut n = 0;
    while let Some(u) = m.gc_unit_queue.head() {
        unit_gc_sweep(m, u, gc_marker);
        m.gc_unit_queue.remove(u);
        n += 1;

        // Still unsure means that only units of the same kind refer to it.
        if matches!(
            m[u].gc_marker.wrapping_sub(gc_marker),
            GC_OFFSET_BAD | GC_OFFSET_UNSURE
        ) {
            log_unit_debug!(m, u, "Collecting.");
            m[u].gc_marker = gc_marker + GC_OFFSET_BAD;
            unit_add_to_cleanup_queue(m, u);
        }
    }
    n
}

fn manager_dispatch_gc_job_queue(m: &mut Manager) -> u32 {
    let mut n = 0;
    while let Some(j) = m.gc_job_queue.pop() {
        n += 1;
        if job_may_gc(m, j) {
            let u = m[j].unit;
            log_unit_debug!(m, u, "Collecting job.");
            job_finish_and_invalidate(m, j, JobResult::Collected, false, false);
        }
    }
    n
}

fn manager_ratelimit_requeue(m: &mut Manager, u: UnitIdx) -> Result {
    let mut source = m[u].auto_start_stop_event_source.take();
    m.event.drop_source(&mut source);

    // Any of them may have been throttled.
    unit_submit_to_stop_when_unneeded_queue(m, u);
    unit_submit_to_start_when_upheld_queue(m, u);
    unit_submit_to_stop_when_bound_queue(m, u);
    Ok(())
}

/// Whether the unit may be started or stopped now. If not, the unit is queued
/// again later, unless that fails.
fn manager_ratelimit_check_and_queue(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if m[u].auto_start_stop_ratelimit.below() {
        return Ok(true);
    }
    if m[u].auto_start_stop_event_source.is_some() {
        return Ok(false);
    }
    let end = m[u].auto_start_stop_ratelimit.end();
    let handler = Rc::new(move |m: &mut Manager, _, _| manager_ratelimit_requeue(m, u));
    let source = m
        .event
        .add_time(libc::CLOCK_BOOTTIME, end, 0, handler)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to queue timer on event loop"))?;
    m[u].auto_start_stop_event_source = Some(source);
    Ok(false)
}

/// Returns true if the caller may go on, and warns otherwise.
fn check_ratelimit_or_warn(m: &mut Manager, u: UnitIdx, what: &str) -> bool {
    let r = manager_ratelimit_check_and_queue(m, u);
    if r != Ok(true) {
        let later = if r.is_ok() { " Will retry later." } else { "" };
        log_unit_warning!(
            m,
            u,
            "{what} since we tried this too often recently.{later}"
        );
    }
    r == Ok(true)
}

fn enqueue_or_warn(m: &mut Manager, u: UnitIdx, kind: JobType, mode: JobMode) {
    if let Err(e) = manager_add_job(m, kind, u, mode) {
        log_unit_warning_errno_field!(m, u, e, "Failed to enqueue {kind} job, ignoring: {e}");
    }
}

fn manager_dispatch_stop_when_unneeded_queue(m: &mut Manager) -> u32 {
    let mut n = 0;
    while let Some(u) = m.stop_when_unneeded_queue.pop() {
        n += 1;
        if !unit_is_unneeded(m, u) {
            continue;
        }
        log_unit_debug!(m, u, "Unit is not needed anymore.");
        if check_ratelimit_or_warn(m, u, "Unit not needed anymore, but not stopping") {
            enqueue_or_warn(m, u, JobType::Stop, JobMode::Fail);
        }
    }
    n
}

fn manager_dispatch_start_when_upheld_queue(m: &mut Manager) -> u32 {
    let mut n = 0;
    while let Some(u) = m.start_when_upheld_queue.pop() {
        n += 1;
        let Some(culprit) = unit_is_upheld_by_active(m, u) else {
            continue;
        };
        let culprit = m[culprit].id.clone();
        log_unit_debug!(
            m,
            u,
            "Unit is started because upheld by active unit {culprit}."
        );
        let what = format!(
            "Unit needs to be started because active unit {culprit} upholds it, but not starting"
        );
        if check_ratelimit_or_warn(m, u, &what) {
            enqueue_or_warn(m, u, JobType::Start, JobMode::Fail);
        }
    }
    n
}

fn manager_dispatch_stop_when_bound_queue(m: &mut Manager) -> u32 {
    let mut n = 0;
    while let Some(u) = m.stop_when_bound_queue.pop() {
        n += 1;
        let Some(culprit) = unit_is_bound_by_inactive(m, u) else {
            continue;
        };
        let culprit = m[culprit].id.clone();
        log_unit_debug!(
            m,
            u,
            "Unit is stopped because bound to inactive unit {culprit}."
        );
        let what = format!(
            "Unit needs to be stopped because it is bound to inactive unit {culprit} it, but not stopping"
        );
        if check_ratelimit_or_warn(m, u, &what) {
            enqueue_or_warn(m, u, JobType::Stop, JobMode::Replace);
        }
    }
    n
}

#[expect(clippy::expect_used, reason = "C asserts this as well")]
fn manager_dispatch_stop_notify_queue(m: &mut Manager) -> u32 {
    let may_dispatch = m
        .may_dispatch_stop_notify_queue
        .unwrap_or(m.jobs.is_empty());
    m.may_dispatch_stop_notify_queue = Some(false);
    if !may_dispatch {
        return 0;
    }

    let mut n = 0;
    for u in m.stop_notify_queue.iter().collect::<Vec<_>>() {
        // Dealing with another one may have removed it.
        if !m.stop_notify_queue.contains(u) {
            continue;
        }
        let stop_notify = unit_vtable(m, u)
            .stop_notify
            .expect("unit in the queue without a handler for it");
        if stop_notify(m, u) {
            debug_assert!(
                !m.stop_notify_queue.contains(u),
                "the unit was dealt with, but is still queued"
            );
            n += 1;
        }
    }
    n
}

fn manager_dispatch_target_deps_queue(m: &mut Manager) -> Result {
    while let Some(u) = m.target_deps_queue.pop() {
        for target in m.unit_dependencies(u, UnitDependencyAtom::DEFAULT_TARGET_DEPENDENCIES) {
            unit_add_default_target_dependency(m, u, target)?;
        }
    }
    Ok(())
}

pub fn manager_dispatch_load_queue(m: &mut Manager) -> u32 {
    // Loading a unit loads others, which ends up here again.
    if m.dispatching_load_queue {
        return 0;
    }
    m.dispatching_load_queue = true;
    let mut n = 0;
    while let Some(u) = m.load_queue.head() {
        let _ = unit_load(m, u);
        n += 1;
    }
    m.dispatching_load_queue = false;

    // Now all targets are loaded, and their aliases known.
    let _ = manager_dispatch_target_deps_queue(m);
    n
}

fn manager_send_pending_reload_replies(m: &mut Manager) -> u32 {
    let mut n = 0;
    if m.bus.pending_reload_message_dbus.is_some() {
        bus_send_pending_reload_message(m);
        n += 1;
    }
    if m.varlink.pending_reload_message.is_some() {
        manager_varlink_send_pending_reload_message(m);
        n += 1;
    }
    n
}

fn manager_dispatch_dbus_queue(m: &mut Manager) -> u32 {
    // Before the bus is set up, clients that subscribed before a reexecution
    // would miss the signals. Replies to reload requests cannot wait however:
    // the next request may come before the bus daemon is up, and relies on the
    // reply to the previous one having been sent.
    if m.bus.api_bus.is_some() && !m.bus.api_bus_ready {
        return manager_send_pending_reload_replies(m);
    }

    let mut budget = if m.is_reloading()
        || m.send_reloading_done
        || m.bus.pending_reload_message_dbus.is_some()
        || m.varlink.pending_reload_message.is_some()
    {
        // The sooner this is done the better.
        u32::MAX
    } else {
        if m.dbus_unit_queue.is_empty() && m.dbus_job_queue.is_empty() {
            return 0;
        }
        // The threshold is about memory, so it counts a message once for every
        // connection, while the budget is about time.
        if manager_bus_n_queued_write(m) > MANAGER_BUS_BUSY_THRESHOLD {
            return 0;
        }
        MANAGER_BUS_MESSAGE_BUDGET
    };
    let mut spend = || {
        if budget != u32::MAX {
            budget -= 1;
        }
        budget != 0
    };

    let mut n = 0;
    let mut affordable = true;
    while affordable && let Some(u) = m.dbus_unit_queue.head() {
        bus_unit_send_change_signal(m, u);
        varlink_unit_send_change_signal(m, u);
        n += 1;
        affordable = spend();
    }
    while affordable && let Some(j) = m.dbus_job_queue.head() {
        bus_job_send_change_signal(m, j);
        varlink_job_send_change_signal(m, j);
        n += 1;
        affordable = spend();
    }

    if m.send_reloading_done {
        m.send_reloading_done = false;
        bus_manager_send_reloading(m, false);
        n += 1;
    }
    n + manager_send_pending_reload_replies(m)
}

/// In order of importance. Whenever one of them had something to do it starts
/// over, so the later ones only run once all before are empty.
const DISPATCHERS: [fn(&mut Manager) -> u32; 11] = [
    manager_dispatch_load_queue,
    manager_dispatch_gc_job_queue,
    manager_dispatch_gc_unit_queue,
    manager_dispatch_cleanup_queue,
    manager_dispatch_cgroup_realize_queue,
    manager_dispatch_start_when_upheld_queue,
    manager_dispatch_stop_when_bound_queue,
    manager_dispatch_stop_when_unneeded_queue,
    manager_dispatch_release_resources_queue,
    manager_dispatch_stop_notify_queue,
    manager_dispatch_dbus_queue,
];

/// Runs until there is another objective than to go on.
pub fn manager_loop(m: &mut Manager) -> Result {
    debug_assert!(m.is_running(), "manager_startup() has not been called");
    manager_check_finished(m);

    // There may be zombies from before we were executed.
    if let Some(source) = m.sigchld_event_source {
        m.event
            .set_enabled(source, Enabled::On)
            .map_err(|e| log_error_errno!(e, "Failed to enable SIGCHLD event source"))?;
    }

    while m.objective == ManagerObjective::Ok {
        if !m.event_loop_ratelimit.below() {
            log_warning!("Looping too fast. Throttling execution a little.");
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let _ = watchdog_ping();

        if DISPATCHERS.iter().any(|dispatch| dispatch(m) > 0) {
            continue;
        }

        sd_event::run(m, watchdog_runtime_wait(2))
            .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    }
    Ok(())
}
