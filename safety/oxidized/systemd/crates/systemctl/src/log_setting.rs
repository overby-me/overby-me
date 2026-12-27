//! `src/systemctl/systemctl-log-setting.c`

use sd_basic::unit_name::unit_name_mangle_with_suffix;
use sd_basic::{Errno, Result, log_error, log_error_errno, log_notice};
use sd_bus::Bus;
use sd_bus_shared::verb_log_control::verb_log_control_common;
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::terminal_urlify_man;

use crate::systemctl::Context;
use crate::util::{BusFocus, SYSTEMD1, get_unit_property};

fn give_log_control1_hint(c: &Context) {
    if !c.quiet {
        log_notice!(
            "Hint: the service must declare BusName= and implement the appropriate D-Bus interface.\n      \
             See the {} for details.",
            terminal_urlify_man("org.freedesktop.LogControl1", Some("5"), "")
        );
    }
}

pub fn verb_log_setting(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    verb_log_control_common(&bus, SYSTEMD1, &args[0], args.get(1).map(String::as_str))?;
    Ok(0)
}

fn service_name_to_dbus(c: &Context, bus: &Bus, name: &str) -> Result<String> {
    let bus_name: String =
        get_unit_property(bus, name, "org.freedesktop.systemd1.Service", "BusName").map_err(
            |e| {
                log_error_synthetic!(
                    e.errno(),
                    "Failed to obtain BusName= property of {name}: {e}"
                )
            },
        )?;
    if bus_name.is_empty() {
        log_error!("Unit {name} doesn't declare BusName=.");
        give_log_control1_hint(c);
        return Err(Errno::ENOLINK);
    }
    Ok(bus_name)
}

pub fn verb_service_log_setting(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Full)?;
    let unit = unit_name_mangle_with_suffix(&args[1], Some(&args[0]), c.mangle_flags(), ".service")
        .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?;
    let dbus_name = service_name_to_dbus(c, &bus, &unit)?;

    let r = verb_log_control_common(&bus, &dbus_name, &args[0], args.get(2).map(String::as_str));
    if r == Err(Errno::EBADR) {
        give_log_control1_hint(c);
    }
    r.map(|()| 0)
}
