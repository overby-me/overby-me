//! `src/core/audit-fd.c`: the connection to the audit subsystem of the kernel.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Mutex, MutexGuard};

use sd_basic::capability_util::{CAP_AUDIT_WRITE, have_effective_cap};
use sd_basic::libaudit_util::{
    audit_log_user_avc_message as log_user_avc_message,
    audit_log_user_comm_message as log_user_comm_message, open_audit_fd_or_warn,
};
use sd_basic::{Errno, Result};

/// `None` before the first use. Once it failed it is not tried again.
static AUDIT_FD: Mutex<Option<Result<OwnedFd>>> = Mutex::new(None);

fn audit_fd() -> MutexGuard<'static, Option<Result<OwnedFd>>> {
    let mut fd = AUDIT_FD.lock().unwrap_or_else(|e| e.into_inner());
    fd.get_or_insert_with(|| {
        if have_effective_cap(CAP_AUDIT_WRITE) == Ok(true) {
            open_audit_fd_or_warn()
        } else {
            Err(Errno::EPERM)
        }
    });
    fd
}

/// Whether there is a connection, which is made if necessary.
pub fn get_core_audit_fd() -> Result {
    match &*audit_fd() {
        Some(Err(e)) => Err(*e),
        _ => Ok(()),
    }
}

pub fn close_core_audit_fd() {
    *audit_fd() = Some(Err(Errno::ECONNRESET));
}

/// Sends a message about ourselves. `kind` is `AUDIT_SERVICE_START` or the like.
pub fn audit_log_user_comm_message(kind: i32, message: &str, comm: &str, success: bool) -> Result {
    match &*audit_fd() {
        Some(Ok(fd)) => log_user_comm_message(fd.as_fd(), kind, message, comm, success),
        Some(Err(e)) => Err(*e),
        None => Err(Errno::EBADF),
    }
}

/// Sends a decision of SELinux. `kind` is `AUDIT_USER_AVC` or `AUDIT_USER_SELINUX_ERR`.
pub fn audit_log_user_avc_message(kind: i32, message: &str) -> Result {
    match &*audit_fd() {
        Some(Ok(fd)) => {
            log_user_avc_message(fd.as_fd(), kind, message, nix::unistd::getuid().as_raw())
        }
        Some(Err(e)) => Err(*e),
        None => Err(Errno::EBADF),
    }
}
