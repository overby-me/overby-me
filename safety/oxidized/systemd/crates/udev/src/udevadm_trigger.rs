//! `src/udev/udevadm-trigger.c`

use std::collections::HashSet;

use sd_basic::id128::Id128;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::strv::strv_split_and_extend;
use sd_basic::time::{USEC_PER_SEC, Usec, parse_sec};
use sd_basic::virt::running_in_chroot;
use sd_basic::{Errno, Result, log_error_errno, log_info, string_table};
use sd_device::{
    Device, DeviceAction, DeviceEnumerator, DeviceMonitor, MatchInitializedType, log_device_debug,
    log_device_debug_errno, log_device_full_errno,
};
use sd_event::{EventLoop, HasEventLoop};
use sd_shared::event_util::{HasExit, event_exit};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_help_verbatim, option_long,
    option_namespace,
};
use systemd_udev::udev_util::{device_monitor_start, event_loop_errno};

use crate::udevadm_util::{
    Matches, add_match_parent, parse_device_action, setup_matches, udev_ping,
};
use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-trigger"),
    HELP,
    VERSION_WITH_V,
    option(
        "v",
        "verbose",
        "",
        "Print the list of devices while running",
    ),
    option("n", "dry-run", "", "Do not actually trigger the events"),
    option(
        "q",
        "quiet",
        "",
        "Suppress error logging in triggering events",
    ),
    option("t", "type", "TYPE", "Type of sysfs events to trigger:"),
    option_help_verbatim("        devices", "- devices (default)"),
    option_help_verbatim("        subsystems", "- subsystems and drivers"),
    option_help_verbatim("        all", "- devices, subsystems, and drivers"),
    option(
        "c",
        "action",
        "ACTION|help",
        "Event action value, default is \"change\"",
    ),
    option(
        "s",
        "subsystem-match",
        "SUBSYSTEM",
        "Trigger devices from a matching subsystem",
    ),
    option(
        "S",
        "subsystem-nomatch",
        "SUBSYSTEM",
        "Exclude devices from a matching subsystem",
    ),
    option(
        "a",
        "attr-match",
        "FILE[=VALUE]",
        "Trigger devices with a matching attribute",
    ),
    option(
        "A",
        "attr-nomatch",
        "FILE[=VALUE]",
        "Exclude devices with a matching attribute",
    ),
    option(
        "p",
        "property-match",
        "KEY=VALUE",
        "Trigger devices with a matching property",
    ),
    option(
        "g",
        "tag-match",
        "TAG",
        "Trigger devices with a matching tag",
    ),
    option(
        "y",
        "sysname-match",
        "NAME",
        "Trigger devices with this /sys path",
    ),
    option_long("name-match", "NAME", "Trigger devices with this /dev name"),
    option(
        "b",
        "parent-match",
        "NAME",
        "Trigger devices with that parent device",
    ),
    option_long(
        "include-parents",
        "",
        "Trigger parent devices of found devices",
    ),
    option_long(
        "initialized-match",
        "",
        "Trigger devices that are already initialized",
    ),
    option_long(
        "initialized-nomatch",
        "",
        "Trigger devices that are not initialized yet",
    ),
    option(
        "w",
        "settle",
        "",
        "Wait for the triggered events to complete",
    ),
    option_long(
        "wait-daemon",
        "SECONDS",
        "Wait for udevd daemon to be initialized before triggering uevents",
    )
    .optional_arg(),
    option_long("uuid", "", "Print synthetic uevent UUID"),
    option_long(
        "prioritized-subsystem",
        "SUBSYSTEM[,SUBSYSTEM…]",
        "Trigger devices from a matching subsystem first",
    ),
    INTROSPECT_CLI,
];

string_table! {
    enum ScanType {
        Devices = "devices",
        Subsystems = "subsystems",
        All = "all",
    }
}

struct Args {
    verbose: bool,
    dry_run: bool,
    quiet: bool,
    uuid: bool,
    settle: bool,
    scan_type: ScanType,
    action: DeviceAction,
    devices: Vec<String>,
    matches: Matches,
    prioritized_subsystems: Vec<String>,
    include_parents: bool,
    ping: bool,
    ping_timeout_usec: Usec,
}

/// Waits until udevd has processed what we triggered.
struct Settle {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    ids: HashSet<Id128>,
    verbose: bool,
    uuid: bool,
}

