//! systemd-sulogin-shell: `src/sulogin-shell/sulogin-shell.c`

sd_basic::link_shared_library!();

use std::ffi::{CStr, OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use nix::unistd::execv;
use sd_basic::config::SULOGIN;
use sd_basic::const_cstr;
use sd_basic::env_util::getenv_bool;
use sd_basic::initrd_util::in_initrd;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::special::{SPECIAL_DEFAULT_TARGET, SPECIAL_INITRD_TARGET};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::{
    Result, log_debug_errno, log_error_errno, log_info, log_warning, log_warning_errno,
};
use sd_bus::Bus;
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_bus_shared::bus_locator::{
    BUS_SYSTEMD_MGR, BusLocator, bus_call_method, bus_get_property_value,
};
use sd_bus_shared::bus_unit_util::bus_service_manager_reload;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

const SULOGIN_C: &CStr = const_cstr!(SULOGIN);

fn target_is_inactive(bus: &Bus, target: &str) -> Result<bool> {
    let locator = BusLocator {
        path: &unit_dbus_path_from_name(target),
        interface: "org.freedesktop.systemd1.Unit",
        ..BUS_SYSTEMD_MGR
    };
    let state: String = bus_get_property_value(bus, &locator, "ActiveState").map_err(|e| {
        log_error_synthetic!(
            e.errno(),
            "Failed to retrieve unit state: {}",
            e.bus_error_message()
        )
    })?;
    Ok(state == "inactive")
}

fn start_target(bus: &Bus, target: &str) -> Result {
    log_info!("Starting {target}");
    bus_call_method(bus, &BUS_SYSTEMD_MGR, "StartUnit", &(target, "isolate")).map_err(|e| {
        log_error_synthetic!(
            e.errno(),
            "Failed to start {target}: {}",
            e.bus_error_message()
        )
    })?;
    Ok(())
}

fn fork_wait(cmdline: &[&CStr]) -> Result<i32> {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    match pidref_safe_fork("(sulogin)", flags)? {
        ForkResult::Child(_) => {
            let Err(e) = execv(cmdline[0], cmdline);
            log_error_errno!(e, "Failed to execute {SULOGIN}");
            // SAFETY: the exit handlers are the parent's.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
        ForkResult::Parent(pidref) => {
            pidref_wait_for_terminate_and_check(Some(SULOGIN), &pidref, WaitFlags::LOG_ABNORMAL)
        }
    }
}

fn print_mode(mode: &OsStr) {
    let message = [
        b"You are in ",
        mode.as_bytes(),
        b" mode. After logging in, type \"journalctl -xb\" to view\n\
          system logs, \"systemctl reboot\" to reboot, or \"exit\"\n\
          to continue bootup.\n",
    ]
    .concat();
    let mut stdout = sd_basic::stdio::stdout();
    let _ = stdout.write_all(&message);
    let _ = stdout.flush();
}

/// Lets the system go on after the shell has ended. The errors are logged.
fn continue_boot() -> Result<bool> {
    let bus = bus_connect_system_systemd()
        .map_err(|e| log_warning_errno!(e, "Failed to get D-Bus connection"))?;
    let _close = Close(&bus);

    log_info!("Reloading system manager configuration.");
    bus_service_manager_reload(&bus)?;

    let target = if in_initrd() {
        SPECIAL_INITRD_TARGET
    } else {
        SPECIAL_DEFAULT_TARGET
    };
    if !target_is_inactive(&bus, target)? {
        log_warning!("{target} is not inactive. Please review the {target} setting.");
        return Ok(false);
    }
    start_target(&bus, target)?;
    Ok(true)
}

struct Close<'a>(&'a Bus);

impl Drop for Close<'_> {
    fn drop(&mut self) {
        self.0.flush_close();
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    print_mode(argv.get(1).map_or(OsStr::new(""), OsString::as_os_str));

    // The kernel option has the name of the environment variable, to express that it is not supported at the same level as
    // the regular ones.
    let force = getenv_bool("SYSTEMD_SULOGIN_FORCE") == Ok(true)
        || proc_cmdline_get_bool("SYSTEMD_SULOGIN_FORCE", ProcCmdlineFlags::empty())
            .unwrap_or_else(|e| {
                log_debug_errno!(
                    e,
                    "Failed to parse SYSTEMD_SULOGIN_FORCE from kernel command line, ignoring"
                );
                None
            })
            .unwrap_or(false);

    // With --force there is a login without a password if the root account is locked.
    let cmdline: &[&CStr] = if force {
        &[SULOGIN_C, c"--force"]
    } else {
        &[SULOGIN_C]
    };
    loop {
        let _ = fork_wait(cmdline);
        if continue_boot() == Ok(true) {
            return Ok(0);
        }
        log_warning!("Fallback to the single-user shell.");
    }
}

fn main() -> ExitCode {
    main_function(run)
}
