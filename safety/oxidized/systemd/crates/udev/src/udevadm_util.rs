//! `src/udev/udevadm-util.c`

use std::os::fd::{AsFd, AsRawFd};
use std::rc::Rc;

use sd_basic::conf_files::{ConfFile, ConfFilesFlags, conf_file_new, conf_files_list_strv_full};
use sd_basic::constants::conf_paths;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::inotify_util::{inotify_add_watch, inotify_init1};
use sd_basic::io_util::flush_fd;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::path_util::{
    empty_to_root, filename_is_valid, is_path, path_join, path_startswith, skip_leading_slash,
};
use sd_basic::time::Usec;
use sd_basic::unit_def::{UnitType, unit_dbus_path_from_name};
use sd_basic::unit_name::{
    UnitNameFlags, unit_name_is_valid, unit_name_to_path, unit_name_to_type,
};
use sd_basic::{
    Errno, Result, log_debug_errno, log_debug_errno_field, log_error_errno, log_error_errno_field,
    log_full_errno, log_warning_errno_field,
};
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_bus::{Bus, BusResult, Decode, Variant};
use sd_device::{Device, DeviceAction, DeviceEnumerator, MatchInitializedType};
use sd_event::{EventLoop, SourceId};
use sd_shared::log_error_synthetic;
use sd_varlink::varlink_util::varlink_call_and_log;
use systemd_udev::udev_def::ResolveNameTiming;
use systemd_udev::udev_varlink::udev_varlink_connect;

/// A property of a unit of the service manager. `interface` is the last part of the name.
pub fn unit_get_property<T>(
    bus: &Bus,
    unit_name: &str,
    interface: &str,
    member: &str,
) -> BusResult<T>
where
    T: for<'a> Decode<'a>,
{
    let reply = bus.get_property(
        Some("org.freedesktop.systemd1"),
        &unit_dbus_path_from_name(unit_name),
        Some(&format!("org.freedesktop.systemd1.{interface}")),
        member,
    )?;
    Ok(reply.read::<Variant<T>>()?.0)
}

fn find_device_from_unit(unit_name: &str) -> Result<Device> {
    if !unit_name_is_valid(unit_name, UnitNameFlags::PLAIN)
        || unit_name_to_type(unit_name) != Some(UnitType::Device)
    {
        return Err(Errno::EINVAL);
    }

    let bus = match bus_connect_system_systemd() {
        Ok(bus) => bus,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to open connection to systemd, using unit name as syspath"
            );
            let path = unit_name_to_path(unit_name).map_err(|e| {
                log_debug_errno!(e, "Failed to convert \"{unit_name}\" to a device path")
            })?;
            return Device::new_from_path(&path);
        }
    };

    let r = unit_get_property::<String>(&bus, unit_name, "Device", "SysFSPath")
        .map_err(|e| {
            log_debug_errno_field!(
                e,
                "Failed to get SysFSPath= dbus property for {unit_name}: {}",
                e.bus_error_message()
            );
            e.errno()
        })
        .and_then(|syspath| Device::new_from_syspath(&syspath));
    bus.flush_close();
    r
}

/// By device ID, path, path below `prefix`, or the name of a device unit.
pub fn find_device(id: &str, prefix: Option<&str>) -> Result<Device> {
    if let Ok(device) = Device::new_from_device_id(id).or_else(|_| Device::new_from_path(id)) {
        return Ok(device);
    }
    if let Some(prefix) = prefix
        && path_startswith(id, prefix).is_none()
        && let Ok(device) = Device::new_from_path(&path_join(&[prefix, id]))
    {
        return Ok(device);
    }
    // A path cannot be the name of a unit.
    if is_path(id) {
        return Err(Errno::ENODEV);
    }
    find_device_from_unit(id)
}

pub fn find_device_with_action(id: &str, action: DeviceAction) -> Result<Device> {
    let dev = find_device(id, Some("/sys"))?;
    // Only for the side effect: this reads the uevent file. ENOENT just means that there is no type.
    match dev.devtype() {
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }
    dev.set_action(action)?;
    Ok(dev)
}

/// None if the choices were asked for, as in the next function.
pub fn parse_device_action(s: &str) -> Result<Option<DeviceAction>> {
    if s == "help" {
        DeviceAction::ALL.iter().for_each(|a| println!("{a}"));
        return Ok(None);
    }
    match DeviceAction::from_string(s) {
        None => Err(log_error_errno_field!(
            Errno::EINVAL,
            "Invalid action '{s}'."
        )),
        action => Ok(action),
    }
}

