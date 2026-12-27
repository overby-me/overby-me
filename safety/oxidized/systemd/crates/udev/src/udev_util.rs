//! What `src/shared/udev-util.c` has beyond the part that is in sd-device.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigTableItem, config_item_table_lookup, config_parse_log_level,
    config_parse_noop, config_parse_standard_file_with_dropins,
};
use sd_basic::errno::errno_is_device_absent;
use sd_basic::log::{LogContext, log_context_enabled, log_set_max_level};
use sd_basic::path_util::path_equal;
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::{Errno, Result, log_error_errno};
use sd_device::{Device, DeviceAction, DeviceMonitor, log_device_error_errno};
use sd_event::{EventLoop, HasEventLoop, SourceId};
use sd_shared::event_util::{HasExit, event_exit, event_loop};

/// Reads udev.conf and its drop-ins.
pub fn udev_parse_config_full<T>(config_table: &[ConfigTableItem<T>], userdata: &mut T) -> Result {
    match config_parse_standard_file_with_dropins(
        "udev/udev.conf",
        None,
        &config_item_table_lookup(config_table),
        ConfigParseFlags::WARN,
        userdata,
    ) {
        Err(Errno::ENOENT) => Ok(()),
        r => r.map(drop),
    }
}

/// Takes over the log level from udev.conf.
pub fn udev_parse_config() -> Result {
    let ignored = |lvalue| ConfigTableItem {
        section: None,
        lvalue,
        parse: config_parse_noop,
        ltype: 0,
    };
    let mut log_val = -1;
    udev_parse_config_full(
        &[
            ConfigTableItem {
                parse: config_parse_log_level,
                ..ignored("udev_log")
            },
            ignored("children_max"),
            ignored("exec_delay"),
            ignored("event_timeout"),
            ignored("resolve_names"),
            ignored("timeout_signal"),
        ],
        &mut log_val,
    )?;
    if log_val >= 0 {
        log_set_max_level(log_val);
    }
    Ok(())
}

/// `sd_device_monitor_attach_event()` and `sd_device_monitor_start()`. The monitor lives as long as the source.
pub fn device_monitor_start<M: 'static>(
    event: &mut EventLoop<M>,
    mut monitor: DeviceMonitor,
    handler: impl Fn(&mut M, &Device) -> Result + 'static,
) -> Result<SourceId> {
    monitor.start()?;
    let fd = monitor.fd().as_raw_fd();
    let monitor = RefCell::new(monitor);
    let source = event.add_io(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, _| {
            let received = monitor.borrow_mut().receive();
            let Ok(Some(device)) = received else {
                return Ok(());
            };
            let _context =
                log_context_enabled().then(|| LogContext::push(device.make_log_fields()));
            handler(m, &device)
        }),
    )?;
    event.set_description(source, "sd-device-monitor");
    Ok(source)
}

/// `sd_event_add_time_relative()` without a handler: the loop ends with `ETIMEDOUT`.
pub fn event_add_timeout<M: HasExit>(
    m: &mut M,
    clock: libc::clockid_t,
    usec: Usec,
) -> Result<SourceId> {
    m.event_loop().add_time_relative(
        clock,
        usec,
        0,
        Rc::new(|m: &mut M, _, _| {
            event_exit(m, -(Errno::ETIMEDOUT as i32));
            Ok(())
        }),
    )
}

/// `sd_event_loop()`, where a negative exit code is an error.
pub fn event_loop_errno<M: HasExit>(m: &mut M) -> Result<i32> {
    match event_loop(m)? {
        code @ ..0 => Err(Errno::from_raw(-code)),
        code => Ok(code),
    }
}

struct DeviceMonitorData {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    sysname: Option<String>,
    devlink: Option<String>,
    device: Option<Device>,
}

