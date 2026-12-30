//! Thin wrappers around the system calls the transport needs.

use nix::sys::signal::{SigSet, SigmaskHow, sigprocmask};
use sd_basic::fd_util::{fd_cloexec, fd_nonblock};
use sd_basic::memory_util::Plain;
use sd_basic::signal_util::{reset_all_signal_handlers, reset_signal_mask};
use sd_basic::socket_address::{RawSockaddr, sockaddr_pretty};
use sd_basic::time::{USEC_INFINITY, Usec, timespec_store};
use sd_basic::{Errno, Result};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use crate::bus_protocol::BUS_FDS_MAX;

pub(crate) fn check(r: libc::c_int) -> Result<libc::c_int> {
    if r < 0 { Err(Errno::last()) } else { Ok(r) }
}

pub(crate) fn check_len(r: isize) -> Result<usize> {
    if r < 0 {
        Err(Errno::last())
    } else {
        Ok(r as usize)
    }
}

/// Takes over a descriptor a system call just returned.
///
/// # Safety
/// Nobody else owns it.
pub(crate) unsafe fn owned(r: libc::c_int) -> Result<OwnedFd> {
    let fd = check(r)?;
    // SAFETY: passed on to the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Keeps 0, 1 and 2 free, so that nothing ends up writing to a connection by accident.
pub(crate) fn fd_move_above_stdio(fd: OwnedFd) -> OwnedFd {
    if fd.as_raw_fd() > 2 {
        return fd;
    }
    // SAFETY: plain fcntl() on a descriptor that is owned here.
    let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    // SAFETY: it is new.
    unsafe { owned(copy) }.unwrap_or(fd)
}

pub(crate) fn fd_prepare(fd: BorrowedFd<'_>) -> Result {
    fd_nonblock(fd, true)?;
    fd_cloexec(fd, true)
}

pub(crate) fn getsockopt<T: Plain>(fd: RawFd, opt: libc::c_int) -> Result<T> {
    let mut v = MaybeUninit::<T>::zeroed();
    let mut l = size_of::<T>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `l` bytes.
    check(unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, opt, v.as_mut_ptr().cast(), &mut l) })?;
    if l as usize != size_of::<T>() {
        return Err(Errno::EIO);
    }
    // SAFETY: the kernel filled all of it, and all contents are valid.
    Ok(unsafe { v.assume_init() })
}

/// An option of variable size, such as a label or a list of groups.
pub(crate) fn getsockopt_bytes(fd: RawFd, opt: libc::c_int) -> Result<Vec<u8>> {
    let mut v = vec![0u8; 256];
    loop {
        let mut l = v.len() as libc::socklen_t;
        // SAFETY: the buffer is `l` bytes long.
        let r =
            unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, opt, v.as_mut_ptr().cast(), &mut l) };
        match check(r) {
            Ok(_) => {
                v.truncate(l as usize);
                return Ok(v);
            }
            Err(Errno::ERANGE) => v.resize((l as usize).max(v.len() * 2), 0),
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn setsockopt_int(fd: RawFd, opt: libc::c_int, v: libc::c_int) -> Result {
    // SAFETY: passes a pointer to an int together with its size.
    let r = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            opt,
            (&raw const v).cast(),
            size_of_val(&v) as libc::socklen_t,
        )
    };
    check(r).map(drop)
}

/// Raises a socket buffer to `n`, beyond the limit of the system if we may.
pub(crate) fn fd_increase_buf(fd: RawFd, n: libc::c_int, opt: libc::c_int, force: libc::c_int) {
    let large_enough = || getsockopt::<libc::c_int>(fd, opt).is_ok_and(|v| v >= n * 2);
    if large_enough() || setsockopt_int(fd, opt, n).is_err() || large_enough() {
        return;
    }
    // Without the privilege a smaller buffer has to do.
    let _ = setsockopt_int(fd, force, n);
}

