//! The sending side of `sd-daemon` as most programs need it: they keep `$NOTIFY_SOCKET`.

use std::os::fd::RawFd;
use std::time::Duration;

use sd_basic::fd_util::borrow_fd;
use sd_basic::time::Usec;
use sd_basic::{Result, sd_daemon};

pub use sd_basic::sd_daemon::sd_booted;

/// Sends a message to `$NOTIFY_SOCKET`, on behalf of another process unless
/// `pid` is 0. Returns false if there is no such socket.
pub fn sd_pid_notify_with_fds(pid: libc::pid_t, state: &str, fds: &[RawFd]) -> Result<bool> {
    let fds: Vec<_> = fds
        .iter()
        // SAFETY: used for this call only, and the kernel reports a descriptor that is not open.
        .map(|fd| unsafe { borrow_fd(*fd) })
        .collect();
    sd_daemon::sd_pid_notify_with_fds(pid, false, state, &fds)
}

/// Waits until the service manager has handled everything sent so far.
pub fn sd_pid_notify_barrier(pid: libc::pid_t, timeout: Duration) -> Result<bool> {
    sd_daemon::sd_pid_notify_barrier(pid, false, timeout.as_micros() as Usec)
}

/// For status updates whose failure does not matter.
pub fn sd_notify(state: &str) {
    let _ = sd_daemon::sd_notify(false, state);
}
