//! systemd-driver-host, the only program that loads drivers in C if `$SYSTEMD_OPTION_DRIVERS` is `process`.

use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Result};
use std::os::unix::ffi::OsStrExt;
use std::process::Command;
use std::time::Duration;

use sd_basic::config::SYSTEMD_DRIVER_HOST_PATH;
use sd_basic::dlfcn_util::dlopen_blocked;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::log::{log_get_max_level, log_get_target, log_level_to_string};
use sd_basic::time::{USEC_INFINITY, parse_sec_fix_0};
use sd_basic::{log_debug, log_debug_errno, log_warning_errno};

use crate::{Connection, Ending};

/// What a driver has to do by itself, on a slow bus or a network
const LIMIT: Duration = Duration::from_secs(90);
/// The same where somebody may have to touch the token, or to enter a PIN on its pad or in a dialog of the driver. To make a key may take a TPM
/// as long, says the kernel's driver.
const LIMIT_WITH_USER: Duration = Duration::from_secs(300);

/// A driver that has not answered after this is taken for one that hangs. `$SYSTEMD_DRIVER_TIMEOUT_SEC` stands in for both, and 0 for no limit.
pub fn limit(with_user: bool) -> Duration {
    let default = if with_user { LIMIT_WITH_USER } else { LIMIT };
    let Some(e) = secure_getenv("SYSTEMD_DRIVER_TIMEOUT_SEC") else {
        return default;
    };
    match parse_sec_fix_0(&e) {
        Ok(USEC_INFINITY) => Duration::MAX,
        Ok(usec) => Duration::from_micros(usec),
        Err(e) => {
            log_debug_errno!(e, "Failed to parse $SYSTEMD_DRIVER_TIMEOUT_SEC, ignoring");
            default
        }
    }
}

/// Passwords, and what service managers tell the program that they have started. Everything else stays: nobody knows which variables a driver
/// reads.
fn is_ours(name: &OsStr) -> bool {
    const NAMES: [&str; 13] = [
        "CREDENTIALS_DIRECTORY",
        "ENCRYPTED_CREDENTIALS_DIRECTORY",
        "FDSTORE",
        "INVOCATION_ID",
        "JOURNAL_STREAM",
        "MAINPID",
        "MANAGERPID",
        "MANAGERPIDFDID",
        "NEWPASSWORD",
        "NEWPIN",
        "NOTIFY_SOCKET",
        "PASSWORD",
        "PIN",
    ];
    const PREFIXES: [&str; 4] = ["LISTEN_", "MEMORY_PRESSURE_", "SYSTEMD_", "WATCHDOG_"];
    let name = name.as_bytes();
    NAMES.iter().any(|n| n.as_bytes() == name)
        || PREFIXES.iter().any(|p| name.starts_with(p.as_bytes()))
}

fn environment() -> impl Iterator<Item = (OsString, OsString)> {
    let ours = [
        (
            "SYSTEMD_LOG_LEVEL",
            log_level_to_string(log_get_max_level()),
        ),
        ("SYSTEMD_LOG_TARGET", Some(log_get_target().as_str())),
    ];
    std::env::vars_os()
        .filter(|(name, _)| !is_ours(name))
        .chain(
            ours.into_iter()
                .filter_map(|(n, v)| Some((n.into(), v?.into()))),
        )
}

/// Starts it, for the drivers that the arguments name. It says nothing before it is asked something.
pub fn start(arguments: &[&OsStr]) -> Result<Connection> {
    if dlopen_blocked() {
        log_debug!(
            "Refusing to start {SYSTEMD_DRIVER_HOST_PATH}, as loading further dlopen() modules has been blocked."
        );
        return Err(ErrorKind::PermissionDenied.into());
    }
    let program = secure_getenv("SYSTEMD_DRIVER_HOST_PATH")
        .unwrap_or_else(|| SYSTEMD_DRIVER_HOST_PATH.to_owned());
    let mut command = Command::new(&program);
    command.args(arguments).env_clear().envs(environment());
    Connection::execute(command, Ending::Kill).inspect_err(|e| {
        log_warning_errno!(
            errno_of(e),
            "Failed to execute {program}, which drivers for tokens and TPMs need"
        );
    })
}

#[cfg(test)]
#[path = "tests/host.rs"]
mod tests;