/// Waits for events, returns what happened for each descriptor.
pub(crate) fn ppoll_usec(p: &mut [libc::pollfd], timeout: Usec) -> Result<bool> {
    let ts = timespec_store(timeout);
    let ts = if timeout == USEC_INFINITY {
        std::ptr::null()
    } else {
        &raw const ts
    };
    // SAFETY: the array and the timeout outlive the call.
    let r = unsafe { libc::ppoll(p.as_mut_ptr(), p.len() as _, ts, std::ptr::null()) };
    if check(r)? == 0 {
        return Ok(false);
    }
    if p.iter().any(|p| p.revents & libc::POLLNVAL != 0) {
        return Err(Errno::EBADF);
    }
    Ok(true)
}

const CONTROL_SIZE: usize = 64 + 4 * BUS_FDS_MAX;

/// Suitably aligned for a `cmsghdr`.
#[repr(C, align(8))]
struct Control([u8; CONTROL_SIZE]);

pub(crate) struct Received {
    pub size: usize,
    pub fds: Vec<OwnedFd>,
    pub flags: libc::c_int,
}

/// `recvmsg()` without blocking. ENOTSOCK if the descriptor needs `read()`.
pub(crate) fn recvmsg(fd: RawFd, buf: &mut [MaybeUninit<u8>]) -> Result<Received> {
    let mut control = Control([0; CONTROL_SIZE]);
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: all-zero is a valid msghdr.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = control.0.as_mut_ptr().cast();
    mh.msg_controllen = CONTROL_SIZE as _;

    // SAFETY: the header points to buffers that live until the end of this function.
    let k = unsafe { libc::recvmsg(fd, &mut mh, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
    let size = check_len(k)?;

    let mut fds = Vec::new();
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "one walk over one buffer, where every step holds for the same reason"
    )]
    // SAFETY: walks the control data the kernel just wrote. It hands over the descriptors in it.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&mh);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let n = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / size_of::<RawFd>();
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                for i in 0..n {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&mh, c);
        }
    }

    Ok(Received {
        size,
        fds,
        flags: mh.msg_flags,
    })
}

/// `sendmsg()` without blocking and without SIGPIPE, with descriptors or credentials attached.
pub(crate) fn sendmsg(
    fd: RawFd,
    iov: &[&[u8]],
    fds: &[RawFd],
    ucred: Option<libc::ucred>,
) -> Result<usize> {
    let mut control = Control([0; CONTROL_SIZE]);
    let iov: Vec<libc::iovec> = iov
        .iter()
        .map(|b| libc::iovec {
            iov_base: b.as_ptr().cast_mut().cast(),
            iov_len: b.len(),
        })
        .collect();
    // SAFETY: all-zero is a valid msghdr.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_iov = iov.as_ptr().cast_mut();
    mh.msg_iovlen = iov.len() as _;

    let (type_, data): (_, &[u8]) = if let Some(u) = &ucred {
        // SAFETY: views a plain old data struct as bytes.
        let b =
            unsafe { std::slice::from_raw_parts((&raw const *u).cast(), size_of::<libc::ucred>()) };
        (libc::SCM_CREDENTIALS, b)
    } else {
        // SAFETY: views integers as bytes.
        let b = unsafe { std::slice::from_raw_parts(fds.as_ptr().cast(), size_of_val(fds)) };
        (libc::SCM_RIGHTS, b)
    };
    if !data.is_empty() {
        if data.len() > 4 * BUS_FDS_MAX {
            return Err(Errno::E2BIG);
        }
        mh.msg_control = control.0.as_mut_ptr().cast();
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "fills in one control message, for which there is room"
        )]
        // SAFETY: the buffer has room for one header and BUS_FDS_MAX descriptors, checked above.
        unsafe {
            mh.msg_controllen = libc::CMSG_SPACE(data.len() as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&mh);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = type_;
            (*c).cmsg_len = libc::CMSG_LEN(data.len() as u32) as _;
            std::ptr::copy_nonoverlapping(data.as_ptr(), libc::CMSG_DATA(c), data.len());
        }
    }

    // SAFETY: the header points to buffers that live until the end of this function.
    check_len(unsafe { libc::sendmsg(fd, &mh, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) })
}

