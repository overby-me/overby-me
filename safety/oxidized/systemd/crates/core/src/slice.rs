//! `src/core/slice.c`

use std::fmt::Write;

use sd_basic::fdset::FdSet;
use sd_basic::serialize::serialize_item;
use sd_basic::special::{SPECIAL_ROOT_SLICE, SPECIAL_SHUTDOWN_TARGET, SPECIAL_SYSTEM_SLICE};
use sd_basic::unit_def::{SliceState, UnitActiveState, UnitDependency, UnitLoadState, UnitType};
use sd_basic::unit_name::{slice_build_parent_slice, slice_name_is_valid, unit_name_to_path};
use sd_basic::{Errno, Result, log_error_errno};

use crate::cgroup::{
    FreezerAction, cgroup_context_dump, manager_owns_host_root_cgroup, unit_cgroup_freezer_action,
    unit_realize_cgroup, unit_reset_accounting,
};
use crate::dbus_slice::{bus_slice_commit_properties, bus_slice_set_property};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::job::{JobResult, JobType};
use crate::manager::{Manager, ManagerTestRunFlags};
use crate::unit::{
    UnitDependencyMask, UnitIdx, UnitKind, UnitStatusMessageFormats, UnitVTable,
    unit_acquire_invocation_id, unit_active_state, unit_add_dependency_by_name,
    unit_add_to_dbus_queue, unit_add_to_load_queue, unit_add_two_dependencies_by_name,
    unit_can_freeze, unit_load_fragment_and_dropin, unit_new_for_name, unit_notify,
    unit_patch_contexts, unit_vtable,
};
use crate::unit_dependency_atom::UnitDependencyAtom;

pub struct Slice {
    pub state: SliceState,
    pub deserialized_state: SliceState,

    pub concurrency_soft_max: u32,
    pub concurrency_hard_max: u32,
    pub activating_concurrency_max: u32,
}

impl Default for Slice {
    fn default() -> Self {
        Self {
            state: SliceState::Dead,
            deserialized_state: SliceState::Dead,
            concurrency_soft_max: u32::MAX,
            concurrency_hard_max: u32::MAX,
            activating_concurrency_max: u32::MAX,
        }
    }
}

fn state_translation(state: SliceState) -> UnitActiveState {
    match state {
        SliceState::Dead => UnitActiveState::Inactive,
        SliceState::Active => UnitActiveState::Active,
    }
}

fn slice_init(m: &mut Manager, u: UnitIdx) {
    m[u].ignore_on_isolate = true;
}

fn slice_set_state(m: &mut Manager, u: UnitIdx, state: SliceState) {
    let old_state = m[u].slice().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].slice_mut().state = state;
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

fn slice_add_parent_slice(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].slice_idx().is_some() {
        return Ok(());
    }
    // There is none for the root slice.
    if let Some(parent) = slice_build_parent_slice(&m[u].id)? {
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::InSlice,
            &parent,
            true,
            UnitDependencyMask::IMPLICIT,
        )?;
    }
    Ok(())
}

fn slice_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].default_dependencies {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::Before,
            UnitDependency::Conflicts,
            SPECIAL_SHUTDOWN_TARGET,
            true,
            UnitDependencyMask::DEFAULT,
        )?;
    }
    Ok(())
}

fn slice_verify(m: &Manager, u: UnitIdx) -> Result {
    if !slice_name_is_valid(&m[u].id) {
        log_unit_error!(m, u, "Slice name {} is not valid. Refusing.", m[u].id);
        return Err(Errno::ENOEXEC);
    }
    let parent = slice_build_parent_slice(&m[u].id)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to determine parent slice"))?;

    if m.test_run_flags
        .contains(ManagerTestRunFlags::IGNORE_DEPENDENCIES)
    {
        return Ok(());
    }
    let is_inside = match (m[u].slice_idx(), &parent) {
        (Some(slice), Some(parent)) => m[slice].has_name(parent),
        (slice, parent) => slice.is_none() && parent.is_none(),
    };
    if !is_inside {
        log_unit_error!(m, u, "Located outside of parent slice. Refusing.");
        return Err(Errno::ENOEXEC);
    }
    Ok(())
}