impl HasEventLoop for Settle {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Settle {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

/// Goes on after a failure, unless all others would fail as well, and returns the first one: some devices may belong to
/// the user although others do not, like network interfaces in a namespace of theirs.
fn exec_list(e: &mut DeviceEnumerator, args: &Args, mut settle: Option<&mut Settle>) -> Result {
    let mut ret = Ok(());
    for d in e.found().unwrap_or_default() {
        let syspath = d.syspath();
        if args.verbose {
            println!("{syspath}");
        }
        if args.dry_run {
            continue;
        }

        let id = match d.trigger_with_uuid(args.action) {
            Ok(id) => id,
            Err(e) => {
                // It has no uevent file, is gone, or, for ENODEV, has a driver that somebody should fix.
                let ignore = matches!(e, Errno::ENOENT | Errno::ENODEV);
                let level = match e {
                    _ if args.quiet => LOG_DEBUG,
                    Errno::ENOENT => LOG_DEBUG,
                    Errno::ENODEV => LOG_WARNING,
                    _ => LOG_ERR,
                };
                log_device_full_errno!(
                    &d,
                    level,
                    e,
                    "Failed to write '{}' to '{syspath}/uevent'{}",
                    args.action,
                    if ignore { ", ignoring" } else { "" }
                );
                if e == Errno::EROFS {
                    return Err(e);
                }
                if !ignore {
                    ret = ret.and(Err(e));
                }
                continue;
            }
        };
        log_device_debug!(&d, "Triggered device with action '{}'.", args.action);

        if args.uuid {
            println!("{}", id.to_uuid_string());
        }
        if let Some(settle) = &mut settle {
            settle.ids.insert(id);
        }
    }
    ret
}

fn device_monitor_handler(settle: &mut Settle, dev: &Device) -> Result {
    let id = match dev.trigger_uuid() {
        Ok(id) => id,
        Err(e) => {
            log_device_debug_errno!(dev, e, "Got uevent without UUID, ignoring");
            return Ok(());
        }
    };
    if !settle.ids.remove(&id) {
        log_device_debug!(dev, "Got uevent with unexpected UUID, ignoring.");
        return Ok(());
    }

    if settle.verbose {
        println!("settle {}", dev.syspath());
    }
    if settle.uuid {
        println!("settle {}", id.to_uuid_string());
    }
    if settle.ids.is_empty() {
        event_exit(settle, 0);
    }
    Ok(())
}

fn setup_settle(args: &Args) -> Result<Settle> {
    let mut settle = Settle {
        event: EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get default event"))?,
        exit_code: None,
        ids: HashSet::new(),
        verbose: args.verbose,
        uuid: args.uuid,
    };
    let monitor = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to create device monitor object"))?;
    device_monitor_start(&mut settle.event, monitor, device_monitor_handler)
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    Ok(settle)
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        verbose: false,
        dry_run: false,
        quiet: false,
        uuid: false,
        settle: false,
        scan_type: ScanType::Devices,
        action: DeviceAction::Change,
        devices: Vec::new(),
        matches: Matches::default(),
        prioritized_subsystems: Vec::new(),
        include_parents: false,
        ping: false,
        ping_timeout_usec: 5 * USEC_PER_SEC,
    };
    let mut opts = verb_option_parser(argv, "udevadm-trigger");
    while let Some(c) = opts.option_parse()? {
        match c {
            "verbose" => args.verbose = true,
            "dry-run" => args.dry_run = true,
            "quiet" => args.quiet = true,
            "type" => {
                let arg = opts.arg();
                args.scan_type = ScanType::from_string(arg).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Unknown type --type={arg}")
                })?;
            }
            "action" => match parse_device_action(opts.arg())? {
                Some(action) => args.action = action,
                None => return Ok(None),
            },
            "subsystem-match" => args.matches.subsystem.push(opts.arg().to_owned()),
            "subsystem-nomatch" => args.matches.subsystem_nomatch.push(opts.arg().to_owned()),
            "attr-match" => args.matches.attr.push(opts.arg().to_owned()),
            "attr-nomatch" => args.matches.attr_nomatch.push(opts.arg().to_owned()),
            "property-match" => args.matches.property.push(opts.arg().to_owned()),
            "tag-match" => args.matches.tag.push(opts.arg().to_owned()),
            "sysname-match" => args.matches.sysname.push(opts.arg().to_owned()),
            "name-match" => args.matches.name.push(opts.arg().to_owned()),
            "parent-match" => args.matches.parent.push(opts.arg().to_owned()),
            "include-parents" => args.include_parents = true,
            "initialized-match" => args.matches.initialized = Some(MatchInitializedType::Yes),
            "initialized-nomatch" => args.matches.initialized = Some(MatchInitializedType::No),
            "settle" => args.settle = true,
            "wait-daemon" => {
                args.ping = true;
                if let Some(arg) = opts.optional_arg() {
                    args.ping_timeout_usec = parse_sec(arg).map_err(|e| {
                        log_error_errno!(e, "Failed to parse timeout value '{arg}'")
                    })?;
                }
            }
            "uuid" => args.uuid = true,
            "prioritized-subsystem" => {
                strv_split_and_extend(
                    &mut args.prioritized_subsystems,
                    opts.arg(),
                    Some(","),
                    false,
                )
                .ok()
                .ok_or_else(|| log_error_synthetic!(Errno::ENOMEM, "Out of memory."))?;
            }
            _ => return common_option(c, "trigger"),
        }
    }
    args.devices = opts.args();
    Ok(Some(args))
}

pub fn verb_trigger_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    if running_in_chroot() == Ok(true) {
        log_info!("Running in chroot, ignoring request.");
        return Ok(0);
    }
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    args.devices
        .iter()
        .try_for_each(|d| add_match_parent(&mut e, d, None))?;
    setup_matches(&mut e, &args.matches)?;
    for s in &args.prioritized_subsystems {
        e.add_prioritized_subsystem(s);
    }
    if args.include_parents {
        e.add_all_parents();
    }

    if args.ping {
        udev_ping(args.ping_timeout_usec, false)?;
    }
    let mut settle = if args.settle {
        Some(setup_settle(&args)?)
    } else {
        None
    };

    match args.scan_type {
        ScanType::Subsystems => {
            e.scan_subsystems()
                .map_err(|e| log_error_errno!(e, "Failed to scan subsystems"))?;
        }
        ScanType::Devices => {
            e.scan_devices()
                .map_err(|e| log_error_errno!(e, "Failed to scan devices"))?;
        }
        ScanType::All => {
            e.scan_devices_and_subsystems()
                .map_err(|e| log_error_errno!(e, "Failed to scan devices and subsystems"))?;
        }
    }

    exec_list(&mut e, &args, settle.as_mut())?;

    if let Some(settle) = settle.as_mut().filter(|s| !s.ids.is_empty()) {
        event_loop_errno(settle).map_err(|e| log_error_errno!(e, "Event loop failed"))?;
    }
    Ok(0)
}
