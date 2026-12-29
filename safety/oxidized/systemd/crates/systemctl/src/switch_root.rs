//! `src/systemctl/systemctl-switch-root.c`

use sd_basic::argv_util::argv_area;
use sd_basic::chase::{ChaseFlags, chase_and_stat};
use sd_basic::config::SYSTEMD_BINARY_PATH;
use sd_basic::initrd_util::in_initrd;
use sd_basic::path_util::{path_is_absolute, path_is_valid};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use sd_basic::signal_util::{default_signals, ignore_signals};
use sd_basic::stat_util::{path_is_root, stat_inode_same};
use sd_basic::string_util::strna;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_warning_errno,
};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_util::BusTransport;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::BusFocus;

/// Systemd spares processes whose argv[0] starts with "@" when it goes over to another root.
fn argv_mark_as_survivor() {
    if let Some((start, _)) = argv_area() {
        // SAFETY: the kernel says that argv[0] starts there, and nobody else looks at it now.
        unsafe { (start as *mut u8).write_volatile(b'@') };
    }
}

fn same_file_in_root(root: &str, a: &str, b: &str) -> Result<bool> {
    let stat = |path| chase_and_stat(path, Some(root), ChaseFlags::PREFIX_ROOT);
    Ok(stat_inode_same(&stat(a)?, &stat(b)?))
}

pub fn verb_switch_root(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let invalid = |message: String| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if c.transport != BusTransport::Local {
        return invalid("Cannot switch root remotely.".into());
    }
    if args.len() > 3 {
        return invalid("Too many arguments.".into());
    }

    let root = match args.get(1) {
        None => "/sysroot",
        Some(root) => {
            if !path_is_valid(root) {
                return invalid(format!("Invalid root path: {root}"));
            }
            if !path_is_absolute(root) {
                return invalid(format!("Root path is not absolute: {root}"));
            }
            let is_root = path_is_root(root).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to check if switch-root directory '{root}' is current root"
                )
            })?;
            if is_root {
                return invalid(format!("Cannot switch to current root directory: {root}"));
            }
            root
        }
    };
    if !in_initrd() {
        return invalid("Not in initrd, refusing switch-root operation.".into());
    }

    let init = match args.get(2) {
        Some(init) => Some(init.clone()),
        None => proc_cmdline_get_key("init", ProcCmdlineFlags::empty()).unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to parse /proc/cmdline");
            None
        }),
    };
    let mut init = init.filter(|i| !i.is_empty());
    if let Some(i) = &init {
        if !path_is_valid(i) {
            return invalid(format!("Invalid path to init binary: {i}"));
        }
        if !path_is_absolute(i) {
            return invalid(format!("Path to init binary is not absolute: {i}"));
        }
        // It does not have to be told to run itself.
        if same_file_in_root(root, SYSTEMD_BINARY_PATH, i).unwrap_or(false) {
            init = None;
        }
    }

    // Or else PID 1 kills us during the transition, and it looks as if it failed.
    argv_mark_as_survivor();

    let bus = c.acquire_bus(BusFocus::Manager)?;

    // If we do not exit fast enough the new instance terminates us, and the unit we are run by fails.
    if let Err(e) = ignore_signals(&[libc::SIGTERM]) {
        log_warning_errno!(e, "Failed to change disposition of SIGTERM to ignore");
    }

    log_debug!(
        "Switching root - root: {root}; init: {}",
        strna(init.as_deref())
    );
    bus_call_method(&bus, &BUS_SYSTEMD_MGR, "SwitchRoot", &(root, init)).map_err(|e| {
        let _ = default_signals(&[libc::SIGTERM]);
        log_error_errno_field!(e.errno(), "Failed to switch root: {e}")
    })?;
    Ok(0)
}
