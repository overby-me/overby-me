use crate::errno::{errno_is_not_supported, errno_is_resource};
use crate::fd_util::fd_dup;
use crate::io_util::fd_wait_for_event;
use crate::parse_util::parse_pid;
use crate::pidfd_util::{
    PIDFD_THREAD, pidfd_get_inode_id, pidfd_get_inode_id_self_cached, pidfd_get_pid, pidfd_open,
    pidfd_send_signal, pidfd_verify_pid,
};
use crate::process_util::getpid_cached;
use crate::time::{USEC_INFINITY, Usec, now, usec_add, usec_sub_unsigned};
use crate::{Errno, Result};
use std::cell::Cell;
use std::cmp::Ordering;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

/// Requests that a process reference is taken from the context, e.g. the peer of a connection.
pub const PID_AUTOMATIC: libc::pid_t = libc::pid_t::MIN;

/// A reference to a process that survives the reuse of its PID, if the kernel has pidfds.
///
/// Unset references (and automatic ones) fail most operations with `ESRCH`, those marked as
/// remote, i.e. about another machine, with `EREMOTE`.
///
/// Cloning duplicates the descriptor; if we are out of descriptors the copy goes without.
/// Equality is `pidref_equal()`, hashing goes by the PID.
#[derive(Debug, Default)]
pub struct PidRef {
    pub pid: libc::pid_t,
    pub fd: Option<OwnedFd>,
    pub remote: bool,
    /// The inode number of the pidfd, 0 if it was not asked for yet.
    pub fd_id: Cell<u64>,
}

#[expect(
    clippy::declare_interior_mutable_const,
    reason = "every use of these constants is a new, independent value"
)]
impl PidRef {
    pub const NULL: PidRef = PidRef {
        pid: 0,
        fd: None,
        remote: false,
        fd_id: Cell::new(0),
    };
    pub const AUTOMATIC: PidRef = PidRef {
        pid: PID_AUTOMATIC,
        fd: None,
        remote: false,
        fd_id: Cell::new(0),
    };

    /// `PIDREF_MAKE_FROM_PID()`: does not acquire a pidfd, unlike [`pidref_set_pid`].
    pub const fn from_pid(pid: libc::pid_t) -> PidRef {
        PidRef {
            pid,
            fd: None,
            remote: false,
            fd_id: Cell::new(0),
        }
    }

    pub fn pidfd(&self) -> Option<BorrowedFd<'_>> {
        self.fd.as_ref().map(|fd| fd.as_fd())
    }

    /// `TAKE_PIDREF()`.
    pub fn take(&mut self) -> PidRef {
        std::mem::take(self)
    }

    /// The error every operation on an unset or remote reference returns.
    pub fn check_local(&self) -> Result {
        if !pidref_is_set(self) {
            Err(Errno::ESRCH)
        } else if pidref_is_remote(self) {
            Err(Errno::EREMOTE)
        } else {
            Ok(())
        }
    }
}

impl Clone for PidRef {
    fn clone(&self) -> PidRef {
        PidRef {
            pid: self.pid,
            fd: self.pidfd().and_then(|fd| fd_dup(fd).ok()),
            remote: self.remote,
            fd_id: self.fd_id.clone(),
        }
    }
}

impl PartialEq for PidRef {
    fn eq(&self, other: &PidRef) -> bool {
        pidref_equal(self, other)
    }
}

impl Eq for PidRef {}

impl std::hash::Hash for PidRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.pid.hash(state);
    }
}

pub fn pidref_is_set(pidref: &PidRef) -> bool {
    pidref.pid > 0
}

pub fn pidref_is_automatic(pidref: &PidRef) -> bool {
    pidref.pid == PID_AUTOMATIC
}

pub fn pidref_is_set_or_automatic(pidref: &PidRef) -> bool {
    pidref_is_set(pidref) || pidref_is_automatic(pidref)
}

