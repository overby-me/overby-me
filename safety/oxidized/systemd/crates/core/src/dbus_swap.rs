//! `src/core/dbus-swap.c`

use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
};
use sd_bus::{BusResult, Message};

use crate::cgroup::unit_realize_cgroup;
use crate::dbus_cgroup::bus_cgroup_set_property;
use crate::dbus_execute::bus_property_get_exec_command;
use crate::dbus_util::{BusVtable, unit_property};
use crate::manager::Manager;
use crate::swap::{SwapExecCommand, swap_get_options, swap_get_priority};
use crate::unit::{UnitIdx, UnitWriteFlags};

pub static BUS_SWAP_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!("What", "s", |m, u| m[u].swap().what, EMITS_CHANGE),
        unit_property!(
            "Priority",
            "i",
            |m, u| swap_get_priority(m[u].swap()),
            EMITS_CHANGE
        ),
        unit_property!(
            "Options",
            "s",
            |m, u| swap_get_options(m[u].swap()),
            EMITS_CHANGE
        ),
        unit_property!("TimeoutUSec", "t", |m, u| m[u].swap().timeout_usec, CONST),
        unit_property!(
            "ControlPID",
            "u",
            |m, u| m[u].swap().control_pid.pid as u32,
            EMITS_CHANGE
        ),
        unit_property!(
            "Result",
            "s",
            |m, u| m[u].swap().result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "UID",
            "u",
            |m, u| m[u].ref_uid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        unit_property!(
            "GID",
            "u",
            |m, u| m[u].ref_gid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        unit_property!(
            "ExecActivate",
            "a(sasbttttuii)",
            |m, u, reply| bus_property_get_exec_command(
                reply,
                &m[u].swap().exec_command[SwapExecCommand::Activate as usize]
            ),
            EMITS_INVALIDATION
        ),
        unit_property!(
            "ExecDeactivate",
            "a(sasbttttuii)",
            |m, u, reply| bus_property_get_exec_command(
                reply,
                &m[u].swap().exec_command[SwapExecCommand::Deactivate as usize]
            ),
            EMITS_INVALIDATION
        ),
    ],
);

pub fn bus_swap_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    bus_cgroup_set_property(m, u, name, message, flags)
}

pub fn bus_swap_commit_properties(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let _ = unit_realize_cgroup(m, u);
    Ok(())
}
