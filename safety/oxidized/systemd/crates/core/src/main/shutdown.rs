//! The end of the system: executing systemd-shutdown, or doing without it.

use std::os::fd::{AsFd, AsRawFd};

use nix::fcntl::OFlag;
use sd_basic::ansi_color::getenv_terminal_is_dumb;
use sd_basic::escape::cescape;
use sd_basic::id128::Id128;
use sd_basic::io_util::loop_write;
use sd_basic::log::{
    LogTarget, log_get_max_level, log_get_show_color, log_get_show_location, log_get_show_time,
    log_get_target, log_max_levels_to_string,
};
use sd_basic::osc_context::{osc_context_close, osc_context_open_boot};
use sd_basic::reboot_util::{RebootFlags, kexec, raw_reboot, reboot_with_parameter};
use sd_basic::terminal_util::open_terminal;
use sd_basic::time::USEC_INFINITY;
use sd_basic::virt::in_container;
use sd_basic::watchdog::{
    watchdog_close, watchdog_setup, watchdog_setup_pretimeout, watchdog_setup_pretimeout_governor,
};
use sd_basic::{Errno, log_debug, log_debug_errno, log_error_errno, log_info};
use systemd_core::manager::ManagerObjective;

use crate::{Systemd, copy_environ, cstring};

const SYSTEMD_SHUTDOWN_BINARY_PATH: &str = "/usr/lib/systemd/systemd-shutdown";

/// Tells the terminal when the context of the whole system begins and ends.
pub fn write_boot_or_shutdown_osc(kind: &str) {
    if getenv_terminal_is_dumb() {
        return;
    }
    let seq = match kind {
        "boot" => Some(osc_context_open_boot()),
        _ => osc_context_close(Id128::ALLF),
    };
    let Some(seq) = seq else { return };
    let fd = match open_terminal(
        "/dev/console",
        OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    ) {
        Ok(fd) => fd,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to open /dev/console to print {kind} OSC, ignoring"
            );
            return;
        }
    };
    match loop_write(fd.as_fd(), &seq) {
        Ok(()) => log_debug!(
            "OSC sequence for {kind} successfully written: {}",
            cescape(&seq)
        ),
        Err(e) => {
            log_debug_errno!(e, "Failed to write {kind} OSC sequence, ignoring");
        }
    }
}

impl Systemd {
    /// Only returns if there is no such program, or it cannot be executed.
    pub fn become_shutdown(&self, objective: ManagerObjective) -> Errno {
        let args = &self.args;
        let mut command_line = vec![
            SYSTEMD_SHUTDOWN_BINARY_PATH.to_owned(),
            // The names are the verbs it knows.
            objective.to_string(),
            format!("--timeout={}us", args.defaults.timeout_stop_usec),
            "--log-level".into(),
            log_max_levels_to_string(log_get_max_level()),
        ];
        let target = match log_get_target() {
            LogTarget::Kmsg | LogTarget::JournalOrKmsg | LogTarget::SyslogOrKmsg => {
                "--log-target=kmsg"
            }
            LogTarget::Null => "--log-target=null",
            _ => "--log-target=console",
        };
        command_line.push(target.into());
        for (set, option) in [
            (log_get_show_color(), "--log-color"),
            (log_get_show_location(), "--log-location"),
            (log_get_show_time(), "--log-time"),
        ] {
            if set {
                command_line.push(option.into());
            }
        }
        command_line.push(format!("--exit-code={}", self.retval));

        // It pings the watchdog from then on, but knows nothing of the pretimeout.
        let watchdog_timer = match objective {
            ManagerObjective::Reboot => args.reboot_watchdog,
            ManagerObjective::Kexec => args.kexec_watchdog,
            _ => 0,
        };
        let _ = watchdog_setup_pretimeout(0);
        let _ = watchdog_setup_pretimeout_governor(None);
        let r = watchdog_setup(watchdog_timer);
        watchdog_close(r.is_err());

        // The PID keeps the programs it starts from taking the first variable for theirs, as in
        // sd_watchdog_enabled().
        let mut env = copy_environ();
        env.push(cstring(format!("WATCHDOG_USEC={watchdog_timer}")));
        env.push(cstring(format!("WATCHDOG_PID={}", std::process::id())));
        if let Some(device) = &args.watchdog_device {
            env.push(cstring(format!("WATCHDOG_DEVICE={device}")));
        }
        if args.minimum_uptime_usec != USEC_INFINITY {
            env.push(cstring(format!(
                "MINIMUM_UPTIME_USEC={}",
                args.minimum_uptime_usec
            )));
        }
        // What the services want to keep across kexec.
        if let Some(f) = &args.luo_serialization {
            log_debug!("Passing LUO serialization fd to systemd-shutdown.");
            env.push(cstring(format!(
                "SYSTEMD_LUO_SERIALIZE_FD={}",
                f.as_raw_fd()
            )));
        }

        write_boot_or_shutdown_osc("shutdown");

        let argv: Vec<_> = command_line.iter().map(cstring).collect();
        let Err(e) = nix::unistd::execve(&argv[0], &argv, &env);
        e
    }
}

/// Goes down without unmounting anything or killing what is left. Only returns if that fails.
pub fn fallback_shutdown(objective: ManagerObjective, retval: i32) -> Errno {
    use ManagerObjective as O;

    let mut objective = objective;
    if objective == O::Kexec {
        log_info!("Rebooting with kexec.");
        let _ = kexec();
        objective = O::Reboot;
    }
    let cmd = match objective {
        O::Reboot => {
            let _ = reboot_with_parameter(RebootFlags::LOG);
            log_info!("Rebooting.");
            libc::LINUX_REBOOT_CMD_RESTART
        }
        O::Halt => {
            log_info!("Halting system.");
            libc::LINUX_REBOOT_CMD_HALT
        }
        _ => {
            if objective == O::Exit && in_container() {
                log_info!("Exiting container.");
                // SAFETY: runs the exit handlers and does not return.
                unsafe { libc::exit(retval) };
            }
            log_info!("Powering off.");
            libc::LINUX_REBOOT_CMD_POWER_OFF
        }
    };
    let e = raw_reboot(cmd, None).err().unwrap_or(Errno::UnknownErrno);
    log_error_errno!(e, "Failed to shut down")
}
