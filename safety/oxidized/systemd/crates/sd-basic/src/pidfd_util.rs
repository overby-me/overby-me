use crate::fileio::get_proc_field;
use crate::parse_util::parse_pid;
use crate::process_util::getpid_cached;
use crate::{Errno, Result, errno};
use std::cell::Cell;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

pub const PIDFD_NONBLOCK: u32 = libc::O_NONBLOCK as u32;
/// Supported since kernel 6.9.
pub const PIDFD_THREAD: u32 = libc::O_EXCL as u32;

pub const PIDFD_INFO_PID: u64 = 1 << 0;
pub const PIDFD_INFO_CREDS: u64 = 1 << 1;
pub const PIDFD_INFO_CGROUPID: u64 = 1 << 2;
pub const PIDFD_INFO_EXIT: u64 = 1 << 3;
pub const PIDFD_INFO_COREDUMP: u64 = 1 << 4;
pub const PIDFD_INFO_SUPPORTED_MASK: u64 = 1 << 5;
pub const PIDFD_INFO_COREDUMP_SIGNAL: u64 = 1 << 6;
pub const PIDFD_INFO_COREDUMP_CODE: u64 = 1 << 7;

/// `struct pidfd_info`; `mask` says which members the kernel filled in.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PidfdInfo {
    pub mask: u64,
    pub cgroupid: u64,
    pub pid: u32,
    pub tgid: u32,
    pub ppid: u32,
    pub ruid: u32,
    pub rgid: u32,
    pub euid: u32,
    pub egid: u32,
    pub suid: u32,
    pub sgid: u32,
    pub fsuid: u32,
    pub fsgid: u32,
    pub exit_code: i32,
    pub coredump_mask: u32,
    pub coredump_signal: u32,
    pub coredump_code: u32,
    coredump_pad: u32,
    pub supported_mask: u64,
}

const PIDFS_IOCTL_MAGIC: u32 = 0xff;
const PIDFD_GET_INFO: libc::Ioctl =
    ((3u32 << 30) | ((size_of::<PidfdInfo>() as u32) << 16) | (PIDFS_IOCTL_MAGIC << 8) | 11)
        as libc::Ioctl;

/// Commands for [`pidfd_get_namespace`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PidfdNamespace {
    Cgroup = 1,
    Ipc = 2,
    Mnt = 3,
    Net = 4,
    Pid = 5,
    PidForChildren = 6,
    Time = 7,
    TimeForChildren = 8,
    User = 9,
    Uts = 10,
}

pub fn pidfd_open(pid: libc::pid_t, flags: u32) -> Result<OwnedFd> {
    // SAFETY: takes no pointers.
    let fd = Errno::result(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) })?;
    // SAFETY: the kernel just returned it, nobody else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

pub fn pidfd_send_signal(
    fd: BorrowedFd,
    sig: i32,
    info: Option<&libc::siginfo_t>,
    flags: u32,
) -> Result {
    let info = info.map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: info is NULL or a complete siginfo.
    Errno::result(unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig,
            info,
            flags,
        )
    })
    .map(drop)
}

/// A property of the kernel, but like upstream we find out with the first pidfd we see.
fn have_pidfs(fd: Option<BorrowedFd>) -> Result<bool> {
    const PID_FS_MAGIC: i64 = 0x5049_4446;
    thread_local!(static CACHE: Cell<Option<bool>> = const { Cell::new(None) });
    if let Some(b) = CACHE.get() {
        return Ok(b);
    }
    let own = match fd {
        Some(_) => None,
        None => Some(pidfd_open(getpid_cached(), 0)?),
    };
    let fd = fd.or(own.as_ref().map(|f| f.as_fd())).ok_or(Errno::EBADF)?;
    let b = nix::sys::statfs::fstatfs(fd)?.filesystem_type().0 as i64 == PID_FS_MAGIC;
    CACHE.set(Some(b));
    Ok(b)
}

/// Whether pidfds live in a file system of their own, which gives them unique inode numbers. The
/// argument, if any, must be a pidfd.
pub fn pidfd_check_pidfs(fd: Option<BorrowedFd>) -> Result<bool> {
    have_pidfs(fd)
}

/// `EOPNOTSUPP` if the kernel does not support this at all, `ENOPKG` if it lacks the namespace type.
pub fn pidfd_get_namespace(fd: BorrowedFd, ns: PidfdNamespace) -> Result<OwnedFd> {
    static SUPPORTED: AtomicBool = AtomicBool::new(true);
    if !SUPPORTED.load(Ordering::Relaxed) {
        return Err(Errno::EOPNOTSUPP);
    }
    let cmd = ((PIDFS_IOCTL_MAGIC << 8) | ns as u32) as libc::Ioctl;
    // SAFETY: the ioctl takes no argument and returns a new descriptor.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), cmd, 0) }) {
        // SAFETY: as above.
        Ok(nsfd) => Ok(unsafe { OwnedFd::from_raw_fd(nsfd) }),
        Err(Errno::ENOTTY | Errno::EINVAL) => {
            SUPPORTED.store(false, Ordering::Relaxed);
            Err(Errno::EOPNOTSUPP)
        }
        // The kernel's word for a namespace type it was built without.
        Err(Errno::EOPNOTSUPP) => Err(Errno::ENOPKG),
        Err(e) => Err(e),
    }
}