pub fn parse_resolve_name_timing(s: &str) -> Result<Option<ResolveNameTiming>> {
    if s == "help" {
        ResolveNameTiming::ALL.iter().for_each(|t| println!("{t}"));
        return Ok(None);
    }
    match ResolveNameTiming::from_string(s) {
        None => Err(log_error_errno_field!(
            Errno::EINVAL,
            "--resolve-names= must be 'early', 'late', or 'never'."
        )),
        timing => Ok(timing),
    }
}

fn parse_key_value_argument(s: &str, require_value: bool) -> Result<(String, Option<String>)> {
    let [key, value] = extract_many_words(
        &mut Some(s),
        Some("="),
        ExtractFlags::DONT_COALESCE_SEPARATORS,
    )
    .map_err(|e| log_error_errno!(e, "Failed to parse key/value pair {s}"))?;
    if require_value && value.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Missing '=' in key/value pair {s}."
        ));
    }
    match key {
        Some(key) if filename_is_valid(&key) => Ok((key, value)),
        key => {
            let key = key.as_deref().unwrap_or("(null)");
            Err(log_error_synthetic!(
                Errno::EINVAL,
                "{key} is not a valid key name"
            ))
        }
    }
}

/// The options of info and trigger that say which devices to look for.
#[derive(Default)]
pub struct Matches {
    pub attr: Vec<String>,
    pub attr_nomatch: Vec<String>,
    pub name: Vec<String>,
    pub parent: Vec<String>,
    pub property: Vec<String>,
    /// Whether all of the properties have to match, not just one.
    pub property_required: bool,
    pub subsystem: Vec<String>,
    pub subsystem_nomatch: Vec<String>,
    pub sysname: Vec<String>,
    pub tag: Vec<String>,
    pub initialized: Option<MatchInitializedType>,
}

pub fn add_match_parent(e: &mut DeviceEnumerator, s: &str, prefix: Option<&str>) -> Result {
    let dev = find_device(s, prefix)
        .map_err(|e| log_error_errno!(e, "Failed to open the device '{s}'"))?;
    e.add_match_parent_incremental(&dev);
    Ok(())
}

pub fn setup_matches(e: &mut DeviceEnumerator, m: &Matches) -> Result {
    for (parents, prefix) in [(&m.name, "/dev"), (&m.parent, "/sys")] {
        parents
            .iter()
            .try_for_each(|s| add_match_parent(e, s, Some(prefix)))?;
    }
    for (subsystems, match_) in [(&m.subsystem, true), (&m.subsystem_nomatch, false)] {
        for s in subsystems {
            e.add_match_subsystem(s, match_);
        }
    }
    for (attrs, match_) in [(&m.attr, true), (&m.attr_nomatch, false)] {
        for a in attrs {
            let (k, v) = parse_key_value_argument(a, false)?;
            e.add_match_sysattr(&k, v.as_deref(), match_);
        }
    }
    for p in &m.property {
        let (k, v) = parse_key_value_argument(p, true)?;
        if m.property_required {
            e.add_match_property_required(&k, v.as_deref());
        } else {
            e.add_match_property(&k, v.as_deref());
        }
    }
    for t in &m.tag {
        e.add_match_tag(t);
    }
    for s in &m.sysname {
        e.add_match_sysname(s);
    }
    if let Some(t) = m.initialized {
        e.add_match_is_initialized(t);
    }
    Ok(())
}

/// Returns whether udevd replied. That it does not run can be ignored.
pub fn udev_ping(timeout_usec: Usec, ignore_connection_failure: bool) -> Result<bool> {
    let mut link = match udev_varlink_connect(timeout_usec) {
        Ok(link) => link,
        Err(e) => {
            let ignore =
                ignore_connection_failure && (errno_is_disconnect(e) || e == Errno::ENOENT);
            log_full_errno!(
                if ignore { LOG_DEBUG } else { LOG_ERR },
                e,
                "Failed to connect to udev via varlink{}",
                if ignore { ", ignoring" } else { "" }
            );
            return if ignore { Ok(false) } else { Err(e) };
        }
    };
    varlink_call_and_log(&mut link, "io.systemd.service.Ping", ())?;
    Ok(true)
}

/// Returns whether that was the name of a file which is there, even if only to mask others.
fn search_rules_file_in_conf_dirs(
    s: &str,
    root: Option<&str>,
    files: &mut Vec<ConfFile>,
) -> Result<bool> {
    if s.is_empty() || is_path(s) {
        return Ok(false);
    }
    let s = if s.ends_with(".rules") {
        s.to_owned()
    } else {
        format!("{s}.rules")
    };
    if !filename_is_valid(&s) {
        return Ok(false);
    }

    for p in conf_paths("udev/rules.d") {
        let path = path_join(&[&p, &s]);
        match conf_file_new(
            &path,
            root,
            ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED,
        ) {
            Ok(c) => {
                files.push(c);
                return Ok(true);
            }
            Err(Errno::ERFKILL) => {
                log_mask(root, &path);
                return Ok(true);
            }
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_chase_error(e, root, &path)),
        }
    }
    Ok(false)
}

