//! `src/sleep/battery-capacity.c`: how long the batteries last, going by how fast they were discharged before.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;

use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, WriteStringFileFlags, read_line, write_string_file};
use sd_basic::id128::{Id128, id128_get_product, sd_id128_get_machine};
use sd_basic::log::LOG_DEBUG;
use sd_basic::parse_util::{safe_atoi, safe_atou64};
use sd_basic::siphash24::Siphash;
use sd_basic::time::{
    USEC_PER_HOUR, USEC_PER_MINUTE, USEC_PER_SEC, Usec, format_timespan, usec_add,
    usec_sub_unsigned,
};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_warning_errno};
use sd_shared::battery_util::{batteries, battery_read_capacity_percentage, battery_sysattr};
use sd_shared::log_full_synthetic;

/// Lines with the hash of a battery and its discharge rate in percent per hour
const DISCHARGE_RATE_FILEPATH: &str =
    "/var/lib/systemd/sleep/battery_discharge_percentage_rate_per_hour";

const BATTERY_DISCHARGE_RATE_HASH_KEY: [u8; 16] = [
    0x5f, 0x9a, 0x20, 0x18, 0x38, 0x76, 0x46, 0x07, 0x8d, 0x36, 0x58, 0x0b, 0xbb, 0xc4, 0xe0, 0x63,
];

/// Percentages by the names of the batteries
pub type Capacities = HashMap<String, i32>;

fn siphash24_compress_device_sysattr(name: &str, attr: &str, state: &mut Siphash) {
    match battery_sysattr(name, attr) {
        Ok(x) => state.compress_string(&x),
        Err(e) => {
            log_debug_errno!(e, "{name}: Failed to read '{attr}' attribute");
        }
    }
}

fn siphash24_compress_id128(id: Result<Id128>, name: &str, state: &mut Siphash) {
    match id {
        Ok(id) => state.compress(id.bytes),
        Err(e) => {
            log_debug_errno!(e, "Failed to get {name} ID");
        }
    }
}

/// Another battery, or the same one in another machine, is discharged at another rate.
fn system_battery_identifier_hash(name: &str) -> u64 {
    let mut state = Siphash::new(&BATTERY_DISCHARGE_RATE_HASH_KEY);
    for attr in ["manufacturer", "model_name", "serial_number"] {
        siphash24_compress_device_sysattr(name, attr, &mut state);
    }
    siphash24_compress_id128(sd_id128_get_machine(), "machine", &mut state);
    siphash24_compress_id128(id128_get_product(), "product", &mut state);
    state.finalize()
}

fn battery_discharge_rate_is_valid(battery_discharge_rate: i32) -> bool {
    (1..200).contains(&battery_discharge_rate)
}

/// The rate in the lines of the file, `ENOENT` if there is none for the battery.
fn parse_discharge_rate(mut f: impl std::io::BufRead, current_hash_id: u64) -> Result<i32> {
    while let Some(line) = read_line(&mut f, LONG_LINE_MAX).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to read discharge rate from {DISCHARGE_RATE_FILEPATH}"
        )
    })? {
        let mut words = line.split_whitespace();
        let (Some(hash_id), Some(discharge_rate)) = (words.next(), words.next()) else {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Invalid number of items fetched from {DISCHARGE_RATE_FILEPATH}."
            ));
        };
        let hash_id = safe_atou64(hash_id).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to parse hash ID read from {DISCHARGE_RATE_FILEPATH}"
            )
        })?;
        if hash_id != current_hash_id {
            continue;
        }
        let discharge_rate = safe_atoi(discharge_rate).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to parse discharge rate read from {DISCHARGE_RATE_FILEPATH}"
            )
        })?;
        if !battery_discharge_rate_is_valid(discharge_rate) {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::ERANGE,
                "Invalid battery discharge percentage rate per hour read from {DISCHARGE_RATE_FILEPATH}."
            ));
        }
        return Ok(discharge_rate);
    }
    Err(Errno::ENOENT)
}

fn get_battery_discharge_rate(name: &str) -> Result<i32> {
    let f = File::open(DISCHARGE_RATE_FILEPATH).map_err(|e| {
        log_debug_errno!(
            errno_of(&e),
            "Failed to read discharge rate from {DISCHARGE_RATE_FILEPATH}"
        )
    })?;
    parse_discharge_rate(BufReader::new(f), system_battery_identifier_hash(name))
}

/// `trunc` is for the first battery, the others go into lines behind it.
fn put_battery_discharge_rate(rate: i32, system_hash_id: u64, trunc: bool) -> Result {
    if !battery_discharge_rate_is_valid(rate) {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ERANGE,
            "Invalid battery discharge rate {rate}% per hour."
        ));
    }
    let mut flags = WriteStringFileFlags::CREATE | WriteStringFileFlags::MKDIR_0755;
    if trunc {
        flags |= WriteStringFileFlags::TRUNCATE;
    }
    write_string_file(
        DISCHARGE_RATE_FILEPATH,
        &format!("{system_hash_id} {rate}"),
        flags,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to update {DISCHARGE_RATE_FILEPATH}"))?;
    log_debug!(
        "Estimated discharge rate {rate}% per hour successfully saved to {DISCHARGE_RATE_FILEPATH}"
    );
    Ok(())
}

