//! Freezing units. A unit frozen on behalf of its slice is thawed with it,
//! unless it was frozen by itself as well.

use sd_basic::special::{SPECIAL_INIT_SCOPE, SPECIAL_ROOT_SLICE};

use super::*;
use crate::dbus_unit::bus_unit_send_pending_freezer_message;

/// The next state, and the state to end up in.
pub fn unit_next_freezer_state(
    m: &Manager,
    u: UnitIdx,
    action: FreezerAction,
) -> (FreezerState, FreezerState) {
    use FreezerState as S;

    let current = m[u].freezer_state;
    let parent = m[u]
        .slice_idx()
        .map_or(S::Running, |slice| m[slice].freezer_state);
    let next = next_freezer_state(current, parent, action);
    (next, next.objective())
}

fn next_freezer_state(
    current: FreezerState,
    parent: FreezerState,
    action: FreezerAction,
) -> FreezerState {
    use FreezerState as S;

    let is_parent_thawed = matches!(parent, S::Running | S::Thawing);
    match action {
        FreezerAction::Freeze => match current {
            S::Frozen | S::FrozenByParent => S::Frozen,
            _ => S::Freezing,
        },
        FreezerAction::Thaw => match current {
            S::Freezing | S::Frozen if is_parent_thawed => S::Thawing,
            S::Freezing => S::FreezingByParent,
            S::Frozen => S::FrozenByParent,
            // Refused by unit_freezer_action() usually.
            S::Running | S::Thawing | S::FreezingByParent | S::FrozenByParent => current,
        },
        FreezerAction::ParentFreeze => match current {
            S::Freezing | S::Frozen | S::FrozenByParent => current,
            _ => S::FreezingByParent,
        },
        FreezerAction::ParentThaw => match current {
            S::Running | S::Freezing | S::Frozen => current,
            _ => S::Thawing,
        },
    }
}

pub fn unit_can_freeze(m: &Manager, u: UnitIdx) -> bool {
    if m[u].has_name(SPECIAL_ROOT_SLICE) || m[u].has_name(SPECIAL_INIT_SCOPE) {
        return false;
    }
    let vtable = unit_vtable(m, u);
    vtable
        .can_freeze
        .map_or(vtable.freezer_action.is_some(), |f| f(m, u))
}

pub fn unit_set_freezer_state(m: &mut Manager, u: UnitIdx, state: FreezerState) {
    let old_state = m[u].freezer_state;
    if old_state == state {
        return;
    }
    log_unit_debug!(m, u, "Freezer state changed {old_state} -> {state}");
    m[u].freezer_state = state;
    unit_add_to_dbus_queue(m, u);
}

/// The kernel reached a state, which may not be the one that was asked for.
pub fn unit_freezer_complete(m: &mut Manager, u: UnitIdx, kernel_state: FreezerState) {
    debug_assert!(
        matches!(kernel_state, FreezerState::Running | FreezerState::Frozen),
        "the kernel knows nothing of {kernel_state}"
    );

    let state = m[u].freezer_state;
    let expected = matches!(state, FreezerState::Running | FreezerState::Thawing)
        == (kernel_state == FreezerState::Running);
    unit_set_freezer_state(
        m,
        u,
        if expected {
            state.finish()
        } else {
            kernel_state
        },
    );

    let state = m[u].freezer_state;
    log_unit_info!(
        m,
        u,
        "Unit now {}.",
        if state == FreezerState::Running {
            "thawed"
        } else {
            state.as_str()
        }
    );

    let _ = bus_unit_send_pending_freezer_message(m, u, !expected);
}

/// Returns true if `unit_freezer_complete()` will be called later.
pub fn unit_freezer_action(m: &mut Manager, u: UnitIdx, action: FreezerAction) -> Result<bool> {
    use FreezerState as S;

    debug_assert!(
        matches!(action, FreezerAction::Freeze | FreezerAction::Thaw),
        "a client cannot ask for {action:?}"
    );

    let freezer_action = unit_vtable(m, u)
        .freezer_action
        .filter(|_| unit_can_freeze(m, u))
        .ok_or(Errno::EOPNOTSUPP)?;
    if m[u].job.is_some() {
        return Err(Errno::EBUSY);
    }
    if m[u].load_state != UnitLoadState::Loaded
        || unit_active_state(m, u) != UnitActiveState::Active
    {
        return Err(Errno::EHOSTDOWN);
    }
    match (action, m[u].freezer_state) {
        (FreezerAction::Freeze, S::Freezing | S::FreezingByParent)
        | (FreezerAction::Thaw, S::Thawing) => {
            return Err(Errno::EALREADY);
        }
        (FreezerAction::Thaw, S::FreezingByParent | S::FrozenByParent) => {
            return Err(Errno::EDEADLK);
        }
        _ => {}
    }

    let is_pending = freezer_action(m, u, action)?;
    debug_assert!(
        !is_pending
            || matches!(
                m[u].freezer_state,
                S::Freezing | S::FreezingByParent | S::Thawing
            ),
        "something is pending for a unit that is {}",
        m[u].freezer_state
    );
    Ok(is_pending)
}

#[cfg(test)]
mod tests {
    use super::FreezerAction::{Freeze, ParentFreeze, ParentThaw, Thaw};
    use super::FreezerState::{
        Freezing, FreezingByParent, Frozen, FrozenByParent, Running, Thawing,
    };
    use super::*;

    #[test]
    fn a_unit_stays_frozen_as_long_as_somebody_wants_it() {
        for (current, parent, action, expected) in [
            (Running, Running, Freeze, Freezing),
            (Running, Running, ParentFreeze, FreezingByParent),
            (FrozenByParent, Frozen, Freeze, Frozen),
            (Frozen, Frozen, Thaw, FrozenByParent),
            (Freezing, Frozen, Thaw, FreezingByParent),
            (Frozen, Running, Thaw, Thawing),
            (Frozen, Thawing, ParentThaw, Frozen),
            (FrozenByParent, Thawing, ParentThaw, Thawing),
            (Frozen, Freezing, ParentFreeze, Frozen),
        ] {
            assert_eq!(
                next_freezer_state(current, parent, action),
                expected,
                "{current} {parent} {action:?}"
            );
        }
    }
}
