//! systemd-update-utmp: `src/update-utmp/update-utmp.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::libaudit_util::{audit_log_user_comm_message, open_audit_fd_or_warn};
use sd_basic::time::{Usec, map_clock_usec};
use sd_basic::utmp_wtmp::{utmp_put_reboot, utmp_put_shutdown};
use sd_basic::{Errno, Result, log_error_errno, log_warning_errno};
use sd_bus::Bus;
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_get_property_value};
use sd_shared::log_full_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, verb_noarg};

const AUDIT_SYSTEM_BOOT: i32 = 1127;
const AUDIT_SYSTEM_SHUTDOWN: i32 = 1128;

struct Context {
    bus: Option<Bus>,
    audit_fd: Option<OwnedFd>,
}

impl Drop for Context {
    fn drop(&mut self) {
        if let Some(bus) = &self.bus {
            bus.flush_close();
        }
    }
}

impl Context {
    fn send_audit_message(&self, kind: i32) -> Result {
        let Some(fd) = &self.audit_fd else {
            return Ok(());
        };
        match audit_log_user_comm_message(fd.as_fd(), kind, "", "update-utmp", true) {
            Err(e) if e != Errno::EPERM => Err(log_error_errno!(e, "Failed to send audit message")),
            _ => Ok(()),
        }
    }
}

fn get_startup_monotonic_time(c: &mut Context) -> Result<Usec> {
    let bus = bus_connect_system_systemd()
        .map_err(|e| log_warning_errno!(e, "Failed to get D-Bus connection, ignoring"))?;
    let bus = c.bus.insert(bus);
    bus_get_property_value(bus, &BUS_SYSTEMD_MGR, "UserspaceTimestampMonotonic").map_err(|e| {
        log_full_synthetic!(
            sd_basic::log::LOG_WARNING,
            e.errno(),
            "Failed to get timestamp, ignoring: {}",
            e.bus_error_message()
        )
    })
}

/// Start-up is over.
fn verb_on_reboot(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let q = c.send_audit_message(AUDIT_SYSTEM_BOOT);

    // Not what CLOCK_REALTIME was back then, since the clock is often wrong early at boot.
    let t = get_startup_monotonic_time(c).unwrap_or(0);
    let boottime = map_clock_usec(t, libc::CLOCK_MONOTONIC, libc::CLOCK_REALTIME);
    utmp_put_reboot(boottime).map_err(|e| log_error_errno!(e, "Failed to write utmp record"))?;
    q.map(|()| 0)
}

/// Shutdown has begun.
fn verb_on_shutdown(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let q = c.send_audit_message(AUDIT_SYSTEM_SHUTDOWN);
    utmp_put_shutdown().map_err(|e| log_error_errno!(e, "Failed to write utmp record"))?;
    q.map(|()| 0)
}

static CLI: Cli<Context> = Cli {
    items: &[
        verb_noarg(verb_on_reboot, "reboot", ""),
        verb_noarg(verb_on_shutdown, "shutdown", ""),
    ],
    options: &[],
};

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let mut c = Context {
        bus: None,
        audit_fd: open_audit_fd_or_warn().ok(),
    };
    let args: Vec<String> = argv
        .iter()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}
