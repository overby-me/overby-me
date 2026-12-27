//! systemd-nsresourced: `src/nsresourced/nsresourced.c`. Hands out transient UID/GID ranges, cgroups and network interfaces
//! to user namespaces of unprivileged clients. The clients are served by workers, see nsresourcework.rs.

sd_basic::link_shared_library!();

mod nsresourced_manager;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::env_util::set_unset_env;
use sd_basic::{Errno, Result, log_error, log_error_errno};
use sd_daemon_shared::daemon::event_loop;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};

use nsresourced_manager::{manager_new, manager_startup};

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function_with_positive_failure() asks for this signature"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    if argv.len() != 1 {
        log_error!("This program takes no arguments.");
        return Err(Errno::EINVAL);
    }
    // Whether a UID is in use we would ask ourselves otherwise.
    set_unset_env(
        "SYSTEMD_BYPASS_USERDB",
        Some("io.systemd.NamespaceResource"),
        true,
    )
    .map_err(|e| log_error_errno!(e, "Failed to set $SYSTEMD_BYPASS_USERDB"))?;

    let mut m = manager_new().map_err(|e| log_error_errno!(e, "Could not create manager"))?;
    manager_startup(&mut m).map_err(|e| log_error_errno!(e, "Failed to start up daemon"))?;

    let _notify_stop = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    event_loop(&mut m).map_err(|e| log_error_errno!(e, "Event loop failed"))
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
