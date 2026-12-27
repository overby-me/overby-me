//! `src/core/dbus-target.c`

use crate::dbus_util::BusVtable;

pub static BUS_TARGET_VTABLE: BusVtable = BusVtable::new(0, &[]);
