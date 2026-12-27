//! systemd-userdbd: `src/userdb/userdbd.c`. Answers lookups of users and groups by asking all services that know some, NSS and
//! the drop-in directories. That can block, so it is done in a pool of worker processes, see userwork.rs.
//!
//! The service `io.systemd.Multiplexer` has all records, `io.systemd.NameServiceSwitch` those of NSS and
//! `io.systemd.DropIn` those from files.

sd_basic::link_shared_library!();

mod userdbd_manager;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::env_util::set_unset_env;
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::daemon::event_loop;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};

use userdbd_manager::{manager_new, manager_startup};

/// So that the lookups of the workers do not come back to us.
const BYPASS: &str = "io.systemd.NameServiceSwitch:io.systemd.Multiplexer:io.systemd.DropIn";

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type main_function() asks for"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    if argv.len() != 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    set_unset_env("SYSTEMD_BYPASS_USERDB", Some(BYPASS), true)
        .map_err(|e| log_error_errno!(e, "Failed to set $SYSTEMD_BYPASS_USERDB"))?;

    let mut m = manager_new().map_err(|e| log_error_errno!(e, "Could not create manager"))?;
    manager_startup(&mut m).map_err(|e| log_error_errno!(e, "Failed to start up daemon"))?;

    let _notify_stop = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    event_loop(&mut m).map_err(|e| log_error_errno!(e, "Event loop failed"))
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
