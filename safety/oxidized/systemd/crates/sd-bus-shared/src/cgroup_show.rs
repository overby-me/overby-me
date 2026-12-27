//! `src/shared/cgroup-show.c`: what sd-basic has of it, and the parts that ask the service manager.

use sd_basic::cgroup_show::{self as basic, CGroupShowFlags};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::unit_name::unit_name_to_type;
use sd_basic::{Errno, Result};
use sd_bus::{Bus, RuntimeScope};
use sd_shared::log_error_synthetic;
use sd_shared::output_mode::OutputFlags;

pub use sd_basic::cgroup_show::{show_cgroup, show_cgroup_and_extra};

use crate::bus_locator::{BUS_SYSTEMD_MGR, BusLocator, bus_get_property_value};
use crate::bus_util::{BusTransport, bus_connect_transport_systemd, bus_log_connect_error};

/// The flags have the same values, those that are about logs are ignored.
pub fn cgroup_show_flags(flags: OutputFlags) -> CGroupShowFlags {
    CGroupShowFlags::from_bits_truncate(flags.bits())
}

pub fn show_cgroup_get_unit_path_and_warn(bus: &Bus, unit: &str) -> Result<String> {
    let interface = unit_name_to_type(unit)
        .ok_or(Errno::EINVAL)?
        .dbus_interface();
    let locator = BusLocator {
        path: &unit_dbus_path_from_name(unit),
        interface,
        ..BUS_SYSTEMD_MGR
    };
    bus_get_property_value(bus, &locator, "ControlGroup").map_err(|e| {
        log_error_synthetic!(e.errno(), "Failed to query unit control group path: {e}")
    })
}

/// The control group of a container or of the host, and in there `prefix` if there is one.
pub fn show_cgroup_get_path_and_warn(
    machine: Option<&str>,
    prefix: Option<&str>,
) -> Result<String> {
    basic::show_cgroup_get_path_and_warn(machine, prefix, |unit| {
        let (transport, scope) = (BusTransport::Local, RuntimeScope::System);
        let bus = bus_connect_transport_systemd(transport, None, scope)
            .map_err(|e| bus_log_connect_error(e, transport, scope))?;
        show_cgroup_get_unit_path_and_warn(&bus, unit)
    })
}
