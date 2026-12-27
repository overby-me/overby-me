//! `src/core/dbus-device.c`

use sd_bus::bus_objects::SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE;

use crate::dbus_util::{BusVtable, unit_property};

pub static BUS_DEVICE_VTABLE: BusVtable = BusVtable::new(
    0,
    &[unit_property!(
        "SysFSPath",
        "s",
        |m, u| m[u].device().sysfs,
        SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE
    )],
);