pub(crate) fn read(fd: RawFd, buf: &mut [u8]) -> Result<usize> {
    // SAFETY: the buffer is valid for its length.
    check_len(unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) })
}

pub(crate) fn read_uninit(fd: RawFd, buf: &mut [MaybeUninit<u8>]) -> Result<usize> {
    // SAFETY: the buffer is valid for its length, and only written to.
    check_len(unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) })
}

pub(crate) fn writev(fd: RawFd, iov: &[&[u8]]) -> Result<usize> {
    let iov: Vec<libc::iovec> = iov
        .iter()
        .map(|b| libc::iovec {
            iov_base: b.as_ptr().cast_mut().cast(),
            iov_len: b.len(),
        })
        .collect();
    // SAFETY: the vectors describe slices that are borrowed for the call.
    check_len(unsafe { libc::writev(fd, iov.as_ptr(), iov.len() as _) })
}

pub(crate) fn is_af_unix(fd: BorrowedFd<'_>) -> bool {
    getsockopt::<libc::c_int>(fd.as_raw_fd(), libc::SO_DOMAIN) == Ok(libc::AF_UNIX)
}

/// Any kind of socket address, with the length it was given.
#[derive(Clone, Copy)]
pub(crate) struct SockAddr {
    pub storage: libc::sockaddr_storage,
    pub len: libc::socklen_t,
}

impl SockAddr {
    pub fn unspec() -> Self {
        Self {
            // SAFETY: all-zero is a valid address, of family AF_UNSPEC.
            storage: unsafe { std::mem::zeroed() },
            len: 0,
        }
    }

    pub fn family(&self) -> libc::c_int {
        self.storage.ss_family.into()
    }

    /// `path` is what goes into sun_path, starting with a NUL byte for the abstract namespace.
    pub fn unix(path: &[u8]) -> Result<Self> {
        let mut a = Self::unspec();
        // SAFETY: the storage is large enough and aligned for every kind of address.
        let un = unsafe { &mut *(&raw mut a.storage).cast::<libc::sockaddr_un>() };
        let is_abstract = path.first() == Some(&0);
        // We insist on NUL termination, also where the kernel does not.
        if path.len() >= un.sun_path.len() {
            return Err(Errno::E2BIG);
        }
        un.sun_family = libc::AF_UNIX as _;
        for (d, s) in un.sun_path.iter_mut().zip(path) {
            *d = *s as libc::c_char;
        }
        a.len = (std::mem::offset_of!(libc::sockaddr_un, sun_path)
            + path.len()
            + usize::from(!is_abstract)) as _;
        Ok(a)
    }

    /// The content of sun_path as far as it is used.
    pub fn sun_path(&self) -> Option<Vec<u8>> {
        if self.family() != libc::AF_UNIX {
            return None;
        }
        // SAFETY: the family says which member of the union it is.
        let un = unsafe { &*(&raw const self.storage).cast::<libc::sockaddr_un>() };
        let n = (self.len as usize)
            .saturating_sub(std::mem::offset_of!(libc::sockaddr_un, sun_path))
            .min(un.sun_path.len());
        Some(un.sun_path[..n].iter().map(|c| *c as u8).collect())
    }

    /// The path of a socket in the file system.
    pub fn file_system_path(&self) -> Option<Vec<u8>> {
        let mut p = self.sun_path()?;
        p.truncate(p.iter().position(|b| *b == 0).unwrap_or(p.len()));
        Some(p).filter(|p| !p.is_empty())
    }

    /// For messages.
    pub fn pretty(&self) -> String {
        RawSockaddr::fill(|sa, len| {
            // SAFETY: there is room for any address.
            unsafe { sa.cast::<libc::sockaddr_storage>().write(self.storage) };
            // SAFETY: the counterpart of the above, for its length.
            unsafe { len.write(self.len) };
            0
        })
        .and_then(|sa| sockaddr_pretty(&sa, false, true))
        .unwrap_or_else(|_| "(null)".into())
    }