fn log_mask(root: Option<&str>, path: &str) {
    log_warning_errno_field!(
        Errno::ERFKILL,
        "File '{}{}' is a mask, ignoring.",
        empty_to_root(root),
        skip_leading_slash(path)
    );
}

fn log_chase_error(e: Errno, root: Option<&str>, path: &str) -> Errno {
    log_error_errno!(
        e,
        "Failed to chase '{}{}'",
        empty_to_root(root),
        skip_leading_slash(path)
    )
}

fn search_rules_file(s: &str, root: Option<&str>, files: &mut Vec<ConfFile>) -> Result {
    if search_rules_file_in_conf_dirs(s, root, files)? {
        return Ok(());
    }

    match conf_file_new(
        s,
        root,
        ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED,
    ) {
        Ok(c) => {
            files.push(c);
            Ok(())
        }
        Err(Errno::ERFKILL) => {
            log_mask(root, s);
            Ok(())
        }
        Err(Errno::EISDIR) => {
            let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::WARN;
            files.extend(
                conf_files_list_strv_full(Some(".rules"), root, flags, &[s]).map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to enumerate rules files in '{}{}'",
                        empty_to_root(root),
                        skip_leading_slash(s)
                    )
                })?,
            );
            Ok(())
        }
        Err(e) => Err(log_chase_error(e, root, s)),
    }
}

/// The rules files that the arguments name, or all there are without any.
pub fn search_rules_files(a: &[String], root: Option<&str>) -> Result<Vec<ConfFile>> {
    if a.is_empty() {
        let files = conf_files_list_strv_full(
            Some(".rules"),
            root,
            ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN,
            &conf_paths("udev/rules.d"),
        )
        .map_err(|e| log_error_errno!(e, "Failed to enumerate rules files"))?;
        return match root {
            Some(root) if files.is_empty() => Err(log_error_synthetic!(
                Errno::ENOENT,
                "No rules files found in '{root}'."
            )),
            _ => Ok(files),
        };
    }

    let mut files = Vec::new();
    a.iter()
        .try_for_each(|s| search_rules_file(s, root, &mut files))?;
    Ok(files)
}

/// `sd_event_add_inotify()`, for handlers that do not care what happened to `path`.
pub fn event_add_inotify<M: 'static>(
    event: &mut EventLoop<M>,
    path: &str,
    mask: u32,
    handler: impl Fn(&mut M) -> Result + 'static,
) -> Result<SourceId> {
    let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?;
    inotify_add_watch(fd.as_fd(), path, mask)?;
    event.add_io(
        fd.as_raw_fd(),
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, _| {
            flush_fd(fd.as_fd())?;
            handler(m)
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_value_arguments() {
        let ok = |s, k: &str, v: Option<&str>| {
            assert_eq!(
                parse_key_value_argument(s, false),
                Ok((k.to_owned(), v.map(str::to_owned))),
                "{s}"
            );
        };
        ok("KEY=value", "KEY", Some("value"));
        ok("KEY", "KEY", None);
        ok("KEY=", "KEY", Some(""));
        // Upstream drops the rest without a word.
        ok("KEY=a=b", "KEY", Some("a"));

        for s in ["", "=", "=value", "a/b=c", "..=c"] {
            assert_eq!(
                parse_key_value_argument(s, false),
                Err(Errno::EINVAL),
                "{s}"
            );
        }
        assert_eq!(parse_key_value_argument("KEY", true), Err(Errno::EINVAL));
    }

    #[test]
    fn devices_have_many_names() {
        for (id, prefix) in [
            ("/dev/null", None),
            ("null", Some("/dev")),
            ("/dev/null", Some("/dev/")),
            ("c1:3", None),
            ("+mem:null", None),
            ("/sys/class/mem/null", None),
            ("class/mem/null", Some("/sys")),
        ] {
            let device = find_device(id, prefix);
            // There is no sysfs where this is built.
            if !std::fs::exists("/sys/class/mem/null").unwrap_or(false) {
                return;
            }
            assert_eq!(
                device.map(|d| d.devpath()),
                Ok("/devices/virtual/mem/null".to_owned()),
                "{id}"
            );
        }
        assert_eq!(
            find_device("/dev/nonexistent", None).err(),
            Some(Errno::ENODEV)
        );
        assert_eq!(
            find_device("nonexistent", Some("/dev")).err(),
            Some(Errno::EINVAL)
        );
        assert_eq!(
            find_device("nonexistent.service", None).err(),
            Some(Errno::EINVAL)
        );
    }
}
