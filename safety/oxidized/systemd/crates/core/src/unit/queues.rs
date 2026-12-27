//! What puts a unit into the queues of the manager.

use super::*;
use crate::execute::ExecPreserveMode;

pub fn unit_add_to_load_queue(m: &mut Manager, u: UnitIdx) {
    if m[u].load_state == UnitLoadState::Stub {
        m.load_queue.prepend(u);
    }
}

pub fn unit_add_to_cleanup_queue(m: &mut Manager, u: UnitIdx) {
    m.cleanup_queue.prepend(u);
}

pub fn unit_add_to_gc_queue(m: &mut Manager, u: UnitIdx) {
    if !m.gc_unit_queue.contains(u) && !m.cleanup_queue.contains(u) && unit_may_gc(m, u) {
        m.gc_unit_queue.prepend(u);
    }
}

pub fn unit_add_to_dbus_queue(m: &mut Manager, u: UnitIdx) {
    if m[u].load_state == UnitLoadState::Stub || m.dbus_unit_queue.contains(u) {
        return;
    }
    let has_clients = |t: &Option<BusTrack>| t.as_ref().is_some_and(|t| t.count() > 0);
    if !has_clients(&m.bus.subscribed)
        && !has_clients(&m[u].bus_track)
        && !m.bus.has_private_buses()
    {
        m[u].sent_dbus_new_signal = true;
        return;
    }
    m.dbus_unit_queue.prepend(u);
}

pub fn unit_add_to_target_deps_queue(m: &mut Manager, u: UnitIdx) {
    m.target_deps_queue.prepend(u);
}

pub fn unit_submit_to_stop_when_unneeded_queue(m: &mut Manager, u: UnitIdx) {
    if m[u].stop_when_unneeded && unit_active_state(m, u).is_active_or_reloading() {
        m.stop_when_unneeded_queue.prepend(u);
    }
}

pub fn unit_submit_to_start_when_upheld_queue(m: &mut Manager, u: UnitIdx) {
    if unit_active_state(m, u).is_inactive_or_failed()
        && m[u]
            .first_dependency(UnitDependencyAtom::START_STEADILY)
            .is_some()
    {
        m.start_when_upheld_queue.prepend(u);
    }
}

pub fn unit_submit_to_stop_when_bound_queue(m: &mut Manager, u: UnitIdx) {
    if unit_active_state(m, u).is_active_or_reloading()
        && m[u]
            .first_dependency(UnitDependencyAtom::CANNOT_BE_ACTIVE_WITHOUT)
            .is_some()
    {
        m.stop_when_bound_queue.prepend(u);
    }
}

pub fn unit_submit_to_release_resources_queue(m: &mut Manager, u: UnitIdx) {
    let unit = &m[u];
    if unit.job.is_some() || unit.nop_job.is_some() || unit.perpetual {
        return;
    }
    let preserves_until_restart =
        |c: &ExecContext| c.runtime_directory_preserve_mode == ExecPreserveMode::Restart;
    if unit_vtable(m, u).release_resources.is_some()
        || unit
            .exec_context
            .as_deref()
            .is_some_and(preserves_until_restart)
    {
        m.release_resources_queue.prepend(u);
    }
}

pub fn unit_add_to_stop_notify_queue(m: &mut Manager, u: UnitIdx) {
    debug_assert!(
        unit_vtable(m, u).stop_notify.is_some(),
        "units of this type do not wait for others to stop"
    );
    m.stop_notify_queue.prepend(u);
}

pub fn unit_remove_from_stop_notify_queue(m: &mut Manager, u: UnitIdx) {
    m.stop_notify_queue.remove(u);
}
