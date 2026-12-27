//! `src/shared/nss-util.[ch]`, as far as it is not about host names: what all modules of glibc's name service switch need.
//!
//! They run in any process that looks something up. So they must not print anything, must not leave a trace in the state of
//! the process (`errno`, signals), and a panic must not leave them.

use std::ffi::c_int;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;

use sd_basic::log::{log_parse_environment_variables, log_set_max_level_from_string};
use sd_basic::log_warning_errno;
use sd_basic::signal_util::BlockSignals;

/// `enum nss_status`
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NssStatus {
    TryAgain = -2,
    Unavail = -1,
    NotFound = 0,
    Success = 1,
}

fn log_setup_nss() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Of our copy of the standard library only.
        std::panic::set_hook(Box::new(|_| ()));
        log_parse_environment_variables();
        if let Ok(level) = std::env::var("SYSTEMD_NSS_LOG_LEVEL")
            && let Err(e) = log_set_max_level_from_string(&level)
        {
            log_warning_errno!(e, "Failed to parse NSS log level '{level}', ignoring");
        }
    });
}

/// Handlers of the process shall not run in the middle of this, and children we have are not its.
const BLOCKED_SIGNALS: [c_int; 12] = [
    libc::SIGALRM,
    libc::SIGVTALRM,
    libc::SIGPIPE,
    libc::SIGCHLD,
    libc::SIGTSTP,
    libc::SIGIO,
    libc::SIGHUP,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGPROF,
    libc::SIGURG,
    libc::SIGWINCH,
];

/// `NSS_ENTRYPOINT_BEGIN` and `PROTECT_ERRNO`: runs `f` without leaving a trace in the process. `None` if it panicked.
pub fn nss_protected<T>(f: impl FnOnce() -> T) -> Option<T> {
    // SAFETY: it has no conditions.
    let errno = unsafe { libc::__errno_location() };
    // SAFETY: a variable of the calling thread, which is this one.
    let saved = unsafe { *errno };
    let r = catch_unwind(AssertUnwindSafe(|| {
        log_setup_nss();
        let _blocked = BlockSignals::new(&BLOCKED_SIGNALS).ok();
        f()
    }));
    // SAFETY: as above.
    unsafe { *errno = saved };
    r.ok()
}
