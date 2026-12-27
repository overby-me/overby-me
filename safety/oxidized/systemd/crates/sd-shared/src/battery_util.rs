//! The rest of `src/shared/battery-util.c`: whether a battery is about to be empty.

use sd_basic::battery_util::on_ac_power;
use sd_basic::errno::errno_of;
use sd_basic::log::{LOG_DEBUG, LOG_INFO};
use sd_basic::parse_util::safe_atoi;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full, log_info, log_notice,
    log_warning_errno,
};

const BATTERY_LOW_CAPACITY_LEVEL: i32 = 5;
const POWER_SUPPLIES: &str = "/sys/class/power_supply";

/// An attribute of a power supply, without the newline at its end.
pub fn battery_sysattr(name: &str, attribute: &str) -> Result<String> {
    let value = std::fs::read_to_string(format!("{POWER_SUPPLIES}/{name}/{attribute}"))
        .map_err(|e| errno_of(&e))?;
    Ok(value.trim_end_matches(['\n', '\r']).to_string())
}

/// The batteries that power the machine, not those of a mouse or the like.
pub fn batteries() -> Result<Vec<String>> {
    let dir = match std::fs::read_dir(POWER_SUPPLIES).map_err(|e| errno_of(&e)) {
        Err(Errno::ENOENT) => return Ok(Vec::new()),
        dir => dir?,
    };
    let is =
        |name: &str, attribute, value| battery_sysattr(name, attribute).is_ok_and(|v| v == value);
    let mut names: Vec<String> = dir
        .filter_map(|de| de.ok()?.file_name().into_string().ok())
        .filter(|n| is(n, "type", "Battery") && is(n, "present", "1") && !is(n, "scope", "Device"))
        .collect();
    names.sort();
    Ok(names)
}

pub fn battery_read_capacity_percentage(name: &str) -> Result<i32> {
    let capacity = battery_sysattr(name, "capacity")
        .and_then(|v| safe_atoi(&v))
        .map_err(|e| log_debug_errno!(e, "{name}: Failed to read/parse POWER_SUPPLY_CAPACITY"))?;
    if !(0..=100).contains(&capacity) {
        log_debug!("{name}: Invalid battery capacity: {capacity}");
        return Err(Errno::ERANGE);
    }
    Ok(capacity)
}

/// Whether we run from batteries and all of them are nearly empty. In doubt
/// they are not.
pub fn battery_is_discharging_and_low() -> Result<bool> {
    match on_ac_power() {
        Ok(true) => return Ok(false),
        Ok(false) => {}
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to check if the system is running on AC, assuming it is not"
            );
        }
    }

    let (mut unsure, mut found_low) = (false, false);
    for name in
        batteries().map_err(|e| log_error_errno!(e, "Failed to initialize battery enumerator"))?
    {
        let Ok(level) = battery_read_capacity_percentage(&name) else {
            unsure = true;
            continue;
        };
        if level > BATTERY_LOW_CAPACITY_LEVEL {
            log_full!(
                if found_low { LOG_INFO } else { LOG_DEBUG },
                "{name}: Found battery with capacity above threshold ({level}% > {BATTERY_LOW_CAPACITY_LEVEL}%)."
            );
            return Ok(false);
        }
        log_info!(
            "{name}: Found battery with capacity below threshold ({level}% <= {BATTERY_LOW_CAPACITY_LEVEL}%)."
        );
        found_low = true;
    }

    if unsure {
        log_notice!("Found battery with unreadable state, assuming not in low battery state.");
        return Ok(false);
    }
    Ok(found_low)
}
