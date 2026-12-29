//! `src/basic/constants.h`

use crate::config::{DEFAULT_TIMEOUT_SEC, DEFAULT_USER_TIMEOUT_SEC, LIBDIR, PREFIX_IS_USR};
use crate::path_util::path_join;
use crate::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec};

pub const DEFAULT_RESTART_USEC: Usec = 100 * USEC_PER_MSEC;

/// Many different things, but also starting and stopping units.
pub const DEFAULT_TIMEOUT_USEC: Usec = DEFAULT_TIMEOUT_SEC as Usec * USEC_PER_SEC;
/// Starting and stopping units of users.
pub const DEFAULT_USER_TIMEOUT_USEC: Usec = DEFAULT_USER_TIMEOUT_SEC as Usec * USEC_PER_SEC;
/// For the user to confirm on the console.
pub const DEFAULT_CONFIRM_USEC: Usec = 30 * USEC_PER_SEC;
/// Generators run again, which have `DEFAULT_TIMEOUT_USEC`, and everything else needs time, too.
pub const DAEMON_RELOAD_TIMEOUT_SEC: Usec = DEFAULT_TIMEOUT_USEC * 2;

pub const DEFAULT_START_LIMIT_INTERVAL: Usec = 10 * USEC_PER_SEC;
pub const DEFAULT_START_LIMIT_BURST: u32 = 5;

/// When services that exit on idle do so. Less than the watchdog timeout, or else its pings would
/// keep the loop busy.
pub const DEFAULT_EXIT_USEC: Usec = 30 * USEC_PER_SEC;

/// For the sysctl net.unix.max_dgram_qlen.
pub const DEFAULT_UNIX_MAX_DGRAM_QLEN: u32 = 512;

pub const SIGNALS_CRASH_HANDLER: [i32; 6] = [
    libc::SIGSEGV,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGBUS,
    libc::SIGQUIT,
    libc::SIGABRT,
];
pub const SIGNALS_IGNORE: [i32; 1] = [libc::SIGPIPE];

pub const NOTIFY_FD_MAX: usize = 768;
pub const NOTIFY_BUFFER_MAX: usize = libc::PIPE_BUF;

/// Where configuration is searched for, by priority.
pub const CONF_PATHS: &[&str] = if PREFIX_IS_USR {
    &["/etc", "/run", "/usr/local/lib", "/usr/lib"]
} else {
    &["/etc", "/run", "/usr/local/lib", "/usr/lib", LIBDIR]
};

/// `CONF_PATHS_STRV()`: a subdirectory of all of [`CONF_PATHS`].
pub fn conf_paths(suffix: &str) -> Vec<String> {
    CONF_PATHS.iter().map(|p| path_join(&[p, suffix])).collect()
}

/// For PID 1 itself, not inherited by its children.
pub const HIGH_RLIMIT_MEMLOCK: u64 = 1024 * 1024 * 64;
/// The kernel's default since 5.16.
pub const DEFAULT_RLIMIT_MEMLOCK: u64 = 1024 * 1024 * 8;

/// Where PID 1 listens for subscriptions of systemd-oomd to changes of ManagedOOM settings.
pub const VARLINK_PATH_MANAGED_OOM_SYSTEM: &str = "/run/systemd/io.systemd.ManagedOOM";
/// Where systemd-oomd listens for reports of user managers about them.
pub const VARLINK_PATH_MANAGED_OOM_USER: &str = "/run/systemd/oom/io.systemd.ManagedOOM";
pub const VARLINK_PATH_MACHINED_USERDB: &str = "/run/systemd/userdb/io.systemd.Machine";
pub const VARLINK_PATH_MACHINED_RESOLVE_HOOK: &str = "/run/systemd/resolve.hook/io.systemd.Machine";
pub const VARLINK_DIR_OOMD_PREKILL_HOOK: &str = "/run/systemd/oomd.prekill.hook/";
pub const VARLINK_DIR_SYSUPDATE_NOTIFY_HOOK: &str = "/run/systemd/sysupdate/notify/";

/// Older kernels are not supported.
pub const KERNEL_BASELINE_VERSION: &str = "5.14";
