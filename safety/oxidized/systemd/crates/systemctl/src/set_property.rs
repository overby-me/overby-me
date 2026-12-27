//! `src/systemctl/systemctl-set-property.c`

use sd_basic::unit_name::unit_name_to_type;
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::bus_append_unit_property_assignment_many;
use sd_bus_shared::bus_util::bus_log_create_error;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::{BusFocus, expand_unit_names, ret_gather};

fn set_property_one(c: &Context, bus: &Bus, name: &str, properties: &[String]) -> Result {
    let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "SetUnitProperties")
        .map_err(bus_log_create_error)?;
    let t = unit_name_to_type(name)
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Invalid unit type: {name}"))?;

    m.append_args(&(name, c.runtime))
        .map_err(bus_log_create_error)?;
    m.open_container(b'a', "(sv)")
        .map_err(bus_log_create_error)?;
    bus_append_unit_property_assignment_many(&mut m, t, properties)?;
    m.close_container().map_err(bus_log_create_error)?;

    bus.call(m, 0).map(drop).map_err(|e| {
        log_error_synthetic!(e.errno(), "Failed to set unit properties on {name}: {e}")
    })
}

pub fn verb_set_property(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let (names, _) = expand_unit_names(c, &bus, &args[1..2], None)
        .map_err(|e| log_error_errno!(e, "Failed to expand '{}' into names", args[1]))?;
    let mut r = Ok(());
    for name in &names {
        ret_gather(&mut r, set_property_one(c, &bus, name, &args[2..]));
    }
    r.map(|()| 0)
}