    pub fn getpeername(fd: RawFd) -> Result<Self> {
        let mut a = Self::unspec();
        let mut l = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: the kernel writes at most `l` bytes.
        check(unsafe { libc::getpeername(fd, (&raw mut a.storage).cast(), &mut l) })?;
        a.len = l;
        Ok(a)
    }

    pub fn connect(&self, fd: RawFd) -> Result {
        // SAFETY: the length never exceeds the storage.
        check(unsafe { libc::connect(fd, (&raw const self.storage).cast(), self.len) }).map(drop)
    }

    pub fn bind(&self, fd: RawFd) -> Result {
        // SAFETY: the length never exceeds the storage.
        check(unsafe { libc::bind(fd, (&raw const self.storage).cast(), self.len) }).map(drop)
    }

    pub fn socket(&self) -> Result<OwnedFd> {
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        // SAFETY: no pointers involved.
        let fd = unsafe { libc::socket(self.family(), kind, 0) };
        // SAFETY: it is new.
        unsafe { owned(fd) }
    }
}

/// Undoes what the parent did to signals, for a child about to do something of its own. Only async
/// signal safe calls. Errors are of no interest.
pub fn reset_signals() {
    let _ = reset_all_signal_handlers();
    let _ = reset_signal_mask();
}

/// `fork()` with all signals blocked, so that no handler of the parent runs in the child, which has to
/// call [`reset_signals`].
///
/// # Safety
///
/// The child may only do what is async signal safe, and has to end with `_exit()` or `exec()`.
pub unsafe fn fork_for_child() -> Result<libc::pid_t> {
    let mut saved = SigSet::empty();
    sigprocmask(
        SigmaskHow::SIG_BLOCK,
        Some(&SigSet::all()),
        Some(&mut saved),
    )?;
    // SAFETY: the caller promises what the child does.
    let pid = check(unsafe { libc::fork() });
    if pid != Ok(0) {
        let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&saved), None);
    }
    pid
}

/// Runs `f` in a child process and returns what it did. Used where credentials or namespaces have to
/// change for a moment.
///
/// # Safety
///
/// `f` waits for no lock that another thread may have had. The allocator of the C library and our log are prepared for `fork()`.
pub unsafe fn run_in_child(name: &std::ffi::CStr, f: impl FnOnce() -> Result) -> Result {
    let mut p = [0; 2];
    // SAFETY: the array has room for two descriptors.
    check(unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) })?;
    // SAFETY: both are new.
    let [rd, wr] = p.map(|fd| unsafe { owned(fd) });
    let (rd, wr) = (rd?, wr?);

    // SAFETY: the child only runs `f` and exits without unwinding or running destructors.
    let pid = unsafe { fork_for_child() }?;
    if pid == 0 {
        // SAFETY: a terminated string.
        unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
        // SAFETY: no pointers involved.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
        reset_signals();
        let e = f().err().map_or(0, |e| e as i32).to_ne_bytes();
        let ok = writev(wr.as_raw_fd(), &[&e]) == Ok(e.len());
        // SAFETY: ends the child here.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) }
    }
    drop(wr);

    let mut e = [0u8; 4];
    let n = read(rd.as_raw_fd(), &mut e);
    wait_for_terminate(pid);
    match (n, i32::from_ne_bytes(e)) {
        (Ok(4), 0) => Ok(()),
        (Ok(4), e) => Err(Errno::from_raw(e)),
        _ => Err(Errno::EIO),
    }
}

pub(crate) fn wait_for_terminate(pid: libc::pid_t) {
    // SAFETY: waitpid() on a child, the status is of no interest.
    unsafe {
        while libc::waitpid(pid, std::ptr::null_mut(), 0) < 0 && Errno::last() == Errno::EINTR {}
    }
}