/// Asks for the fields in `mask`. `EOPNOTSUPP` before kernel 6.13.
pub fn pidfd_get_info(fd: BorrowedFd, mask: u64) -> Result<PidfdInfo> {
    static SUPPORTED: AtomicBool = AtomicBool::new(true);
    if !SUPPORTED.load(Ordering::Relaxed) {
        return Err(Errno::EOPNOTSUPP);
    }
    let mut info = PidfdInfo {
        mask,
        ..Default::default()
    };
    // SAFETY: the command encodes the size of the structure.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), PIDFD_GET_INFO, &raw mut info) }) {
        Ok(_) => Ok(info),
        Err(e) if errno::errno_is_not_supported(e) || e == Errno::EINVAL => {
            SUPPORTED.store(false, Ordering::Relaxed);
            Err(Errno::EOPNOTSUPP)
        }
        Err(e) => Err(e),
    }
}

/// `EOPNOTSUPP` if the kernel cannot be asked at all.
pub fn pidfd_info_mask_is_supported(mask: u64) -> Result<bool> {
    thread_local!(static CACHE: Cell<Option<u64>> = const { Cell::new(None) });
    let supported = match CACHE.get() {
        Some(m) => m,
        None => {
            let fd = pidfd_open(getpid_cached(), 0)?;
            let info = pidfd_get_info(fd.as_fd(), PIDFD_INFO_SUPPORTED_MASK)?;
            let m = if info.mask & info.supported_mask & PIDFD_INFO_SUPPORTED_MASK != 0 {
                info.supported_mask
            } else {
                // Older than 6.19: there is no telling whether the others work.
                PIDFD_INFO_PID | PIDFD_INFO_CREDS | PIDFD_INFO_CGROUPID
            };
            CACHE.set(Some(m));
            m
        }
    };
    Ok(supported & mask == mask)
}

fn pidfd_get_pid_fdinfo(fd: BorrowedFd) -> Result<libc::pid_t> {
    let p = match get_proc_field(&format!("/proc/self/fdinfo/{}", fd.as_raw_fd()), "Pid") {
        Err(Errno::ENOENT) => return Err(Errno::EBADF),
        // Not a pidfd.
        Err(Errno::ENODATA) => return Err(Errno::ENOTTY),
        r => r?,
    };
    match p.as_str() {
        // In a PID namespace we do not see.
        "0" => Err(Errno::EREMOTE),
        "-1" => Err(Errno::ESRCH),
        p => parse_pid(p),
    }
}

/// `EBADF`: descriptor invalid. `ESRCH`: process already reaped. Kernels before 6.13 also
/// distinguish `ENOTTY` (not a pidfd), `EREMOTE` (process in a foreign PID namespace) and
/// `ENOSYS` (no /proc/).
pub fn pidfd_get_pid(fd: BorrowedFd) -> Result<libc::pid_t> {
    match pidfd_get_info(fd, PIDFD_INFO_PID) {
        Err(Errno::EOPNOTSUPP) => pidfd_get_pid_fdinfo(fd),
        r => Ok(r?.pid as libc::pid_t),
    }
}

pub fn pidfd_verify_pid(fd: BorrowedFd, pid: libc::pid_t) -> Result {
    if pidfd_get_pid(fd)? == pid {
        Ok(())
    } else {
        Err(Errno::ESRCH)
    }
}

/// `EADDRNOTAVAIL` if the parent is not in our PID namespace.
pub fn pidfd_get_ppid(fd: BorrowedFd) -> Result<libc::pid_t> {
    match pidfd_get_info(fd, PIDFD_INFO_PID)?.ppid {
        0 => Err(Errno::EADDRNOTAVAIL),
        ppid => Ok(ppid as libc::pid_t),
    }
}

/// The real user ID.
pub fn pidfd_get_uid(fd: BorrowedFd) -> Result<libc::uid_t> {
    Ok(pidfd_get_info(fd, PIDFD_INFO_CREDS)?.ruid)
}

pub fn pidfd_get_cgroupid(fd: BorrowedFd) -> Result<u64> {
    Ok(pidfd_get_info(fd, PIDFD_INFO_CGROUPID)?.cgroupid)
}

/// Unique for the lifetime of the system, unlike the PID. `EOPNOTSUPP` before kernel 6.9.
pub fn pidfd_get_inode_id(fd: BorrowedFd) -> Result<u64> {
    if !have_pidfs(Some(fd))? {
        return Err(Errno::EOPNOTSUPP);
    }
    // The file handle upstream prefers has the same number; it matters for 32-bit ino_t only.
    if size_of::<libc::ino_t>() != 8 {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(nix::sys::stat::fstat(fd)?.st_ino as u64)
}

thread_local!(static SELF_ID: Cell<Option<(libc::pid_t, Result<u64>)>> = const { Cell::new(None) });

/// To be called in the child after fork or clone: PID 1 of a new PID namespace that was forked by
/// PID 1 cannot be told apart by its PID.
pub fn reset_cached_pidfd_id() {
    SELF_ID.set(None);
}

pub fn pidfd_get_inode_id_self_cached() -> Result<u64> {
    let pid = getpid_cached();
    match SELF_ID.get() {
        Some((p, Ok(id))) if p == pid => return Ok(id),
        Some((_, Err(e))) => return Err(e),
        _ => {}
    }
    let fd = pidfd_open(pid, 0)?;
    match pidfd_get_inode_id(fd.as_fd()) {
        Ok(id) => {
            SELF_ID.set(Some((pid, Ok(id))));
            Ok(id)
        }
        Err(e) if errno::errno_is_not_supported(e) => {
            SELF_ID.set(Some((pid, Err(Errno::EOPNOTSUPP))));
            Err(Errno::EOPNOTSUPP)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "tests/pidfd_util.rs"]
mod tests;
