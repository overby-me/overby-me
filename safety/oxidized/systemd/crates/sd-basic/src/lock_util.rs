use crate::fd_util::{AT_FDCWD, fd_reopen};
use crate::fs_util::{XOpenFlags, xopenat_lock_full};
use crate::path_util::path_split_prefix_filename;
use crate::pidref::{KillOnDrop, pidref_wait_for_terminate_full};
use crate::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use crate::time::{USEC_INFINITY, Usec};
use crate::{Errno, Result};
use nix::fcntl::OFlag;
use nix::unistd::UnlinkatFlags;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockType {
    None,
    Bsd,
    Posix,
    /// Open file description locks.
    Unposix,
}

/// Holds the lock until dropped, and then removes the file if nobody else uses it.
#[derive(Debug)]
pub struct LockFile {
    dir_fd: OwnedFd,
    path: String,
    fd: OwnedFd,
    operation: i32,
}

impl LockFile {
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let shared = self.operation & !libc::LOCK_NB == libc::LOCK_SH;
        if !shared || unposix_lock(self.fd.as_fd(), libc::LOCK_EX | libc::LOCK_NB).is_ok() {
            let _ =
                nix::unistd::unlinkat(&self.dir_fd, self.path.as_str(), UnlinkatFlags::NoRemoveDir);
        }
    }
}

/// `EBUSY` if somebody else has the lock and `operation` includes `LOCK_NB`.
pub fn make_lock_file_at(dir_fd: BorrowedFd, p: &str, operation: i32) -> Result<LockFile> {
    if p.is_empty() {
        return Err(Errno::EINVAL);
    }
    let dfd = fd_reopen(
        dir_fd,
        OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_DIRECTORY,
    )?;
    let fd = xopenat_lock_full(
        dfd.as_fd(),
        p,
        OFlag::O_CREAT | OFlag::O_RDWR | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        XOpenFlags::empty(),
        0o600,
        LockType::Unposix,
        operation,
    )
    .map_err(|e| if e == Errno::EAGAIN { Errno::EBUSY } else { e })?;
    Ok(LockFile {
        dir_fd: dfd,
        path: p.into(),
        fd,
        operation,
    })
}

pub fn make_lock_file(p: &str, operation: i32) -> Result<LockFile> {
    make_lock_file_at(AT_FDCWD, p, operation)
}

/// Locks `.#name.lck` next to the file.
pub fn make_lock_file_for(p: &str, operation: i32) -> Result<LockFile> {
    let (dn, name, _) = path_split_prefix_filename(p)?;
    let dn = dn.map_or(String::new(), |dn| dn + "/");
    make_lock_file(&format!("{dn}.#{name}.lck"), operation)
}

fn fcntl_lock(fd: BorrowedFd, operation: i32, ofd: bool) -> Result {
    let nonblocking = operation & libc::LOCK_NB != 0;
    let cmd = match (ofd, nonblocking) {
        (true, true) => libc::F_OFD_SETLK,
        (true, false) => libc::F_OFD_SETLKW,
        (false, true) => libc::F_SETLK,
        (false, false) => libc::F_SETLKW,
    };
    let kind = match operation & !libc::LOCK_NB {
        libc::LOCK_EX => libc::F_WRLCK,
        libc::LOCK_SH => libc::F_RDLCK,
        libc::LOCK_UN => libc::F_UNLCK,
        _ => return Err(Errno::EINVAL),
    };
    let lock = libc::flock {
        l_type: kind as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: the structure outlives the call.
    match Errno::result(unsafe { libc::fcntl(fd.as_raw_fd(), cmd, &raw const lock) }) {
        // The same thing according to POSIX. If we block it comes from an LSM though.
        Err(Errno::EACCES) if nonblocking => Err(Errno::EAGAIN),
        r => r.map(drop),
    }
}

pub fn posix_lock(fd: BorrowedFd, operation: i32) -> Result {
    fcntl_lock(fd, operation, false)
}

/// Upstream's `CLEANUP_POSIX_UNLOCK()`: gives up a lock of [`posix_lock`] when dropped.
pub struct PosixLockGuard<'a>(BorrowedFd<'a>);

impl<'a> PosixLockGuard<'a> {
    pub fn new(fd: BorrowedFd<'a>, operation: i32) -> Result<Self> {
        posix_lock(fd, operation)?;
        Ok(Self(fd))
    }
}

impl Drop for PosixLockGuard<'_> {
    fn drop(&mut self) {
        let _ = posix_lock(self.0, libc::LOCK_UN);
    }
}

pub fn unposix_lock(fd: BorrowedFd, operation: i32) -> Result {
    fcntl_lock(fd, operation, true)
}

pub fn lock_generic(fd: BorrowedFd, kind: LockType, operation: i32) -> Result {
    match kind {
        LockType::None => Ok(()),
        // SAFETY: takes no pointers.
        LockType::Bsd => Errno::result(unsafe { libc::flock(fd.as_raw_fd(), operation) }).map(drop),
        LockType::Posix => posix_lock(fd, operation),
        LockType::Unposix => unposix_lock(fd, operation),
    }
}

/// `ETIMEDOUT` if the lock could not be acquired in time. The kernel knows no timeouts for this,
/// so a child process takes the lock, which works since BSD and open file description locks belong
/// to the descriptor. POSIX locks belong to the process: `EOPNOTSUPP`.
pub fn lock_generic_with_timeout(
    fd: BorrowedFd,
    kind: LockType,
    operation: i32,
    timeout: Usec,
) -> Result {
    match kind {
        LockType::None => return Ok(()),
        LockType::Posix => return Err(Errno::EOPNOTSUPP),
        LockType::Bsd | LockType::Unposix => {}
    }

    let nonblocking = if timeout == USEC_INFINITY {
        0
    } else {
        libc::LOCK_NB
    };
    match lock_generic(fd, kind, operation | nonblocking) {
        Err(Errno::EAGAIN) if timeout != 0 && operation & libc::LOCK_NB == 0 => {}
        r => return r,
    }

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let pidref = match pidref_safe_fork("(sd-flock)", flags)
        .map_err(|e| log_error_errno!(e, "Failed to flock block device in child process"))?
    {
        ForkResult::Child(_) => {
            let r = lock_generic(fd, kind, operation)
                .map_err(|e| log_error_errno!(e, "Unable to get an exclusive lock on the device"));
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(r.is_err().into()) }
        }
        ForkResult::Parent(pidref) => pidref,
    };
    // Killed if it takes too long.
    let mut child = KillOnDrop {
        pidref,
        signal: libc::SIGKILL,
    };
    let status = pidref_wait_for_terminate_full(&child.pidref, timeout)?;
    child.pidref.take();
    if status.code == libc::CLD_EXITED && status.status == libc::EXIT_SUCCESS {
        Ok(())
    } else {
        Err(Errno::EPROTO)
    }
}

#[cfg(test)]
#[path = "tests/lock_util.rs"]
mod tests;
