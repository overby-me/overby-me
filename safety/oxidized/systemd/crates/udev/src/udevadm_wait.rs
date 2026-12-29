//! `src/udev/udevadm-wait.c`

use std::rc::Rc;

use sd_basic::fs_util::access_nofollow;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{
    is_device_path, path_find_last_component, path_in_set, path_is_safe, path_simplify,
    path_startswith,
};
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, Usec, parse_sec};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_warning_errno,
    string_table,
};
use sd_device::{
    Device, DeviceAction, DeviceMonitor, MonitorNetlinkGroup, log_device_warning_errno,
    udev_queue_is_empty,
};
use sd_event::{Enabled, EventLoop, HasEventLoop, PRIORITY_NORMAL, SourceId};
use sd_shared::event_util::{HasExit, event_exit};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_long, option_namespace,
};
use sd_shared::udev_util::{device_monitor_start, event_add_timeout, event_loop_errno};

use crate::udevadm_util::event_add_inotify;
use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-wait"),
    HELP,
    VERSION_WITH_V,
    option("t", "timeout", "SEC", "Maximum time to wait for the device"),
    option_long(
        "initialized",
        "BOOL",
        "Wait for devices being initialized by systemd-udevd",
    ),
    option_long("removed", "", "Wait for devices being removed"),
    option_long(
        "settle",
        "",
        "Also wait for all queued events being processed",
    ),
    INTROSPECT_CLI,
];

string_table! {
    enum WaitUntil {
        Initialized = "initialized",
        Added = "added",
        Removed = "removed",
    }
}

const PERIODIC_TIMER_USEC: Usec = 250 * USEC_PER_MSEC;

struct Args {
    wait_until: WaitUntil,
    timeout_usec: Usec,
    settle: bool,
    devices: Vec<String>,
}

struct Wait {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    args: Args,
    /// How often in a row the periodic timer found that everything is there.
    counter: u32,
}

impl HasEventLoop for Wait {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Wait {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

fn check_device(path: &str, wait_until: WaitUntil) -> Result<bool> {
    if wait_until == WaitUntil::Removed {
        return match access_nofollow(path, libc::F_OK) {
            Err(Errno::ENOENT) => Ok(true),
            r => r.map(|()| false),
        };
    }
    let dev = match Device::new_from_path(path) {
        Err(Errno::ENODEV) => return Ok(false),
        r => r?,
    };
    if wait_until == WaitUntil::Initialized {
        dev.is_processed()
    } else {
        Ok(true)
    }
}

/// Whether there is nothing left to wait for.
fn check(args: &Args) -> bool {
    if args.settle {
        match udev_queue_is_empty() {
            Ok(false) => return false,
            Ok(true) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to check if udev queue is empty, assuming empty");
            }
        }
    }
    args.devices.iter().all(|p| {
        check_device(p, args.wait_until).unwrap_or_else(|e| {
            let state = args.wait_until;
            log_warning_errno!(
                e,
                "Failed to check if device \"{p}\" is {state}, assuming not {state}"
            );
            false
        })
    })
}

fn check_and_exit(m: &mut Wait) -> Result {
    if check(&m.args) {
        event_exit(m, 0);
    }
    Ok(())
}

/// Whether the event may be about one of the devices we wait for. Checking those is expensive if there are many events.
fn is_relevant(args: &Args, device: &Device) -> bool {
    let name = match device.sysname() {
        Ok(name) => name,
        Err(e) => {
            log_device_warning_errno!(
                device,
                e,
                "Failed to get sysname of received device, ignoring"
            );
            return false;
        }
    };
    for p in args
        .devices
        .iter()
        .filter(|p| path_startswith(p, "/sys").is_some())
    {
        match path_find_last_component(p, false, &mut None) {
            Ok(Some(last)) if name.starts_with(last.name) => return true,
            Ok(_) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to extract filename from \"{p}\", ignoring");
            }
        }
    }

    match device.devname() {
        Ok(name) => {
            path_in_set(&name, &args.devices)
                || device
                    .devlinks()
                    .iter()
                    .any(|link| path_in_set(link, &args.devices))
        }
        Err(Errno::ENOENT) => false,
        Err(e) => {
            log_device_warning_errno!(
                device,
                e,
                "Failed to get devname of received device, ignoring"
            );
            false
        }
    }
}

fn device_monitor_handler(m: &mut Wait, device: &Device) -> Result {
    let removed = m.args.wait_until == WaitUntil::Removed;
    if device.is_for_action(DeviceAction::Remove) != removed {
        return Ok(());
    }
    // An event about a removed device may not say enough to recognize it.
    if removed || is_relevant(&m.args, device) {
        check_and_exit(m)
    } else {
        Ok(())
    }
}

