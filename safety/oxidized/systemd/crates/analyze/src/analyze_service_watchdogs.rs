//! `src/analyze/analyze-service-watchdogs.c`

use sd_basic::parse_util::parse_boolean;
use sd_basic::string_util::yes_no;
use sd_basic::{Result, log_error_errno};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_get_property_value, bus_set_property};
use sd_shared::log_error_synthetic;

use crate::analyze::{Args, acquire_bus};

const PROPERTY: &str = "ServiceWatchdogs";

pub fn verb_service_watchdogs(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    match argv.get(1) {
        None => {
            let b = bus_get_property_value(&bus, &BUS_SYSTEMD_MGR, PROPERTY).map_err(|e| {
                log_error_synthetic!(e.errno(), "Failed to get service-watchdog state: {e}")
            })?;
            println!("{}", yes_no(b));
        }
        Some(value) => {
            let b = parse_boolean(value)
                .map_err(|e| log_error_errno!(e, "Failed to parse service-watchdogs argument"))?;
            bus_set_property(&bus, &BUS_SYSTEMD_MGR, PROPERTY, &b).map_err(|e| {
                log_error_synthetic!(e.errno(), "Failed to set service-watchdog state: {e}")
            })?;
        }
    }
    Ok(0)
}
