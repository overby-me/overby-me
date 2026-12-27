//! `src/core/dbus-automount.c`

use sd_basic::unit_def::UnitLoadState;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
};
use sd_bus::{BusResult, Message};

use crate::dbus_util::{
    BusVtable, bus_set_transient_mode_t, bus_set_transient_path, bus_set_transient_string,
    bus_set_transient_usec_fix_0, unit_property,
};
use crate::manager::Manager;
use crate::unit::{UnitIdx, UnitWriteFlags};

pub static BUS_AUTOMOUNT_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!("Where", "s", |m, u| m[u].automount().mount_where, CONST),
        unit_property!(
            "ExtraOptions",
            "s",
            |m, u| m[u].automount().extra_options,
            CONST
        ),
        unit_property!(
            "DirectoryMode",
            "u",
            |m, u| m[u].automount().directory_mode,
            CONST
        ),
        unit_property!(
            "Result",
            "s",
            |m, u| m[u].automount().result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "TimeoutIdleUSec",
            "t",
            |m, u| m[u].automount().timeout_idle_usec,
            CONST
        ),
    ],
);

fn bus_automount_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;
    match name {
        "Where" => bus_set_transient_path(m, u, name, message, flags, |u, v| {
            u.automount_mut().mount_where = v
        }),
        "ExtraOptions" => bus_set_transient_string(m, u, name, message, flags, |u, v| {
            u.automount_mut().extra_options = v
        }),
        "TimeoutIdleUSec" => bus_set_transient_usec_fix_0(m, u, name, message, flags, |u, v| {
            u.automount_mut().timeout_idle_usec = v
        }),
        "DirectoryMode" => bus_set_transient_mode_t(m, u, name, message, flags, |u, v| {
            u.automount_mut().directory_mode = v
        }),
        _ => Ok(false),
    }
}

pub fn bus_automount_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return bus_automount_set_transient_property(m, u, name, message, flags);
    }
    Ok(false)
}