pub fn pidref_is_remote(pidref: &PidRef) -> bool {
    pidref_is_set(pidref) && pidref.remote
}

/// `ENOMEDIUM` if there is no pidfd.
pub fn pidref_acquire_pidfd_id(pidref: &PidRef) -> Result {
    pidref.check_local()?;
    let fd = pidref.pidfd().ok_or(Errno::ENOMEDIUM)?;
    if pidref.fd_id.get() > 0 {
        return Ok(());
    }
    match pidfd_get_inode_id(fd) {
        Ok(id) => {
            pidref.fd_id.set(id);
            Ok(())
        }
        Err(e) => {
            if !errno_is_not_supported(e) {
                log_debug_errno!(
                    e,
                    "Failed to get inode number of pidfd for pid {}",
                    pidref.pid
                );
            }
            Err(e)
        }
    }
}

pub fn pidref_equal(a: &PidRef, b: &PidRef) -> bool {
    if std::ptr::eq(a, b) {
        return true;
    }
    if !pidref_is_set(a) || !pidref_is_set(b) {
        return pidref_is_set(a) == pidref_is_set(b);
    }
    if a.pid != b.pid || pidref_is_remote(a) != pidref_is_remote(b) {
        return false;
    }
    if pidref_is_remote(a) {
        if a.fd_id.get() == 0 || b.fd_id.get() == 0 {
            return true;
        }
    } else {
        // PID 1 cannot exit, hence there is only ever one.
        if a.pid == 1 || pidref_acquire_pidfd_id(a).is_err() || pidref_acquire_pidfd_id(b).is_err()
        {
            return true;
        }
    }
    a.fd_id.get() == b.fd_id.get()
}

/// The order `pidref_compare_func()` defines; it never acquires an ID.
pub fn pidref_compare_func(a: &PidRef, b: &PidRef) -> Ordering {
    pidref_is_set(a)
        .cmp(&pidref_is_set(b))
        .then(pidref_is_automatic(a).cmp(&pidref_is_automatic(b)))
        .then(pidref_is_remote(a).cmp(&pidref_is_remote(b)))
        .then(a.pid.cmp(&b.pid))
        .then(match (a.fd_id.get(), b.fd_id.get()) {
            (0, _) | (_, 0) => Ordering::Equal,
            (x, y) => x.cmp(&y),
        })
}

/// References a process by PID, 0 being ourselves. `flags` are those of pidfd_open().
pub fn pidref_set_pid_full(mut pid: libc::pid_t, flags: u32) -> Result<PidRef> {
    if pid < 0 {
        return Err(Errno::ESRCH);
    }
    let mut fd_id = 0;
    if pid == 0 {
        pid = getpid_cached();
        fd_id = pidfd_get_inode_id_self_cached().unwrap_or(0);
    }
    let fd = match pidfd_open(pid, flags) {
        Ok(fd) => Some(fd),
        // Out of descriptors, or a kernel that does not know the flag.
        Err(e) if errno_is_resource(e) || (e == Errno::EINVAL && flags & PIDFD_THREAD != 0) => None,
        Err(e) => return Err(log_debug_errno!(e, "Failed to open pidfd for pid {pid}")),
    };
    Ok(PidRef {
        pid,
        fd,
        remote: false,
        fd_id: Cell::new(fd_id),
    })
}

pub fn pidref_set_pid(pid: libc::pid_t) -> Result<PidRef> {
    pidref_set_pid_full(pid, 0)
}

pub fn pidref_set_self() -> Result<PidRef> {
    pidref_set_pid(0)
}

pub fn pidref_set_pidstr(pid: &str) -> Result<PidRef> {
    pidref_set_pid(parse_pid(pid)?)
}