fn enumerate() -> Result<Vec<String>> {
    batteries().map_err(|e| log_debug_errno!(e, "Failed to initialize battery enumerator"))
}

/// How full the batteries are, those left out that do not tell.
pub fn fetch_batteries_capacity_by_name() -> Result<Capacities> {
    let capacity = |name: String| {
        battery_read_capacity_percentage(&name)
            .ok()
            .map(|c| (name, c))
    };
    Ok(enumerate()?.into_iter().filter_map(capacity).collect())
}

pub fn estimate_battery_discharge_rate_per_hour(
    last_capacity: &Capacities,
    current_capacity: &Capacities,
    before_timestamp: Usec,
    after_timestamp: Usec,
) -> Result {
    let mut trunc = true;
    let elapsed = after_timestamp - before_timestamp;
    for name in enumerate()? {
        let (Some(last), Some(current)) = (last_capacity.get(&name), current_capacity.get(&name))
        else {
            continue;
        };
        if current >= last {
            log_debug!("{name}: Battery was not discharged during suspension");
            continue;
        }
        let discharged = last - current;
        log_debug!(
            "{name}: {discharged}% was discharged in {}. Estimating discharge rate...",
            format_timespan(elapsed, USEC_PER_SEC)
        );
        let rate = i32::try_from(discharged as u64 * USEC_PER_HOUR / elapsed).unwrap_or(i32::MAX);
        match put_battery_discharge_rate(rate, system_battery_identifier_hash(&name), trunc) {
            Ok(()) => trunc = false,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "{name}: Failed to update battery discharge rate, ignoring"
                );
            }
        }
    }
    Ok(())
}

/// How long all batteries together last, less half an hour. `ENOENT` if that is not known.
pub fn get_total_suspend_interval(last_capacity: &Capacities) -> Result<Usec> {
    let mut total_suspend_interval = 0;
    for name in enumerate()? {
        let Some(&capacity) = last_capacity.get(&name).filter(|c| **c > 0) else {
            continue;
        };
        let rate = match get_battery_discharge_rate(&name) {
            Ok(rate) => rate,
            Err(e) => {
                log_debug_errno!(e, "{name}: Failed to get discharge rate, ignoring");
                continue;
            }
        };
        if capacity * 2 <= rate {
            log_debug!(
                "{name}: Current battery capacity percentage too low compared to discharge rate"
            );
            continue;
        }
        let suspend_interval = capacity as u64 * USEC_PER_HOUR / rate as u64;
        total_suspend_interval = usec_add(total_suspend_interval, suspend_interval);
    }
    match usec_sub_unsigned(total_suspend_interval, 30 * USEC_PER_MINUTE) {
        0 => Err(Errno::ENOENT),
        interval => Ok(interval),
    }
}

/// Whether there are batteries, and all of them wake up the system before they are empty (ACPI `_BTP`).
pub fn battery_trip_point_alarm_exists() -> Result<bool> {
    let batteries = enumerate()?;
    for name in &batteries {
        let has_alarm = battery_sysattr(name, "alarm")
            .and_then(|v| safe_atoi(&v))
            .map_err(|e| log_debug_errno!(e, "{name}: Failed to read battery alarm attribute"))?;
        if has_alarm <= 0 {
            return Ok(false);
        }
    }
    Ok(!batteries.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-battery-capacity.c, which takes the batteries of the machine as they are.
    #[test]
    fn fetch_batteries_capacity_by_name() {
        let capacity = super::fetch_batteries_capacity_by_name().unwrap();
        assert!(capacity.values().all(|c| (0..=100).contains(c)));
        assert!(matches!(
            get_total_suspend_interval(&capacity),
            Ok(_) | Err(Errno::ENOENT)
        ));
    }

    #[test]
    fn discharge_rates() {
        let rate = |text: &str, hash| parse_discharge_rate(text.as_bytes(), hash);
        assert_eq!(rate("1 5\n18446744073709551615 7\n", u64::MAX), Ok(7));
        assert_eq!(rate("1 5\n2 7\n", 3), Err(Errno::ENOENT));
        assert_eq!(rate("", 3), Err(Errno::ENOENT));
        assert_eq!(rate("3 200\n", 3), Err(Errno::ERANGE));
        assert_eq!(rate("3 0\n", 3), Err(Errno::ERANGE));
        assert_eq!(rate("3\n", 3), Err(Errno::EINVAL));
        assert_eq!(rate("x 3\n", 3), Err(Errno::EINVAL));
    }
}
