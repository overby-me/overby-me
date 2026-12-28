//! `src/udev/udevadm-monitor.c`

use std::io::Write;

use sd_basic::stdio::stdout_by_lines;
use sd_basic::string_util::strna;
use sd_basic::time::{USEC_PER_SEC, now};
use sd_basic::virt::running_in_chroot;
use sd_basic::{Result, log_error_errno, log_info};
use sd_device::{Device, DeviceAction, DeviceMonitor, MonitorNetlinkGroup};
use sd_event::{EventLoop, HasEventLoop};
use sd_shared::event_util::{HasExit, event_set_signal_exit};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_namespace};
use systemd_udev::udev_util::{device_monitor_start, event_loop_errno};

use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-monitor"),
    HELP,
    VERSION_WITH_V,
    // An alias for compatibility.
    option("e", "environment", "", ""),
    option("p", "property", "", "Print the event properties"),
    option("k", "kernel", "", "Print kernel uevents"),
    option("u", "udev", "", "Print udev events"),
    option(
        "s",
        "subsystem-match",
        "SUBSYSTEM[/DEVTYPE]",
        "Filter events by subsystem",
    ),
    option("t", "tag-match", "TAG", "Filter events by tag"),
    INTROSPECT_CLI,
];

#[derive(Default)]
struct Args {
    show_property: bool,
    print_kernel: bool,
    print_udev: bool,
    tag_filter: Vec<String>,
    /// Subsystem and type.
    subsystem_filter: Vec<(String, Option<String>)>,
}

struct Monitor {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    args: Args,
}

impl HasEventLoop for Monitor {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Monitor {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

fn device_monitor_handler(show_property: bool, sender: &str, device: &Device) -> Result {
    let ts = now(libc::CLOCK_MONOTONIC);
    println!(
        "{sender:<6}[{}.{:06}] {:<8} {} ({})",
        ts / USEC_PER_SEC,
        ts % USEC_PER_SEC,
        strna(device.action().ok().map(DeviceAction::as_str)),
        device.devpath(),
        device.subsystem().as_deref().unwrap_or("(null)"),
    );
    if show_property {
        for (key, value) in device.properties() {
            println!("{key}={value}");
        }
        println!();
    }
    let _ = sd_basic::stdio::stdout().flush();
    Ok(())
}

fn setup_monitor(sender: MonitorNetlinkGroup, m: &mut Monitor) -> Result {
    let mut monitor = DeviceMonitor::new_full(sender, None)
        .map_err(|e| log_error_errno!(e, "Failed to create netlink socket"))?;
    for (subsystem, devtype) in &m.args.subsystem_filter {
        monitor.filter_add_match_subsystem_devtype(subsystem, devtype.as_deref());
    }
    for tag in &m.args.tag_filter {
        monitor.filter_add_match_tag(tag);
    }

    let (name, description) = if sender == MonitorNetlinkGroup::Udev {
        ("UDEV", "udev")
    } else {
        ("KERNEL", "kernel")
    };
    monitor.set_description(Some(description));
    device_monitor_start(&mut m.event, monitor, move |m: &mut Monitor, device| {
        device_monitor_handler(m.args.show_property, name, device)
    })
    .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))
    .map(drop)
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = verb_option_parser(argv, "udevadm-monitor");
    while let Some(c) = opts.option_parse()? {
        match c {
            "environment" | "property" => args.show_property = true,
            "kernel" => args.print_kernel = true,
            "udev" => args.print_udev = true,
            "subsystem-match" => args
                .subsystem_filter
                .push(match opts.arg().split_once('/') {
                    Some((subsystem, devtype)) => (subsystem.to_owned(), Some(devtype.to_owned())),
                    None => (opts.arg().to_owned(), None),
                }),
            "tag-match" => args.tag_filter.push(opts.arg().to_owned()),
            _ => return common_option(c, "monitor"),
        }
    }
    if !args.print_kernel && !args.print_udev {
        args.print_kernel = true;
        args.print_udev = true;
    }
    Ok(Some(args))
}

pub fn verb_monitor_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if running_in_chroot() == Ok(true) {
        log_info!("Running in chroot, ignoring request.");
        return Ok(0);
    }

    // Callers expect to see events as they happen.
    stdout_by_lines();

    let event = EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to initialize event"))?;
    let mut m = Monitor {
        event,
        exit_code: None,
        args,
    };
    event_set_signal_exit(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGINT/SIGTERM handling"))?;

    println!("monitor will print the received events for:");
    if m.args.print_udev {
        setup_monitor(MonitorNetlinkGroup::Udev, &mut m)?;
        println!("UDEV - the event which udev sends out after rule processing");
    }
    if m.args.print_kernel {
        setup_monitor(MonitorNetlinkGroup::Kernel, &mut m)?;
        println!("KERNEL - the kernel uevent");
    }
    println!();

    event_loop_errno(&mut m).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(0)
}
