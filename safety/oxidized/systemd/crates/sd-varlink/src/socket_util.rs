//! The socket calls `nix` has no wrapper for, or none that fits.

use sd_basic::memory_util::Plain;
use sd_basic::{Errno, Result};
use std::ffi::CString;
use std::mem::{MaybeUninit, size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

const SO_PASSRIGHTS: libc::c_int = 83;

/// For descriptors whose owner is known to outlive the use of the result.
///
/// # Safety
/// The descriptor stays open for as long as the result is used.
pub unsafe fn borrow<'a>(fd: RawFd) -> BorrowedFd<'a> {
    // SAFETY: passed on to the caller.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// The kernel takes no more descriptors than this in a message.
pub const SCM_MAX_FD: usize = 253;

/// The credentials of a peer: who created the socket, by `connect()` or `socketpair()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UCred {
    /// 0 if not known.
    pub pid: libc::pid_t,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
}

impl UCred {
    pub const INVALID: UCred = UCred {
        pid: 0,
        uid: libc::uid_t::MAX,
        gid: libc::gid_t::MAX,
    };
}

fn check(r: libc::c_int) -> Result<libc::c_int> {
    if r < 0 { Err(Errno::last()) } else { Ok(r) }
}

fn getsockopt<T: Plain>(fd: RawFd, option: libc::c_int) -> Result<T> {
    let mut value = MaybeUninit::<T>::zeroed();
    let mut len = size_of::<T>() as libc::socklen_t;
    let p = value.as_mut_ptr().cast();
    // SAFETY: the kernel writes at most `len` bytes.
    check(unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, option, p, &mut len) })?;
    if len as usize != size_of::<T>() {
        return Err(Errno::EIO);
    }
    // SAFETY: the kernel filled all of it, and all contents are valid.
    Ok(unsafe { value.assume_init() })
}

pub fn getpeercred(fd: RawFd) -> Result<UCred> {
    let u: libc::ucred = getsockopt(fd, libc::SO_PEERCRED)?;
    // Suppressed because the peer is in another PID namespace.
    if u.pid <= 0 {
        return Err(Errno::ENODATA);
    }
    Ok(UCred {
        pid: u.pid,
        uid: u.uid,
        gid: u.gid,
    })
}

pub fn socket_type(fd: RawFd) -> Result<libc::c_int> {
    getsockopt(fd, libc::SO_TYPE)
}

pub fn socket_is_listening(fd: RawFd) -> Result<bool> {
    getsockopt::<libc::c_int>(fd, libc::SO_ACCEPTCONN).map(|x| x != 0)
}

/// Whether the socket lets peers send descriptors at all, since Linux 6.16.
pub fn set_passrights(fd: RawFd, enabled: bool) -> Result {
    let value = libc::c_int::from(enabled);
    // SAFETY: the option value is an integer that lives until the call returns.
    check(unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            SO_PASSRIGHTS,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    })?;
    Ok(())
}

fn size(n: libc::ssize_t) -> Result<usize> {
    if n < 0 {
        Err(Errno::last())
    } else {
        Ok(n as usize)
    }
}

pub fn send(fd: RawFd, buf: &[u8]) -> Result<usize> {
    // SAFETY: the pointer and the length are those of a slice.
    size(unsafe {
        libc::send(
            fd,
            buf.as_ptr().cast(),
            buf.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    })
}

pub fn recv(fd: RawFd, buf: &mut [u8], flags: libc::c_int) -> Result<usize> {
    // SAFETY: the pointer and the length are those of a slice.
    size(unsafe {
        libc::recv(
            fd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            flags | libc::MSG_DONTWAIT,
        )
    })
}

/// Room for one control message with descriptors, aligned as such messages have to be.
#[repr(C, align(8))]
struct ControlBuffer([u8; 2048]);

/// Sends with descriptors attached. They stay open here.
pub fn send_with_fds(fd: RawFd, buf: &[u8], fds: &[OwnedFd]) -> Result<usize> {
    let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    if raw.len() > SCM_MAX_FD {
        return Err(Errno::EINVAL);
    }
    let bytes = size_of::<RawFd>() * raw.len();
    let mut control = ControlBuffer([0; 2048]);
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr().cast_mut().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: all-zero is a valid msghdr.
    let mut mh: libc::msghdr = unsafe { zeroed() };
    mh.msg_iov = &raw mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = control.0.as_mut_ptr().cast();

    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "fills in one control message, for which there is room"
    )]
    // SAFETY: `control` is aligned and has room for a header and SCM_MAX_FD descriptors.
    unsafe {
        mh.msg_controllen = libc::CMSG_SPACE(bytes as u32) as _;
        let cmsg = libc::CMSG_FIRSTHDR(&raw const mh);
        (*cmsg).cmsg_len = libc::CMSG_LEN(bytes as u32) as _;
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        std::ptr::copy_nonoverlapping(raw.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), bytes);
    }

    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    // SAFETY: everything the message points to lives until the end of this function.
    size(unsafe { libc::sendmsg(fd, &raw const mh, flags) })
}

pub struct Received {
    pub n: usize,
    /// `MSG_TRUNC`, `MSG_CTRUNC`
    pub flags: libc::c_int,
    pub fds: Vec<OwnedFd>,
}

/// Receives, along with the descriptors that came with the data.
pub fn recv_with_fds(fd: RawFd, buf: &mut [u8]) -> Result<Received> {
    let mut control = ControlBuffer([0; 2048]);
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: all-zero is a valid msghdr.
    let mut mh: libc::msghdr = unsafe { zeroed() };
    mh.msg_iov = &raw mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = control.0.as_mut_ptr().cast();
    mh.msg_controllen = control.0.len() as _;

    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    // SAFETY: everything the message points to lives until the end of this function.
    let n = size(unsafe { libc::recvmsg(fd, &raw mut mh, flags) })?;

    let mut fds = Vec::new();
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "one walk over one buffer, where every step holds for the same reason"
    )]
    // SAFETY: CMSG_NXTHDR() stays within what the kernel says it filled in. Each descriptor in
    // there is new and nobody else's.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const mh);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..bytes / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const mh, cmsg);
        }
    }
    Ok(Received {
        n,
        flags: mh.msg_flags,
        fds,
    })
}

/// Marks a socket as one of Varlink's, for tools such as `varlinkctl list-sockets`. Fails where
/// the kernel has no extended attributes on sockets.
pub fn mark_varlink_socket(fd: RawFd, role: &str) -> Result {
    // SAFETY: the pointers and lengths are those of the strings.
    check(unsafe {
        libc::fsetxattr(
            fd,
            c"user.varlink".as_ptr(),
            role.as_ptr().cast(),
            role.len(),
            0,
        )
    })?;
    Ok(())
}

/// Like [`mark_varlink_socket`], for the inode a socket is bound to.
pub fn mark_varlink_entrypoint(path: &str) -> Result {
    let path = CString::new(path).ok().ok_or(Errno::EINVAL)?;
    let role = "entrypoint";
    // SAFETY: the pointers and lengths are those of the strings.
    check(unsafe {
        libc::setxattr(
            path.as_ptr(),
            c"user.varlink".as_ptr(),
            role.as_ptr().cast(),
            role.len(),
            0,
        )
    })?;
    Ok(())
}