impl HasEventLoop for DeviceMonitorData {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for DeviceMonitorData {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

fn device_monitor_handler(data: &mut DeviceMonitorData, device: &Device) -> Result {
    // This may be about an earlier device of the same name, as the kernel recycles names and udevd lags behind. If it
    // is about the one we wait for, there is still the timeout. Every other event says that the device exists and is in
    // the database, hence initialized.
    if device.is_for_action(DeviceAction::Remove) {
        return Ok(());
    }

    let same_sysname = data.sysname.is_some() && device.sysname().ok() == data.sysname;
    let found = same_sysname
        || data.devlink.as_ref().is_some_and(|devlink| {
            device
                .devlinks()
                .iter()
                .any(|link| path_equal(link, devlink))
                || device
                    .devname()
                    .is_ok_and(|name| path_equal(&name, devlink))
        });
    if found {
        data.device = Some(device.clone());
        event_exit(data, 0);
    }
    Ok(())
}

fn device_wait_for_initialization_internal(
    device: Option<&Device>,
    devlink: Option<&str>,
    subsystem: Option<&str>,
    timeout_usec: Usec,
) -> Result<Device> {
    let find = || match (device, devlink) {
        (Some(device), _) => Ok(Some(device.clone())),
        (None, Some(devlink)) => match Device::new_from_devname(devlink) {
            Ok(device) => Ok(Some(device)),
            Err(e) if errno_is_device_absent(e) => Ok(None),
            Err(e) => Err(log_error_errno!(
                e,
                "Failed to create sd-device object from {devlink}"
            )),
        },
        (None, None) => Ok(None),
    };

    // If the link exists already, we can look for the name of its target as well.
    let device = find()?;
    if let Some(device) = &device
        && device.is_processed() == Ok(true)
    {
        return Ok(device.clone());
    }
    let sysname = device.as_ref().and_then(|d| d.sysname().ok());

    let event = EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get default event"))?;
    let mut monitor =
        DeviceMonitor::new().map_err(|e| log_error_errno!(e, "Failed to acquire monitor"))?;

    let subsystem = match (&device, subsystem) {
        (Some(device), None) => match device.subsystem() {
            Err(Errno::ENOENT) => None,
            r => {
                Some(r.map_err(|e| log_device_error_errno!(device, e, "Failed to get subsystem"))?)
            }
        },
        (_, subsystem) => subsystem.map(str::to_owned),
    };
    if let Some(subsystem) = &subsystem {
        monitor.filter_add_match_subsystem_devtype(subsystem, None);
    }

    if let Some(name) = sysname.as_ref().or(subsystem.as_ref()) {
        monitor.set_description(Some(&match devlink {
            Some(devlink) => format!("{name}:{devlink}"),
            None => format!("{name}:initialization"),
        }));
    }

    let mut data = DeviceMonitorData {
        event,
        exit_code: None,
        sysname,
        devlink: devlink.map(str::to_owned),
        device: None,
    };
    device_monitor_start(&mut data.event, monitor, device_monitor_handler)
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    if timeout_usec != USEC_INFINITY {
        event_add_timeout(&mut data, libc::CLOCK_MONOTONIC, timeout_usec)
            .map_err(|e| log_error_errno!(e, "Failed to add timeout event source"))?;
    }

    // Things may have changed. The database is read again if there was no entry before.
    let device = match device {
        // This one remembers what it read before, which may be that udevd is still at it.
        Some(device) => Some(Device::new_from_syspath(&device.syspath()).unwrap_or(device)),
        None => find()?,
    };
    if let Some(device) = device
        && device.is_processed() == Ok(true)
    {
        return Ok(device);
    }

    event_loop_errno(&mut data)
        .and_then(|_| data.device.take().ok_or(Errno::ENODEV))
        .map_err(|e| log_error_errno!(e, "Failed to wait for device to be initialized"))
}

/// Waits until udevd is done with the device, and returns what it knows about it then.
pub fn device_wait_for_initialization(
    device: &Device,
    subsystem: Option<&str>,
    timeout_usec: Usec,
) -> Result<Device> {
    device_wait_for_initialization_internal(Some(device), None, subsystem, timeout_usec)
}

/// The same for the device that a symlink or a device node belongs to, neither of which has to exist yet.
pub fn device_wait_for_devlink(
    devlink: &str,
    subsystem: &str,
    timeout_usec: Usec,
) -> Result<Device> {
    device_wait_for_initialization_internal(None, Some(devlink), Some(subsystem), timeout_usec)
}

pub fn device_get_property_value_with_fallback<S: BuildHasher>(
    device: &Device,
    prop: &str,
    extra_props: &HashMap<String, String, S>,
) -> Result<String> {
    match device.property_value(prop) {
        Err(Errno::ENOENT) => extra_props.get(prop).cloned().ok_or(Errno::ENOENT),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use sd_device::udev_replace_whitespace;

    use super::*;

    struct Loop {
        event: EventLoop<Self>,
        exit_code: Option<i32>,
    }

    impl HasEventLoop for Loop {
        fn event_loop(&mut self) -> &mut EventLoop<Self> {
            &mut self.event
        }
    }

    impl HasExit for Loop {
        fn exit_code(&mut self) -> &mut Option<i32> {
            &mut self.exit_code
        }
    }

    #[test]
    fn a_timeout_is_an_error_of_the_loop() -> Result {
        let mut m = Loop {
            event: EventLoop::new()?,
            exit_code: None,
        };
        event_add_timeout(&mut m, libc::CLOCK_MONOTONIC, 1000)?;
        assert_eq!(event_loop_errno(&mut m), Err(Errno::ETIMEDOUT));

        m.exit_code = Some(3);
        assert_eq!(event_loop_errno(&mut m), Ok(3));
        Ok(())
    }

    #[test]
    fn properties_with_fallback() {
        // There is no sysfs where this is built.
        let Ok(device) = Device::new_from_syspath("/sys/class/mem/null") else {
            return;
        };
        let extra = HashMap::from(
            [("DEVNAME", "/dev/foo"), ("FOO", "bar")].map(|(k, v)| (k.into(), v.into())),
        );
        let get = |prop| device_get_property_value_with_fallback(&device, prop, &extra);
        assert_eq!(get("DEVNAME").as_deref(), Ok("/dev/null"));
        assert_eq!(get("FOO").as_deref(), Ok("bar"));
        assert_eq!(get("BAR"), Err(Errno::ENOENT));
    }

    /// `src/test/test-udev-util.c`
    #[test]
    fn whitespace_is_replaced() {
        let whole = |s: &str| udev_replace_whitespace(s.as_bytes(), s.len());
        assert_eq!(whole("hogehoge"), b"hogehoge");
        assert_eq!(whole("hoge  hoge"), b"hoge_hoge");
        assert_eq!(whole("  hoge  hoge  "), b"hoge_hoge");
        assert_eq!(whole("     "), b"");
        assert_eq!(whole("hoge "), b"hoge");
        assert_eq!(whole("   hoge"), b"hoge");
        assert_eq!(whole("  hoge   hoge"), b"hoge_hoge");
        assert_eq!(whole(" x"), b"x");

        // The results for the lengths 0, 1, 2 and so on.
        let one_space = [
            "",
            "h",
            "ho",
            "hog",
            "hoge",
            "hoge",
            "hoge_h",
            "hoge_ho",
            "hoge_hog",
            "hoge_hoge",
        ];
        for (len, expected) in one_space.iter().enumerate() {
            assert_eq!(
                udev_replace_whitespace(b"hoge hoge    ", len),
                expected.as_bytes(),
                "{len}"
            );
        }
        let many_spaces = [
            "",
            "",
            "",
            "",
            "",
            "h",
            "ho",
            "hog",
            "hoge",
            "hoge",
            "hoge",
            "hoge",
            "hoge_h",
            "hoge_ho",
            "hoge_hog",
            "hoge_hoge",
            "hoge_hoge",
        ];
        for (len, expected) in many_spaces.iter().enumerate() {
            assert_eq!(
                udev_replace_whitespace(b"    hoge   hoge    ", len),
                expected.as_bytes(),
                "{len}"
            );
        }

        for len in 1..=64 {
            assert_eq!(udev_replace_whitespace(&vec![b' '; len], len), b"");
        }
    }
}
