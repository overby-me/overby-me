//! `src/core/target.c`

use std::fmt::Write;

use sd_basic::Result;
use sd_basic::fdset::FdSet;
use sd_basic::serialize::serialize_item;
use sd_basic::special::SPECIAL_SHUTDOWN_TARGET;
use sd_basic::unit_def::{TargetState, UnitActiveState, UnitDependency, UnitLoadState};

use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::job::JobResult;
use crate::manager::Manager;
use crate::unit::{
    UnitDependencyMask, UnitIdx, UnitKind, UnitStatusMessageFormats, UnitVTable,
    unit_acquire_invocation_id, unit_add_default_target_dependency,
    unit_add_two_dependencies_by_name, unit_load_fragment_and_dropin, unit_notify,
};
use crate::unit_dependency_atom::UnitDependencyAtom;

pub struct Target {
    pub state: TargetState,
    pub deserialized_state: TargetState,
}

impl Default for Target {
    fn default() -> Self {
        Self {
            state: TargetState::Dead,
            deserialized_state: TargetState::Dead,
        }
    }
}

fn state_translation(state: TargetState) -> UnitActiveState {
    match state {
        TargetState::Dead => UnitActiveState::Inactive,
        TargetState::Active => UnitActiveState::Active,
    }
}

fn target_set_state(m: &mut Manager, u: UnitIdx, state: TargetState) {
    let old_state = m[u].target().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].target_mut().state = state;
    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        true,
    );
}

fn target_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies {
        return Ok(());
    }

    // Requirement dependencies imply an ordering for targets, unless there is
    // a contradicting one.
    for other in m.unit_dependencies(u, UnitDependencyAtom::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE) {
        unit_add_default_target_dependency(m, other, u)?;
    }

    if m[u].has_name(SPECIAL_SHUTDOWN_TARGET) {
        return Ok(());
    }
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_SHUTDOWN_TARGET,
        true,
        UnitDependencyMask::DEFAULT,
    )?;
    Ok(())
}

fn target_load(m: &mut Manager, u: UnitIdx) -> Result {
    unit_load_fragment_and_dropin(m, u, true)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }
    target_add_default_dependencies(m, u)
}

fn target_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let t = m[u].target();
    debug_assert_eq!(
        t.state,
        TargetState::Dead,
        "coldplug of a target that has a state already"
    );
    if t.deserialized_state != t.state {
        let state = t.deserialized_state;
        target_set_state(m, u, state);
    }
    Ok(())
}

fn target_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let _ = writeln!(f, "{prefix}Target State: {}", m[u].target().state);
}

fn target_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert_eq!(
        m[u].target().state,
        TargetState::Dead,
        "start of a target that is active"
    );
    unit_acquire_invocation_id(m, u)?;
    target_set_state(m, u, TargetState::Active);
    Ok(true)
}

fn target_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert_eq!(
        m[u].target().state,
        TargetState::Active,
        "stop of a target that is not active"
    );
    target_set_state(m, u, TargetState::Dead);
    Ok(true)
}

fn target_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, _fds: &mut FdSet) -> Result {
    let _ = serialize_item(f, "state", m[u].target().state.as_str());
    Ok(())
}

fn target_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    _fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match TargetState::from_string(value) {
            Some(state) => m[u].target_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state: {value}"),
        },
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

pub static TARGET_VTABLE: UnitVTable = UnitVTable {
    can_fail: true,
    coldplug: Some(target_coldplug),
    dump: Some(target_dump),
    start: Some(target_start),
    stop: Some(target_stop),
    serialize: Some(target_serialize),
    deserialize_item: Some(target_deserialize_item),
    status_message_formats: UnitStatusMessageFormats {
        finished_start_job: &[(JobResult::Done, "Reached target {}.")],
        finished_stop_job: &[(JobResult::Done, "Stopped target {}.")],
        ..UnitStatusMessageFormats::DEFAULT
    },
    notify_supervisor: true,
    ..UnitVTable::base(
        &["Unit", "Target", "Install"],
        || UnitKind::Target(Box::default()),
        target_load,
        |m, u| state_translation(m[u].target().state),
        |m, u| m[u].target().state.as_str(),
    )
};
