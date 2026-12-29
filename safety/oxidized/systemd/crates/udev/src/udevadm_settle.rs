//! `src/udev/udevadm-settle.c`

use sd_basic::cgroup_util::cg_pid_get_unit;
use sd_basic::log::LOG_NOTICE;
use sd_basic::path_util::path_is_valid;
use sd_basic::sd_messages::SD_MESSAGE_SYSTEMD_UDEV_SETTLE_DEPRECATED;
use sd_basic::strv::strv_extend_strv;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_sec};
use sd_basic::virt::running_in_chroot;
use sd_basic::{
    Errno, Result, log_debug_errno, log_error, log_error_errno, log_error_errno_field, log_info,
    log_notice, log_struct, log_warning_errno,
};
use sd_bus::Bus;
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_device::udev_queue_is_empty;
use sd_event::{EventLoop, HasEventLoop};
use sd_shared::event_util::{HasExit, event_exit};
use sd_shared::log_error_synthetic;
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_namespace};
use sd_shared::udev_util::{event_add_timeout, event_loop_errno};

use crate::udevadm_util::{event_add_inotify, udev_ping, unit_get_property};
use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-settle"),
    HELP,
    VERSION_WITH_V,
    option("t", "timeout", "SEC", "Maximum time to wait for events"),
    option("E", "exit-if-exists", "FILE", "Stop waiting if file exists"),
    // Those are gone.
    option("s", "seq-start", "ARG", ""),
    option("e", "seq-end", "ARG", ""),
    option("q", "quiet", "", ""),
    INTROSPECT_CLI,
];

const UNIT: &str = "systemd-udev-settle.service";

struct Args {
    timeout_usec: Usec,
    exists: Option<String>,
}

struct Settle {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    args: Args,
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

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        timeout_usec: 120 * USEC_PER_SEC,
        exists: None,
    };
    let mut opts = verb_option_parser(argv, "udevadm-settle");
    while let Some(c) = opts.option_parse()? {
        match c {
            "timeout" => {
                let arg = opts.arg();
                args.timeout_usec = parse_sec(arg)
                    .map_err(|e| log_error_errno!(e, "Failed to parse timeout value '{arg}'"))?;
            }
            "exit-if-exists" => {
                let arg = opts.arg();
                if !path_is_valid(arg) {
                    return Err(log_error_synthetic!(Errno::EINVAL, "Invalid path: {arg}"));
                }
                args.exists = Some(arg.to_owned());
            }
            "seq-start" | "seq-end" | "quiet" => {
                log_info!("Option -{} no longer supported.", opts.opt().short_code);
                return Err(Errno::EINVAL);
            }
            _ => return common_option(c, "settle"),
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This subprogram takes no positional arguments."
        ));
    }
    Ok(Some(args))
}

/// The units that pull us in.
fn offending_units(bus: &Bus) -> Vec<String> {
    let dependencies =
        |member| unit_get_property::<Vec<String>>(bus, UNIT, "Unit", member).unwrap_or_default();
    let mut a = dependencies("WantedBy");
    strv_extend_strv(&mut a, &dependencies("RequiredBy"), true);
    a
}

fn emit_deprecation_warning() {
    let unit = match cg_pid_get_unit(0) {
        Ok(unit) => unit,
        Err(e) => {
            let e = if e == Errno::ENXIO { Errno::ENODATA } else { e };
            log_debug_errno!(e, "Failed to determine unit we run in, ignoring");
            return;
        }
    };
    if unit != UNIT {
        return;
    }

    let bus = bus_connect_system_systemd()
        .inspect_err(|e| {
            log_debug_errno!(
                e,
                "Failed to open connection to systemd, skipping dependency queries"
            );
        })
        .ok();
    let units = bus
        .as_ref()
        .map(offending_units)
        .unwrap_or_default()
        .join(", ");
    if units.is_empty() {
        log_notice!("{UNIT} is deprecated.");
    } else {
        // The usual case, for which there is an entry in the catalog.
        log_struct!(
            LOG_NOTICE,
            ["OFFENDING_UNITS" => units, "MESSAGE_ID" => SD_MESSAGE_SYSTEMD_UDEV_SETTLE_DEPRECATED],
            "{UNIT} is deprecated. Please fix {units} not to pull it in."
        );
    }
    if let Some(bus) = bus {
        bus.flush_close();
    }
}

/// Whether there is nothing to wait for.
fn check(args: &Args) -> bool {
    if let Some(path) = &args.exists {
        match nix::unistd::access(path.as_str(), nix::unistd::AccessFlags::F_OK) {
            Ok(()) => return true,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to check the existence of \"{path}\", ignoring");
            }
        }
    }
    udev_queue_is_empty().unwrap_or_else(|e| {
        log_warning_errno!(e, "Failed to check if udev queue is empty, ignoring");
        false
    })
}

fn on_inotify(m: &mut Settle) -> Result {
    if check(&m.args) {
        event_exit(m, 0);
    }
    Ok(())
}

pub fn verb_settle_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if running_in_chroot() == Ok(true) {
        log_info!("Running in chroot, ignoring request.");
        return Ok(0);
    }

    emit_deprecation_warning();

    if nix::unistd::getuid().is_root() {
        if !udev_ping(args.timeout_usec.max(5 * USEC_PER_SEC), true)? {
            return Ok(0);
        }
    } else if let Err(e) = nix::unistd::access("/run/udev/control", nix::unistd::AccessFlags::F_OK)
    {
        // Others may not talk to udevd, but can see if it runs.
        if e == Errno::ENOENT {
            log_error!("systemd-udevd is not running.");
        } else {
            log_error_errno!(e, "Failed to check if /run/udev/control exists");
        }
        return Err(e);
    }

    let event = EventLoop::new()
        .map_err(|e| log_error_errno!(e, "Failed to get default sd-event object"))?;
    let timeout_usec = args.timeout_usec;
    let mut m = Settle {
        event,
        exit_code: None,
        args,
    };
    event_add_inotify(&mut m.event, "/run/udev", libc::IN_DELETE, on_inotify)
        .map_err(|e| log_error_errno!(e, "Failed to add inotify watch for /run/udev"))?;
    if timeout_usec != USEC_INFINITY {
        event_add_timeout(&mut m, libc::CLOCK_BOOTTIME, timeout_usec)
            .map_err(|e| log_error_errno!(e, "Failed to add timer event source"))?;
    }

    if check(&m.args) {
        return Ok(0);
    }
    event_loop_errno(&mut m).map_err(|e| match e {
        Errno::ETIMEDOUT => {
            log_error_errno_field!(e, "Timed out while waiting for udev queue to empty.")
        }
        e => log_error_errno!(e, "Event loop failed"),
    })?;
    Ok(0)
}
