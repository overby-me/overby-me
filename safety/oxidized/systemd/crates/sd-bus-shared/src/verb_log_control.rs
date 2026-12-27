//! `src/shared/verb-log-control.c`: the verbs that show or set the log level and target of a service.

use sd_basic::log::log_level_from_string;
use sd_basic::{Errno, Result};
use sd_bus::Bus;
use sd_shared::log_error_synthetic;

use crate::bus_locator::{BusLocator, bus_get_property_value, bus_set_property};

/// `verb` ends in "log-level" or "log-target".
pub fn verb_log_control_common(
    bus: &Bus,
    destination: &str,
    verb: &str,
    value: Option<&str>,
) -> Result {
    let bloc = BusLocator {
        destination,
        path: "/org/freedesktop/LogControl1",
        interface: "org.freedesktop.LogControl1",
    };
    let (property, what) = if verb.ends_with("log-level") {
        ("LogLevel", "level")
    } else {
        ("LogTarget", "target")
    };

    let Some(value) = value else {
        let t = bus_get_property_value::<String>(bus, &bloc, property).map_err(|e| {
            log_error_synthetic!(e.errno(), "Failed to get log {what} of {destination}: {e}")
        })?;
        println!("{t}");
        return Ok(());
    };

    if what == "level" && log_level_from_string(value).is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "\"{value}\" is not a valid log level."
        ));
    }
    bus_set_property(bus, &bloc, property, &value).map_err(|e| {
        log_error_synthetic!(
            e.errno(),
            "Failed to set log {what} of {destination} to {value}: {e}"
        )
    })
}