/// `ESRCH` if the process with that PID is not the one with this pidfd ID, unless that is 0.
pub fn pidref_set_pid_and_pidfd_id(pid: libc::pid_t, pidfd_id: u64) -> Result<PidRef> {
    let n = pidref_set_pid(pid)?;
    if pidfd_id > 0 {
        pidref_acquire_pidfd_id(&n)?;
        if n.fd_id.get() != pidfd_id {
            return Err(Errno::ESRCH);
        }
    }
    Ok(n)
}

/// Duplicates the pidfd.
pub fn pidref_set_pidfd(fd: BorrowedFd) -> Result<PidRef> {
    match fd_dup(fd) {
        Ok(copy) => pidref_set_pidfd_consume(copy),
        Err(e) if errno_is_resource(e) => Ok(PidRef::from_pid(pidfd_get_pid(fd)?)),
        Err(e) => Err(e),
    }
}

/// Takes the pidfd over, closing it on failure.
pub fn pidref_set_pidfd_consume(fd: OwnedFd) -> Result<PidRef> {
    let pid = pidfd_get_pid(fd.as_fd())?;
    Ok(PidRef {
        pid,
        fd: Some(fd),
        remote: false,
        fd_id: Cell::new(0),
    })
}

/// The parent may exit, and its PID be reused, while we look.
pub fn pidref_set_parent() -> Result<PidRef> {
    let getppid = || nix::unistd::getppid().as_raw();
    let mut ppid = getppid();
    loop {
        let parent = pidref_set_pid(ppid)?;
        let now_ppid = getppid();
        if parent.fd.is_none() || now_ppid == ppid {
            return Ok(parent);
        }
        ppid = now_ppid;
    }
}

pub fn pidref_is_self(pidref: &PidRef) -> bool {
    if pidref.check_local().is_err() || pidref.pid != getpid_cached() {
        return false;
    }
    if pidref.pid == 1 || pidref_acquire_pidfd_id(pidref).is_err() {
        return true;
    }
    pidfd_get_inode_id_self_cached().map_or(true, |id| id == pidref.fd_id.get())
}

/// Like kill(), but negative PIDs, i.e. process groups, are `ESRCH`.
pub fn pidref_kill(pidref: &PidRef, sig: i32) -> Result {
    pidref.check_local()?;
    match pidref.pidfd() {
        Some(fd) => pidfd_send_signal(fd, sig, None, 0),
        // SAFETY: plain system call.
        None => Errno::result(unsafe { libc::kill(pidref.pid, sig) }).map(drop),
    }
}

pub fn pidref_kill_and_sigcont(pidref: &PidRef, sig: i32) -> Result {
    pidref_kill(pidref, sig)?;
    if !matches!(sig, libc::SIGCONT | libc::SIGKILL) {
        let _ = pidref_kill(pidref, libc::SIGCONT);
    }
    Ok(())
}

pub fn pidref_sigqueue(pidref: &PidRef, sig: i32, value: i32) -> Result {
    pidref.check_local()?;
    let sival = libc::sigval {
        sival_ptr: value as usize as *mut libc::c_void,
    };
    let Some(fd) = pidref.pidfd() else {
        // SAFETY: plain system call.
        return Errno::result(unsafe { libc::sigqueue(pidref.pid, sig, sival) }).map(drop);
    };

    /// The part of siginfo_t that rt_sigqueueinfo() looks at, on 64-bit and 32-bit alike.
    #[repr(C)]
    #[derive(Default)]
    struct Queue {
        signo: i32,
        errno: i32,
        code: i32,
        #[cfg(target_pointer_width = "64")]
        pad: i32,
        pid: libc::pid_t,
        uid: libc::uid_t,
        value: i32,
    }
    let q = Queue {
        signo: sig,
        code: libc::SI_QUEUE,
        pid: getpid_cached(),
        uid: nix::unistd::getuid().as_raw(),
        value,
        ..Default::default()
    };
    // SAFETY: made of numbers, which may be zero.
    let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: Queue is a prefix of siginfo_t.
    unsafe { (&raw mut si).cast::<Queue>().write(q) };
    pidfd_send_signal(fd, sig, Some(&si), 0)
}

