//! Whether the machine runs from battery. Reads sysfs directly, since the library for devices is
//! built on top of this crate.

use crate::errno::{Errno, Result, errno_of};
use crate::fileio::read_virtual_file;
use crate::parse_util::{parse_boolean, safe_atou};
use crate::path_util::{path_extract_directory, path_startswith};
use crate::string_util::{NEWLINE, delete_trailing_chars};

/// The resolved paths of the devices of a class, sorted by path.
fn devices(class: &str) -> Result<Vec<String>> {
    let dir = match std::fs::read_dir(format!("/sys/class/{class}")) {
        Ok(dir) => dir,
        Err(e) => {
            return if errno_of(&e) == Errno::ENOENT {
                Ok(Vec::new())
            } else {
                Err(errno_of(&e))
            };
        }
    };
    let mut l: Vec<String> = dir
        .filter_map(|entry| {
            std::fs::canonicalize(entry.ok()?.path())
                .ok()?
                .into_os_string()
                .into_string()
                .ok()
        })
        .collect();
    l.sort();
    Ok(l)
}

fn sysattr(syspath: &str, name: &str) -> Result<String> {
    let (value, _) = read_virtual_file(&format!("{syspath}/{name}"), None)?;
    let value = String::from_utf8(value).map_err(|_e| Errno::EINVAL)?;
    Ok(delete_trailing_chars(&value, NEWLINE).into())
}

/// As sd_device_get_sysname(), for messages.
fn sysname(syspath: &str) -> String {
    syspath
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .replace('!', "/")
}

/// The closest directory above that is a device.
fn parent(syspath: &str) -> Result<String> {
    let mut path = syspath.to_owned();
    loop {
        path = path_extract_directory(&path)?;
        if path_startswith(&path, "/sys").is_none_or(str::is_empty) {
            return Err(Errno::ENOENT);
        }
        if std::path::Path::new(&path).join("uevent").exists() {
            return Ok(path);
        }
    }
}

/// USB-C ports can be a source or a sink of power, see
/// https://docs.kernel.org/admin-guide/abi-testing.html#abi-file-testing-sysfs-class-typec
fn device_is_power_sink(syspath: &str) -> Result<bool> {
    let parent = parent(syspath)?;
    let (mut found_source, mut found_sink) = (false, false);
    for d in devices("typec")?
        .iter()
        .filter(|d| path_startswith(d, &parent).is_some())
    {
        let name = sysname(d);
        match sysattr(d, "power_role") {
            Ok(val) if val.contains("[source]") => {
                found_source = true;
                crate::log_debug!("{name}: The USB type-C port is in power source mode.");
            }
            Ok(val) if val.contains("[sink]") => {
                found_sink = true;
                crate::log_debug!("{name}: The USB type-C port is in power sink mode.");
            }
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "{name}: Failed to read 'power_role' sysfs attribute, ignoring"
                );
            }
        }
    }
    let name = sysname(syspath);
    if found_sink {
        crate::log_debug!(
            "{name}: The USB type-C device has at least one port in power sink mode."
        );
    } else if !found_source {
        crate::log_debug!(
            "{name}: The USB type-C device has no port in power source mode, assuming the device is in power sink mode."
        );
    } else {
        crate::log_debug!("{name}: All USB type-C ports are in power source mode.");
    }
    Ok(found_sink || !found_source)
}

fn battery_is_discharging(d: &str) -> bool {
    let name = sysname(d);
    match sysattr(d, "scope") {
        Ok(scope) if scope == "Device" => {
            crate::log_debug!("{name}: The power supply is a device battery, ignoring device.");
            return false;
        }
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "{name}: Failed to read 'scope' sysfs attribute, ignoring"
            );
        }
    }
    match sysattr(d, "present").and_then(|v| parse_boolean(&v)) {
        Ok(true) => {}
        Ok(false) => {
            crate::log_debug!("{name}: The battery is not present, ignoring the power supply.");
            return false;
        }
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "{name}: Failed to read 'present' sysfs attribute, assuming the battery is present"
            );
        }
    }
    match sysattr(d, "status") {
        Ok(val) if val == "Discharging" => true,
        Ok(val) => {
            crate::log_debug!(
                "{name}: The battery status is '{val}', assuming the battery is not used as a power source of this machine."
            );
            false
        }
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "{name}: Failed to read 'status' sysfs attribute, assuming the battery is discharging"
            );
            true
        }
    }
}

/// True also if there is neither a power supply that is online nor a battery that is discharging.
pub fn on_ac_power() -> Result<bool> {
    let (mut found_ac_online, mut found_discharging_battery) = (false, false);
    for d in &devices("power_supply")? {
        let name = sysname(d);
        let kind = match sysattr(d, "type") {
            Ok(kind) => kind,
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "{name}: Failed to read 'type' sysfs attribute, ignoring device"
                );
                continue;
            }
        };

        // Ignore USB-C power supply in source mode. See issue #21988.
        if kind == "USB" {
            match device_is_power_sink(d) {
                Ok(true) => {}
                Ok(false) => {
                    crate::log_debug!(
                        "{name}: USB power supply is in source mode, ignoring device."
                    );
                    continue;
                }
                Err(e) => {
                    crate::log_debug_errno!(
                        e,
                        "{name}: Failed to determine the current power role, ignoring device"
                    );
                    continue;
                }
            }
        }

        if kind == "Battery" {
            if battery_is_discharging(d) {
                found_discharging_battery = true;
                crate::log_debug!(
                    "{name}: The power supply is a battery and currently discharging."
                );
            }
            continue;
        }

        match sysattr(d, "online").and_then(|v| safe_atou(&v)) {
            // 1 and 2 are different kinds of being online.
            Ok(online) => {
                found_ac_online |= online > 0;
                let state = if online > 0 { "online" } else { "offline" };
                crate::log_debug!("{name}: The power supply is currently {state}.");
            }
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "{name}: Failed to query 'online' sysfs attribute, ignoring device"
                );
            }
        }
    }

    if found_ac_online {
        crate::log_debug!(
            "Found at least one online non-battery power supply, system is running on AC."
        );
    } else if found_discharging_battery {
        crate::log_debug!(
            "Found at least one discharging battery and no online power sources, assuming system is running from battery."
        );
    } else {
        crate::log_debug!(
            "No power supply reported online and no discharging battery found, assuming system is running on AC."
        );
    }
    Ok(found_ac_online || !found_discharging_battery)
}