fn setup_monitor(m: &mut Wait, group: MonitorNetlinkGroup, description: &str) -> Result {
    let mut monitor = DeviceMonitor::new_full(group, None)?;
    monitor.set_description(Some(description));
    device_monitor_start(&mut m.event, monitor, device_monitor_handler).map(drop)
}

fn on_periodic_timer(m: &mut Wait, s: SourceId) -> Result {
    // Even if all devices exist, there may still be a uevent to come.
    m.counter = if check(&m.args) { m.counter + 1 } else { 0 };
    if m.counter >= 2 {
        log_debug!("All requested devices popped up without receiving kernel uevents.");
        event_exit(m, 0);
        return Ok(());
    }

    let r = m
        .event
        .set_time_relative(s, PERIODIC_TIMER_USEC)
        .and_then(|()| m.event.set_enabled(s, Enabled::OneShot));
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to reset periodic timer event source, ignoring");
    }
    Ok(())
}

fn setup_periodic_timer(m: &mut Wait) -> Result {
    let s = m.event.add_time_relative(
        libc::CLOCK_BOOTTIME,
        PERIODIC_TIMER_USEC,
        0,
        Rc::new(|m: &mut Wait, s, _| on_periodic_timer(m, s)),
    )?;
    // Uevents first.
    m.event.set_priority(s, PRIORITY_NORMAL + 1)
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        wait_until: WaitUntil::Initialized,
        timeout_usec: USEC_INFINITY,
        settle: false,
        devices: Vec::new(),
    };
    let mut removed = false;
    let mut opts = verb_option_parser(argv, "udevadm-wait");
    while let Some(c) = opts.option_parse()? {
        match c {
            "timeout" => {
                let arg = opts.arg();
                args.timeout_usec = parse_sec(arg).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse -t/--timeout= parameter: {arg}");
                })?;
            }
            "initialized" => {
                let arg = opts.arg();
                let initialized = parse_boolean(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --initialized= parameter: {arg}")
                })?;
                args.wait_until = if initialized {
                    WaitUntil::Initialized
                } else {
                    WaitUntil::Added
                };
            }
            "removed" => removed = true,
            "settle" => args.settle = true,
            _ => return common_option(c, "wait"),
        }
    }
    if removed {
        args.wait_until = WaitUntil::Removed;
    }

    args.devices = opts.args();
    if args.devices.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Too few arguments, expected at least one device path or device symlink."
        ));
    }
    Ok(Some(args))
}

pub fn verb_wait_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };
    for p in &mut args.devices {
        *p = path_simplify(p);
        if !path_is_safe(p) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Device path cannot contain \"..\"."
            ));
        }
        if !is_device_path(p) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Specified path \"{p}\" does not start with \"/dev/\" or \"/sys/\"."
            ));
        }
    }

    if check(&args) {
        return Ok(0);
    }

    let event =
        EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to initialize sd-event"))?;
    let mut m = Wait {
        event,
        exit_code: None,
        args,
        counter: 0,
    };
    if m.args.timeout_usec != USEC_INFINITY {
        let timeout_usec = m.args.timeout_usec;
        event_add_timeout(&mut m, libc::CLOCK_BOOTTIME, timeout_usec)
            .map_err(|e| log_error_errno!(e, "Failed to set up timeout"))?;
    }
    if m.args.settle {
        event_add_inotify(
            &mut m.event,
            "/run/udev",
            libc::IN_CREATE | libc::IN_DELETE,
            check_and_exit,
        )
        .map_err(|e| log_error_errno!(e, "Failed to set up inotify"))?;
    }
    setup_monitor(
        &mut m,
        MonitorNetlinkGroup::Udev,
        "udev-uevent-monitor-event-source",
    )
    .map_err(|e| log_error_errno!(e, "Failed to set up udev uevent monitor"))?;
    if m.args.wait_until == WaitUntil::Added {
        // The kernel's event is enough then, and does not have to wait for a busy udevd. Symlinks need udevd's.
        setup_monitor(
            &mut m,
            MonitorNetlinkGroup::Kernel,
            "kernel-uevent-monitor-event-source",
        )
        .map_err(|e| log_error_errno!(e, "Failed to set up kernel uevent monitor"))?;
        // For loop devices the kernel does not always send one, see issues #24360 and #24450.
        setup_periodic_timer(&mut m)
            .map_err(|e| log_error_errno!(e, "Failed to set up periodic timer"))?;
    }

    // The devices may have appeared meanwhile.
    if check(&m.args) {
        return Ok(0);
    }
    event_loop_errno(&mut m).map_err(|e| match e {
        Errno::ETIMEDOUT => {
            log_error_errno_field!(
                e,
                "Timed out for waiting devices being {}.",
                m.args.wait_until
            )
        }
        e => log_error_errno!(e, "Event loop failed"),
    })?;
    Ok(0)
}