/// To be called after reading from /proc/PID/: `ESRCH` if the PID was reused meanwhile. Returns
/// whether we can be sure, i.e. have a pidfd.
pub fn pidref_verify(pidref: &PidRef) -> Result<bool> {
    pidref.check_local()?;
    if pidref.pid == 1 {
        return Ok(true);
    }
    match pidref.pidfd() {
        None => Ok(false),
        Some(fd) => pidfd_verify_pid(fd, pidref.pid).map(|()| true),
    }
}

/// How a child ended, from `siginfo_t`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitStatus {
    pub pid: libc::pid_t,
    /// `CLD_EXITED`, `CLD_KILLED` or `CLD_DUMPED`.
    pub code: i32,
    /// The exit status, or the signal.
    pub status: i32,
}

/// waitid() with `WEXITED` and `options`. `None` if nothing changed (with `WNOHANG`).
pub fn waitid_status(
    idtype: libc::idtype_t,
    id: libc::id_t,
    options: i32,
) -> Result<Option<WaitStatus>> {
    // SAFETY: made of numbers, which may be zero.
    let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: there is room for the answer.
    Errno::result(unsafe { libc::waitid(idtype, id, &raw mut si, libc::WEXITED | options) })?;
    // SAFETY: waitid() has set the PID, or left the zero from above.
    let pid = unsafe { si.si_pid() };
    if pid == 0 {
        return Ok(None);
    }
    Ok(Some(WaitStatus {
        pid,
        code: si.si_code,
        // SAFETY: set along with the PID.
        status: unsafe { si.si_status() },
    }))
}

/// `ECHILD` if the process is not our child, `ETIMEDOUT` after the timeout, which needs a pidfd.
pub fn pidref_wait_for_terminate_full(pidref: &PidRef, timeout: Usec) -> Result<WaitStatus> {
    pidref.check_local()?;
    if pidref.pid == 1 || pidref_is_self(pidref) {
        return Err(Errno::ECHILD);
    }
    if pidref.fd.is_none() && timeout != USEC_INFINITY {
        return Err(Errno::ENOMEDIUM);
    }
    let ts = if timeout == USEC_INFINITY {
        USEC_INFINITY
    } else {
        usec_add(now(libc::CLOCK_MONOTONIC), timeout)
    };
    loop {
        if let (true, Some(fd)) = (ts != USEC_INFINITY, pidref.pidfd()) {
            let left = usec_sub_unsigned(ts, now(libc::CLOCK_MONOTONIC));
            if left == 0 {
                return Err(Errno::ETIMEDOUT);
            }
            match fd_wait_for_event(fd, libc::POLLIN, left) {
                Ok(0) => return Err(Errno::ETIMEDOUT),
                Err(Errno::EINTR) => continue,
                r => r?,
            };
        }
        let r = match pidref.pidfd() {
            Some(fd) => waitid_status(libc::P_PIDFD, fd.as_raw_fd() as libc::id_t, 0),
            None => waitid_status(libc::P_PID, pidref.pid as libc::id_t, 0),
        };
        match r {
            Err(Errno::EINTR) => {}
            r => return r?.ok_or(Errno::ECHILD),
        }
    }
}

pub fn pidref_wait_for_terminate(pidref: &PidRef) -> Result<WaitStatus> {
    pidref_wait_for_terminate_full(pidref, USEC_INFINITY)
}

/// Kills and reaps the process when dropped; `pidref_done_sigkill_wait()` and `_sigterm_wait()`.
#[derive(Debug)]
pub struct KillOnDrop {
    pub pidref: PidRef,
    pub signal: i32,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if pidref_is_set(&self.pidref) {
            let _ = pidref_kill(&self.pidref, self.signal);
            let _ = pidref_wait_for_terminate(&self.pidref);
        }
    }
}

#[cfg(test)]
#[path = "tests/pidref.rs"]
mod tests;