/// The root slice and, in PID 1, the system slice exist without a unit file,
/// and always run.
fn slice_load_perpetual_slice(m: &mut Manager, u: UnitIdx) {
    let description = if m[u].has_name(SPECIAL_ROOT_SLICE) {
        "Root Slice"
    } else if m.is_system() && m[u].has_name(SPECIAL_SYSTEM_SLICE) {
        "System Slice"
    } else {
        return;
    };
    let unit = &mut m[u];
    unit.perpetual = true;
    unit.default_dependencies = false;
    unit.description
        .get_or_insert_with(|| description.to_owned());
    if unit.documentation.is_empty() {
        unit.documentation.push("man:systemd.special(7)".to_owned());
    }
}

fn slice_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the slice is loaded already"
    );

    slice_load_perpetual_slice(m, u);
    unit_load_fragment_and_dropin(m, u, false)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }

    unit_patch_contexts(m, u)?;
    slice_add_parent_slice(m, u)?;
    slice_add_default_dependencies(m, u)?;

    if m[u].description.is_none()
        && let Ok(path) = unit_name_to_path(&m[u].id)
    {
        m[u].description = Some(format!("Slice {path}"));
    }
    slice_verify(m, u)
}

fn slice_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let s = m[u].slice();
    debug_assert_eq!(
        s.state,
        SliceState::Dead,
        "coldplug of a slice that has a state already"
    );
    if s.deserialized_state != s.state {
        let state = s.deserialized_state;
        slice_set_state(m, u, state);
    }
    Ok(())
}

fn slice_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let _ = writeln!(f, "{prefix}Slice State: {}", m[u].slice().state);
    cgroup_context_dump(m, u, f, prefix);
}

fn slice_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert_eq!(
        m[u].slice().state,
        SliceState::Dead,
        "start of a slice that is active"
    );
    unit_acquire_invocation_id(m, u)?;
    let _ = unit_realize_cgroup(m, u);
    let _ = unit_reset_accounting(m, u);
    slice_set_state(m, u, SliceState::Active);
    Ok(true)
}

fn slice_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert_eq!(
        m[u].slice().state,
        SliceState::Active,
        "stop of a slice that is not active"
    );
    // unit_notify() takes care of the cgroup.
    slice_set_state(m, u, SliceState::Dead);
    Ok(true)
}

fn slice_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, _fds: &mut FdSet) -> Result {
    let _ = serialize_item(f, "state", m[u].slice().state.as_str());
    Ok(())
}

fn slice_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    _fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match SliceState::from_string(value) {
            Some(state) => m[u].slice_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state: {value}"),
        },
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn slice_make_perpetual(m: &mut Manager, name: &str) -> Result<UnitIdx> {
    let u = match m.unit(name) {
        Some(u) => u,
        None => unit_new_for_name(m, name)
            .map_err(|e| log_error_errno!(e, "Failed to allocate the special {name} unit"))?,
    };
    m[u].perpetual = true;
    m[u].slice_mut().deserialized_state = SliceState::Active;
    unit_add_to_load_queue(m, u);
    unit_add_to_dbus_queue(m, u);
    Ok(u)
}

fn slice_enumerate_perpetual(m: &mut Manager) {
    if let Ok(u) = slice_make_perpetual(m, SPECIAL_ROOT_SLICE)
        && manager_owns_host_root_cgroup(m)
    {
        // The slice covers the whole system then, for which the kernel does
        // the accounting anyway.
        let context = m[u].cgroup_mut();
        context.tasks_accounting = true;
        context.memory_accounting = true;
    }
    if m.is_system() {
        let _ = slice_make_perpetual(m, SPECIAL_SYSTEM_SLICE);
    }
}

fn slice_can_freeze(m: &Manager, u: UnitIdx) -> bool {
    m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF)
        .into_iter()
        .all(|member| unit_can_freeze(m, member))
}

fn slice_freezer_action(m: &mut Manager, u: UnitIdx, action: FreezerAction) -> Result<bool> {
    // If the parent asks, somebody further up has checked already.
    if action == FreezerAction::Freeze && !slice_can_freeze(m, u) {
        log_unit_warning!(
            m,
            u,
            "Requested freezer operation is not supported by all children of the slice."
        );
        return Ok(false);
    }
    let child_action = match action {
        FreezerAction::Freeze => FreezerAction::ParentFreeze,
        FreezerAction::Thaw => FreezerAction::ParentThaw,
        action => action,
    };
    for member in m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF) {
        if let Some(freezer_action) = unit_vtable(m, member).freezer_action {
            freezer_action(m, member, child_action)?;
        }
    }
    unit_cgroup_freezer_action(m, u, action)
}

