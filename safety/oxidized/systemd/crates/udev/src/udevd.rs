//! `src/udev/udevd.c`

use std::ffi::OsString;
use std::mem::ManuallyDrop;

use nix::sys::stat::{Mode, umask};
use nix::unistd::{ForkResult, fork, mkdir};
use sd_basic::fd_util::make_null_stdio;
use sd_basic::label_util::mac_init;
use sd_basic::log::{LOG_DEBUG, log_get_max_level, log_setup};
use sd_basic::process_util::must_be_root;
use sd_basic::rlimit_util::rlimit_nofile_bump;
use sd_basic::terminal_util::terminal_detach_session;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_warning_errno};
use sd_shared::verbs::Cli;

use crate::udev_config::{Load, manager_load};
use crate::udev_manager::{Manager, manager_main};

/// See [`manager_load`] for `cli`.
pub fn run_udevd(cli: &Cli<()>, argv: Vec<OsString>) -> Result {
    log_setup();

    let mut manager = Manager::new()?;
    let Load::Run { daemonize } = manager_load(&mut manager, cli, argv)? else {
        return Ok(());
    };

    must_be_root()?;

    umask(Mode::from_bits_truncate(0o022));

    mac_init()?;

    // For pidfds and the like.
    let _ = rlimit_nofile_bump(None);

    match mkdir("/run/udev", Mode::from_bits_truncate(0o755)) {
        Err(e) if e != Errno::EEXIST => {
            return Err(log_error_errno!(e, "Failed to create /run/udev"));
        }
        _ => {}
    }

    crate::udev_builtin_blkid::preload();

    if daemonize {
        log_info!(
            "Starting systemd-udevd version {}",
            sd_basic::build::GIT_VERSION
        );

        if log_get_max_level() < LOG_DEBUG
            && let Err(e) = make_null_stdio()
        {
            log_warning_errno!(e, "Failed to redirect standard streams to /dev/null");
        }

        // SAFETY: there is one thread only.
        match unsafe { fork() }.map_err(|e| log_error_errno!(e, "Failed to fork daemon"))? {
            ForkResult::Parent { .. } => {
                // What the manager does when it is dropped is up to the child.
                let _undropped = ManuallyDrop::new(manager);
                return Ok(());
            }
            ForkResult::Child => terminal_detach_session(),
        }
    }

    manager_main(&mut manager)
}
