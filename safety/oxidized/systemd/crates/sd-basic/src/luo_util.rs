//! The live update orchestrator, <https://docs.kernel.org/userspace-api/liveupdate.html>. Only one
//! process can have /dev/liveupdate open. It creates named sessions and adds descriptors to them,
//! which are found again after a kexec by the name of the session and a token.

use crate::errno::errno_is_ioctl_not_supported;
use crate::fd_util::{fd_cloexec, fd_get_path, fdname_is_valid};
use crate::filesystems::ANON_INODE_FS_MAGIC;
use crate::ioctl::{PointerRequest, ioctl_ptr};
use crate::stat_util::fd_is_fs_type;
use crate::string_util::{StringSafeFlags, string_is_safe};
use crate::{Errno, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// The session of the manager itself.
pub const LUO_SESSION_NAME: &str = "systemd";
/// The token of the JSON document that says what the other tokens in our session are.
pub const LUO_MAPPING_INDEX: u64 = 0;
pub const LUO_PROTOCOL_VERSION: u64 = 1;

pub const LIVEUPDATE_SESSION_NAME_LENGTH: usize = 64;

/// # Safety
/// The arguments of this call, all of which begin with their size.
const unsafe fn io<T>(nr: libc::Ioctl) -> PointerRequest<T> {
    // SAFETY: passed on to the caller.
    unsafe { PointerRequest::new(0xBA << 8 | nr) }
}

// SAFETY: these are the arguments.
const CREATE_SESSION: PointerRequest<NameArgs> = unsafe { io(0x00) };
// SAFETY: as above.
const RETRIEVE_SESSION: PointerRequest<NameArgs> = unsafe { io(0x01) };
// SAFETY: as above.
const SESSION_PRESERVE_FD: PointerRequest<FdArgs> = unsafe { io(0x40) };
// SAFETY: as above.
const SESSION_RETRIEVE_FD: PointerRequest<FdArgs> = unsafe { io(0x41) };
// SAFETY: as above.
const SESSION_FINISH: PointerRequest<FinishArgs> = unsafe { io(0x42) };
// SAFETY: as above.
const SESSION_GET_NAME: PointerRequest<NameArgs> = unsafe { io(0x43) };

/// The arguments of the calls with a name, where `fd` is reserved for the one that returns it.
#[repr(C)]
struct NameArgs {
    size: u32,
    fd: i32,
    name: [u8; LIVEUPDATE_SESSION_NAME_LENGTH],
}

#[repr(C, align(8))]
struct FdArgs {
    size: u32,
    fd: i32,
    token: u64,
}

#[repr(C)]
struct FinishArgs {
    size: u32,
    reserved: u32,
}

/// # Safety
/// The kernel has to have returned this descriptor to us just now.
unsafe fn own(fd: RawFd) -> Result<OwnedFd> {
    if fd < 0 {
        return Err(Errno::EBADF);
    }
    // SAFETY: see above.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn luo_open_device() -> Result<OwnedFd> {
    let flags = nix::fcntl::OFlag::O_RDWR | nix::fcntl::OFlag::O_CLOEXEC;
    nix::fcntl::open("/dev/liveupdate", flags, nix::sys::stat::Mode::empty())
}

fn session_by_name(
    device_fd: BorrowedFd<'_>,
    request: PointerRequest<NameArgs>,
    name: &str,
) -> Result<OwnedFd> {
    let mut args = NameArgs {
        size: size_of::<NameArgs>() as u32,
        fd: -1,
        name: [0; LIVEUPDATE_SESSION_NAME_LENGTH],
    };
    // The name is terminated.
    if name.len() >= args.name.len() {
        return Err(Errno::ENAMETOOLONG);
    }
    args.name[..name.len()].copy_from_slice(name.as_bytes());
    ioctl_ptr(device_fd, request, &mut args)?;
    // SAFETY: that is what the call is for.
    unsafe { own(args.fd) }
}

pub fn luo_create_session(device_fd: BorrowedFd<'_>, name: &str) -> Result<OwnedFd> {
    session_by_name(device_fd, CREATE_SESSION, name)
}

/// After the kexec.
pub fn luo_retrieve_session(device_fd: BorrowedFd<'_>, name: &str) -> Result<OwnedFd> {
    session_by_name(device_fd, RETRIEVE_SESSION, name)
}

pub fn luo_session_preserve_fd(
    session_fd: BorrowedFd<'_>,
    fd: BorrowedFd<'_>,
    token: u64,
) -> Result {
    let mut args = FdArgs {
        size: size_of::<FdArgs>() as u32,
        fd: fd.as_raw_fd(),
        token,
    };
    ioctl_ptr(session_fd, SESSION_PRESERVE_FD, &mut args).map(drop)
}

pub fn luo_session_retrieve_fd(session_fd: BorrowedFd<'_>, token: u64) -> Result<OwnedFd> {
    let mut args = FdArgs {
        size: size_of::<FdArgs>() as u32,
        fd: -1,
        token,
    };
    ioctl_ptr(session_fd, SESSION_RETRIEVE_FD, &mut args)?;
    // SAFETY: that is what the call is for.
    let fd = unsafe { own(args.fd)? };
    fd_cloexec(fd.as_fd(), true)?;
    Ok(fd)
}

/// Everything was retrieved, the kernel can let go of it.
pub fn luo_session_finish(session_fd: BorrowedFd<'_>) -> Result {
    let mut args = FinishArgs {
        size: size_of::<FinishArgs>() as u32,
        reserved: 0,
    };
    ioctl_ptr(session_fd, SESSION_FINISH, &mut args).map(drop)
}

/// The name of a session is the name of the descriptor for the service, too.
pub fn luo_session_name_is_valid(name: &str) -> bool {
    fdname_is_valid(name) && string_is_safe(name, StringSafeFlags::DISALLOW_WHITESPACE)
}

fn luo_session_get_name(session_fd: BorrowedFd<'_>) -> Result<String> {
    let mut args = NameArgs {
        size: size_of::<NameArgs>() as u32,
        fd: 0,
        name: [0; LIVEUPDATE_SESSION_NAME_LENGTH],
    };
    ioctl_ptr(session_fd, SESSION_GET_NAME, &mut args)?;
    let end = args
        .name
        .iter()
        .position(|b| *b == 0)
        .ok_or(Errno::EBADMSG)?;
    String::from_utf8(args.name[..end].to_vec()).map_err(|_e| Errno::EBADMSG)
}

/// `EMEDIUMTYPE` if the descriptor is not a session.
pub fn fd_get_luo_session_name(fd: BorrowedFd<'_>) -> Result<String> {
    if !fd_is_fs_type(fd, ANON_INODE_FS_MAGIC)? {
        return Err(Errno::EMEDIUMTYPE);
    }
    match luo_session_get_name(fd) {
        // Linux before 7.2
        Err(e) if errno_is_ioctl_not_supported(e) => {}
        r => return r,
    }
    match fd_get_path(fd)?.strip_prefix("anon_inode:[luo_session] ") {
        Some(name) if !name.is_empty() => Ok(name.to_owned()),
        _ => Err(Errno::EMEDIUMTYPE),
    }
}

pub fn fd_is_luo_session(fd: BorrowedFd<'_>) -> Result<bool> {
    match fd_get_luo_session_name(fd) {
        Ok(_) => Ok(true),
        Err(Errno::EMEDIUMTYPE) => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sessions_are_sessions() {
        let null = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            fd_get_luo_session_name(null.as_fd()),
            Err(Errno::EMEDIUMTYPE)
        );
        let epoll =
            nix::sys::epoll::Epoll::new(nix::sys::epoll::EpollCreateFlags::empty()).unwrap();
        assert_eq!(fd_is_luo_session(epoll.0.as_fd()), Ok(false));
    }

    #[test]
    fn names() {
        assert!(luo_session_name_is_valid("myapp"));
        for name in ["", "a b", "a:b", "a\tb"] {
            assert!(!luo_session_name_is_valid(name));
        }
    }
}