/// Units that run in the slice or any slice below, except for `ignore`.
pub fn slice_get_currently_active(
    m: &Manager,
    slice: UnitIdx,
    ignore: Option<UnitIdx>,
    with_pending: bool,
) -> u32 {
    let mut n = 0;
    for member in m.unit_dependencies(slice, UnitDependencyAtom::SLICE_OF) {
        if Some(member) == ignore {
            continue;
        }
        let is_pending = || {
            m[member].job.is_some_and(|j| {
                matches!(
                    m[j].job_type(),
                    JobType::Start | JobType::Restart | JobType::Reload
                )
            })
        };
        if !unit_active_state(m, member).is_inactive_or_failed() || (with_pending && is_pending()) {
            n += 1;
        }
        if m[member].unit_type() == UnitType::Slice {
            n += slice_get_currently_active(m, member, ignore, with_pending);
        }
    }
    n
}

fn slice_get_currently_activating(m: &Manager, slice: UnitIdx, ignore: Option<UnitIdx>) -> u32 {
    let mut n = 0;
    for member in m.unit_dependencies(slice, UnitDependencyAtom::SLICE_OF) {
        if Some(member) == ignore {
            continue;
        }
        if unit_active_state(m, member) == UnitActiveState::Activating {
            n += 1;
        }
        if m[member].unit_type() == UnitType::Slice {
            n += slice_get_currently_activating(m, member, ignore);
        }
    }
    n
}

/// Whether the limit of the slice, or of one it is in, is reached.
fn any_limit_reached(
    m: &Manager,
    slice: UnitIdx,
    limit: fn(&Slice) -> u32,
    current: &dyn Fn(UnitIdx) -> u32,
) -> bool {
    let max = limit(m[slice].slice());
    (max != u32::MAX && current(slice) >= max)
        || m[slice]
            .slice_idx()
            .is_some_and(|parent| any_limit_reached(m, parent, limit, current))
}

pub fn slice_concurrency_soft_max_reached(
    m: &Manager,
    slice: UnitIdx,
    ignore: Option<UnitIdx>,
) -> bool {
    any_limit_reached(m, slice, |s| s.concurrency_soft_max, &|s| {
        slice_get_currently_active(m, s, ignore, false)
    })
}

pub fn slice_concurrency_hard_max_reached(
    m: &Manager,
    slice: UnitIdx,
    ignore: Option<UnitIdx>,
) -> bool {
    any_limit_reached(m, slice, |s| s.concurrency_hard_max, &|s| {
        slice_get_currently_active(m, s, ignore, true)
    })
}

pub fn slice_activating_concurrency_max_reached(
    m: &Manager,
    slice: UnitIdx,
    ignore: Option<UnitIdx>,
) -> bool {
    any_limit_reached(m, slice, |s| s.activating_concurrency_max, &|s| {
        slice_get_currently_activating(m, s, ignore)
    })
}

pub static SLICE_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Slice"),
    init: Some(slice_init),
    can_transient: true,
    can_set_managed_oom: true,
    coldplug: Some(slice_coldplug),
    dump: Some(slice_dump),
    start: Some(slice_start),
    stop: Some(slice_stop),
    freezer_action: Some(slice_freezer_action),
    can_freeze: Some(slice_can_freeze),
    serialize: Some(slice_serialize),
    deserialize_item: Some(slice_deserialize_item),
    bus_set_property: Some(bus_slice_set_property),
    bus_commit_properties: Some(bus_slice_commit_properties),
    enumerate_perpetual: Some(slice_enumerate_perpetual),
    status_message_formats: UnitStatusMessageFormats {
        finished_start_job: &[(JobResult::Done, "Created slice {}.")],
        finished_stop_job: &[(JobResult::Done, "Removed slice {}.")],
        ..UnitStatusMessageFormats::DEFAULT
    },
    ..UnitVTable::base(
        &["Unit", "Slice", "Install"],
        || UnitKind::Slice(Box::default()),
        slice_load,
        |m, u| state_translation(m[u].slice().state),
        |m, u| m[u].slice().state.as_str(),
    )
};
