//! `src/core/dbus-slice.c`

use sd_basic::unit_def::UnitLoadState;
use sd_bus::{BusResult, Message};

use crate::cgroup::unit_realize_cgroup;
use crate::dbus_cgroup::bus_cgroup_set_property;
use crate::dbus_util::{BusVtable, bus_set_transient_unsigned, unit_property};
use crate::manager::Manager;
use crate::slice::slice_get_currently_active;
use crate::unit::{UnitIdx, UnitWriteFlags};

pub static BUS_SLICE_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        // Not marked as constant, since they should become changeable with "systemctl set-property"
        // one day.
        unit_property!(
            "ConcurrencyHardMax",
            "u",
            |m, u| m[u].slice().concurrency_hard_max,
            0
        ),
        unit_property!(
            "ConcurrencySoftMax",
            "u",
            |m, u| m[u].slice().concurrency_soft_max,
            0
        ),
        unit_property!(
            "ActivatingConcurrencyMax",
            "u",
            |m, u| m[u].slice().activating_concurrency_max,
            0
        ),
        unit_property!(
            "NCurrentlyActive",
            "u",
            |m, u| slice_get_currently_active(m, u, None, false),
            0
        ),
    ],
);

fn bus_slice_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;
    match name {
        "ConcurrencyHardMax" => bus_set_transient_unsigned(m, u, name, message, flags, |u, v| {
            u.slice_mut().concurrency_hard_max = v
        }),
        "ConcurrencySoftMax" => bus_set_transient_unsigned(m, u, name, message, flags, |u, v| {
            u.slice_mut().concurrency_soft_max = v
        }),
        "ActivatingConcurrencyMax" => {
            bus_set_transient_unsigned(m, u, name, message, flags, |u, v| {
                u.slice_mut().activating_concurrency_max = v
            })
        }
        _ => Ok(false),
    }
}

pub fn bus_slice_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if bus_cgroup_set_property(m, u, name, message, flags)? {
        return Ok(true);
    }
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return bus_slice_set_transient_property(m, u, name, message, flags);
    }
    Ok(false)
}

pub fn bus_slice_commit_properties(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let _ = unit_realize_cgroup(m, u);
    Ok(())
}
