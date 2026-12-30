//! Upstream's `async.c`: operations that may block, done in child processes. Threads are out of the
//! question in PID 1.

use crate::fd_util::safe_close;
use crate::pidref::PidRef;
use crate::process_util::{
    ForkFlags, ForkResult, is_reaper_process, pidref_safe_fork, pidref_safe_fork_full, raw_clone,
};
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::{Errno, Result};
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};

const FLAGS: ForkFlags = ForkFlags::RESET_SIGNALS.union(ForkFlags::CLOSE_ALL_FDS);

fn exit(status: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(status) }
}

fn sync(flags: ForkFlags) -> Result<PidRef> {
    match pidref_safe_fork("(sd-sync)", flags)? {
        ForkResult::Parent(pidref) => Ok(pidref),
        ForkResult::Child(_) => {
            nix::unistd::sync();
            exit(libc::EXIT_SUCCESS)
        }
    }
}

/// Starts writing everything to disk. Nobody needs to wait for the child.
pub fn asynchronous_sync() -> Result {
    sync(FLAGS | ForkFlags::DETACH).map(drop)
}

/// Like [`asynchronous_sync`], but the caller has to wait for the child.
pub fn asynchronous_sync_pidref() -> Result<PidRef> {
    sync(FLAGS)
}

/// `fsync()` in a child process that the caller has to wait for.
pub fn asynchronous_fsync(fd: BorrowedFd<'_>) -> Result<PidRef> {
    let mut except_fds = [fd.as_raw_fd()];
    match pidref_safe_fork_full("(sd-fsync)", None, &mut except_fds, FLAGS)? {
        ForkResult::Parent(pidref) => Ok(pidref),
        ForkResult::Child(_) => {
            let _ = nix::unistd::fsync(fd);
            exit(libc::EXIT_SUCCESS)
        }
    }
}

/// Runs in a child that shares the descriptor table but not the locks of the allocator, so it must
/// not allocate.
///
/// # Safety
/// The parent has given up the descriptor.
unsafe fn close_child(fd: RawFd, need_double_fork: bool) -> ! {
    // SAFETY: the name is a string literal and ends with a NUL.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"(sd-close)".as_ptr()) };
    // The inner child is reparented to whoever reaps orphans, who learns through SIGCHLD.
    if !need_double_fork
        || !matches!(raw_clone(libc::SIGCHLD | libc::CLONE_FILES), Ok(pid) if pid > 0)
    {
        // SAFETY: nobody else closes it.
        unsafe { libc::close(fd) };
    }
    exit(libc::EXIT_SUCCESS)
}

/// Closes without ever blocking. Falls back to closing right here.
pub fn asynchronous_close(fd: OwnedFd) {
    let fd = fd.into_raw_fd();
    // If orphans come to us anyway there is no need for one more process.
    let need_double_fork = !is_reaper_process().unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Cannot determine if we are a reaper process, assuming we are not"
        );
        false
    });
    match raw_clone(libc::CLONE_FILES | if need_double_fork { 0 } else { libc::SIGCHLD }) {
        // SAFETY: it was given to us.
        Err(_) => unsafe { safe_close(fd) },
        // SAFETY: we do nothing with it any more, and the child is the only one to close it.
        Ok(0) => unsafe { close_child(fd, need_double_fork) },
        // Without a signal on exit only __WCLONE finds it.
        Ok(pid) if need_double_fork => loop {
            // SAFETY: waits for the child from above, without asking for its status.
            let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::__WCLONE) };
            if r >= 0 || Errno::last() != Errno::EINTR {
                break;
            }
        },
        Ok(_) => {}
    }
}

pub fn asynchronous_close_many(fds: impl IntoIterator<Item = OwnedFd>) {
    fds.into_iter().for_each(asynchronous_close);
}

/// Removes a tree in the background, best effort.
pub fn asynchronous_rm_rf(p: &str, flags: RemoveFlags) -> Result {
    match pidref_safe_fork("(sd-rmrf)", FLAGS | ForkFlags::DETACH)? {
        ForkResult::Parent(_) => Ok(()),
        ForkResult::Child(_) => {
            // Leaves more time during shutdown: this is only killed with the final SIGKILL.
            let mut ss = nix::sys::signal::SigSet::empty();
            ss.add(nix::sys::signal::Signal::SIGTERM);
            let _ = ss.thread_block();
            if let Err(e) = rm_rf(p, flags) {
                log_debug_errno!(e, "Failed to rm -rf '{p}', ignoring");
                exit(libc::EXIT_FAILURE)
            }
            exit(libc::EXIT_SUCCESS)
        }
    }
}

#[cfg(test)]
#[path = "tests/async_util.rs"]
mod tests;
