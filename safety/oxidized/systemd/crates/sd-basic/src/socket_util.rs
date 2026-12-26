//! Helpers for sockets. Addresses are in [`crate::socket_address`], whose items are available here
//! too, as upstream has them in one file.

use crate::errno::{errno_is_accept_again, errno_is_not_supported};
use crate::fd_util::{format_proc_fd_path, is_fdcwd, is_fdroot, safe_close};
use crate::io_util::fd_wait_for_event;
use crate::parse_util::parse_ifindex;
use crate::path_util::dot_or_dot_dot;
use crate::pidref::{PidRef, pidref_set_pid, pidref_set_pidfd_consume};
use crate::random_util::random_u64;
use crate::table_lookup::{Table, table_from_string_fallback, table_to_string_fallback};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use std::ffi::CString;
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;

pub use crate::socket_address::*;

/// What we pass to `listen()`: the kernel caps it to what the sysctl says anyway.
pub const SOMAXCONN_DELUXE: i32 = i32::MAX;

const IP_TOS_TABLE: &Table = &[
    (libc::IPTOS_LOWDELAY as i32, "low-delay"),
    (libc::IPTOS_THROUGHPUT as i32, "throughput"),
    (libc::IPTOS_RELIABILITY as i32, "reliability"),
    (2, "low-cost"),
];

pub fn ip_tos_to_string_alloc(tos: i32) -> Result<String> {
    table_to_string_fallback(IP_TOS_TABLE, tos, 0xff)
}

pub fn ip_tos_from_string(s: &str) -> Result<i32> {
    table_from_string_fallback(IP_TOS_TABLE, s, 0xff)
}

fn fd_set_buffer(
    fd: BorrowedFd<'_>,
    option: i32,
    option_force: i32,
    n: usize,
    increase: bool,
) -> Result<bool> {
    let n = i32::try_from(n).map_err(|_e| Errno::ERANGE)?;
    // The kernel doubles the value, for its own bookkeeping.
    let sufficient = || {
        getsockopt_int(fd, libc::SOL_SOCKET, option).is_ok_and(|value| {
            let (value, wanted) = (i64::from(value), i64::from(n) * 2);
            if increase {
                value >= wanted
            } else {
                value == wanted
            }
        })
    };
    if sufficient() {
        return Ok(false);
    }
    // Silently limited to what the sysctl permits, hence the look at the result. With privileges
    // we can go beyond that.
    setsockopt_int(fd, libc::SOL_SOCKET, option, n)?;
    if !sufficient() {
        setsockopt_int(fd, libc::SOL_SOCKET, option_force, n)?;
    }
    Ok(true)
}

/// With `increase` a buffer that is larger already stays. Whether the size was changed.
pub fn fd_set_sndbuf(fd: BorrowedFd<'_>, n: usize, increase: bool) -> Result<bool> {
    fd_set_buffer(fd, libc::SO_SNDBUF, libc::SO_SNDBUFFORCE, n, increase)
}

pub fn fd_inc_sndbuf(fd: BorrowedFd<'_>, n: usize) -> Result<bool> {
    fd_set_sndbuf(fd, n, true)
}

pub fn fd_set_rcvbuf(fd: BorrowedFd<'_>, n: usize, increase: bool) -> Result<bool> {
    fd_set_buffer(fd, libc::SO_RCVBUF, libc::SO_RCVBUFFORCE, n, increase)
}

pub fn fd_increase_rxbuf(fd: BorrowedFd<'_>, n: usize) -> Result<bool> {
    fd_set_rcvbuf(fd, n, true)
}

bitflags::bitflags! {
    /// What to permit beyond the plain name of an interface.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct IfnameValidFlags: u32 {
        /// The longer alternative names.
        const ALTERNATIVE = 1 << 0;
        /// The number of an interface.
        const NUMERIC = 1 << 1;
        /// `all` and `default`.
        const SPECIAL = 1 << 2;
    }
}

pub fn ifname_valid_char(c: u8) -> bool {
    // Besides the separators in alias names and paths this excludes the kernel's format strings.
    c.is_ascii_graphic() && !matches!(c, b':' | b'/' | b'%')
}

/// Stricter than the kernel: printable ASCII only, and never only digits, which would be taken for
/// an interface number.
pub fn ifname_valid_full(p: &str, flags: IfnameValidFlags) -> bool {
    const ALTIFNAMSIZ: usize = 128;
    if parse_ifindex(p).is_ok() {
        return flags.contains(IfnameValidFlags::NUMERIC);
    }
    let size = if flags.contains(IfnameValidFlags::ALTERNATIVE) {
        ALTIFNAMSIZ
    } else {
        libc::IFNAMSIZ
    };
    if p.is_empty() || p.len() >= size || dot_or_dot_dot(p) {
        return false;
    }
    // These two are directories below /proc/sys/net/ipv4/conf/.
    if !flags.contains(IfnameValidFlags::SPECIAL) && matches!(p, "all" | "default") {
        return false;
    }
    p.bytes().all(ifname_valid_char) && !p.bytes().all(|c| c.is_ascii_digit())
}

pub fn ifname_valid(p: &str) -> bool {
    ifname_valid_full(p, IfnameValidFlags::empty())
}

pub fn address_label_valid(p: &str) -> bool {
    !p.is_empty() && p.len() < libc::IFNAMSIZ && p.bytes().all(|c| (32..127).contains(&c))
}

/// The security label of the peer; `EOPNOTSUPP` if it is empty.
pub fn getpeersec(fd: BorrowedFd<'_>) -> Result<String> {
    let v: Vec<u8> = getsockopt_vec(fd, libc::SOL_SOCKET, libc::SO_PEERSEC, 64)?;
    let end = v.iter().position(|c| *c == 0).unwrap_or(v.len());
    if end == 0 {
        Err(Errno::EOPNOTSUPP)
    } else {
        Ok(String::from_utf8_lossy(&v[..end]).into_owned())
    }
}

pub fn getpeergroups(fd: BorrowedFd<'_>) -> Result<Vec<libc::gid_t>> {
    getsockopt_vec(fd, libc::SOL_SOCKET, libc::SO_PEERGROUPS, 64)
}

pub fn getpeerpidfd(fd: BorrowedFd<'_>) -> Result<OwnedFd> {
    let pidfd: RawFd = getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERPIDFD)?;
    // SAFETY: the option creates a new descriptor for us.
    Ok(unsafe { OwnedFd::from_raw_fd(pidfd) })
}

pub fn getpeerpidref(fd: BorrowedFd<'_>) -> Result<PidRef> {
    match getpeerpidfd(fd) {
        Ok(pidfd) => pidref_set_pidfd_consume(pidfd),
        Err(e) if errno_is_not_supported(e) => pidref_set_pid(getpeercred(fd)?.pid),
        Err(e) => Err(e),
    }
}

/// Sends data, a descriptor, or both; `EINVAL` for neither. `sa` is for unconnected sockets.
pub fn send_one_fd_iov_sa(
    transport_fd: BorrowedFd<'_>,
    fd: Option<BorrowedFd<'_>>,
    iov: Option<&[u8]>,
    sa: Option<&Sockaddr>,
    flags: i32,
) -> Result<usize> {
    if fd.is_none() && iov.is_none() {
        return Err(Errno::EINVAL);
    }
    let fds: Vec<BorrowedFd<'_>> = fd.into_iter().collect();
    let iov: Vec<&[u8]> = iov.into_iter().collect();
    sendmsg_fds(transport_fd, &iov, &fds, sa, flags)
}

/// `sendmsg()` with a list of buffers and descriptors, without `SIGPIPE`.
pub fn sendmsg_fds(
    transport_fd: BorrowedFd<'_>,
    iov: &[&[u8]],
    fds: &[BorrowedFd<'_>],
    sa: Option<&Sockaddr>,
    flags: i32,
) -> Result<usize> {
    let fds_size = std::mem::size_of_val(fds);
    // u64 elements align the buffer.
    let mut control = vec![0u64; cmsg_space(fds_size).div_ceil(8)];
    let raw = sa.map(Sockaddr::to_raw);
    let mut mh = msghdr_empty();
    if let Some(raw) = &raw {
        mh.msg_name = raw.as_ptr().cast_mut().cast();
        mh.msg_namelen = raw.len();
    }
    let mut iov: Vec<libc::iovec> = iov
        .iter()
        .map(|b| libc::iovec {
            iov_base: b.as_ptr().cast_mut().cast(),
            iov_len: b.len(),
        })
        .collect();
    mh.msg_iov = iov.as_mut_ptr();
    mh.msg_iovlen = iov.len() as _;
    if !fds.is_empty() {
        mh.msg_control = control.as_mut_ptr().cast();
        mh.msg_controllen = cmsg_space(fds_size) as _;
        // SAFETY: the control buffer has the size that the header says.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const mh) };
        // SAFETY: not NULL, as there is room for more than a header, and aligned.
        let header = unsafe { &mut *cmsg };
        header.cmsg_level = libc::SOL_SOCKET;
        header.cmsg_type = libc::SCM_RIGHTS;
        header.cmsg_len = cmsg_len(fds_size) as _;
        // SAFETY: as above.
        let data = unsafe { libc::CMSG_DATA(cmsg) };
        // SAFETY: there is room for all of them, and a BorrowedFd is represented as an int.
        unsafe { std::ptr::copy_nonoverlapping(fds.as_ptr().cast(), data, fds_size) };
    }
    // SAFETY: the header refers to buffers that outlive the call, along with their sizes.
    Errno::result(unsafe {
        libc::sendmsg(
            transport_fd.as_raw_fd(),
            &raw const mh,
            libc::MSG_NOSIGNAL | flags,
        )
    })
    .map(|k| k as usize)
}

fn msghdr_empty() -> libc::msghdr {
    // SAFETY: made of numbers and pointers, which may be zero and NULL.
    unsafe { std::mem::zeroed() }
}

pub fn send_one_fd_iov(
    transport_fd: BorrowedFd<'_>,
    fd: Option<BorrowedFd<'_>>,
    iov: &[u8],
    flags: i32,
) -> Result {
    send_one_fd_iov_sa(transport_fd, fd, Some(iov), None, flags).map(drop)
}

pub fn send_one_fd_sa(
    transport_fd: BorrowedFd<'_>,
    fd: BorrowedFd<'_>,
    sa: &Sockaddr,
    flags: i32,
) -> Result {
    send_one_fd_iov_sa(transport_fd, Some(fd), None, Some(sa), flags).map(drop)
}

pub fn send_one_fd(transport_fd: BorrowedFd<'_>, fd: BorrowedFd<'_>, flags: i32) -> Result {
    send_one_fd_iov_sa(transport_fd, Some(fd), None, None, flags).map(drop)
}

/// What [`recvmsg_safe`] got. The descriptors are closed unless they are taken out.
#[derive(Debug, Default)]
pub struct ReceivedMessage {
    /// The number of bytes in the caller's buffer; more than that with `MSG_TRUNC`.
    pub size: usize,
    pub msg_flags: i32,
    /// The sender, for unconnected sockets.
    pub sender: Option<Sockaddr>,
    /// From `SCM_RIGHTS`.
    pub fds: Vec<OwnedFd>,
    /// From `SCM_PIDFD`.
    pub pidfd: Option<OwnedFd>,
    /// Level, type and data of all other control messages.
    pub control: Vec<(i32, i32, Vec<u8>)>,
}

impl ReceivedMessage {
    /// `cmsg_find()`: the data of the first message of that kind.
    pub fn find(&self, level: i32, cmsg_type: i32) -> Option<&[u8]> {
        self.control
            .iter()
            .find(|c| c.0 == level && c.1 == cmsg_type)
            .map(|c| c.2.as_slice())
    }

    /// `CMSG_FIND_AND_COPY_DATA()`: `None` unless it has exactly the size of the type, which must
    /// be plain data that is valid with any contents.
    fn find_data<T: Copy>(&self, level: i32, cmsg_type: i32) -> Option<T> {
        let data = self
            .find(level, cmsg_type)
            .filter(|d| d.len() == size_of::<T>())?;
        // SAFETY: the size matches, and the callers pick plain types.
        Some(unsafe { data.as_ptr().cast::<T>().read_unaligned() })
    }

    /// From `SCM_CREDENTIALS`.
    pub fn ucred(&self) -> Option<libc::ucred> {
        self.find_data(libc::SOL_SOCKET, libc::SCM_CREDENTIALS)
    }

    /// From `SCM_TIMESTAMP`.
    pub fn timeval(&self) -> Option<libc::timeval> {
        self.find_data(libc::SOL_SOCKET, libc::SCM_TIMESTAMP)
    }

    /// From `SCM_SECURITY`, without the trailing NUL that some modules add.
    pub fn security_label(&self) -> Option<&[u8]> {
        self.find(libc::SOL_SOCKET, SCM_SECURITY)
            .map(|l| l.strip_suffix(&[0]).unwrap_or(l))
            .filter(|l| !l.is_empty())
    }
}

/// `CMSG_SPACE()`: how much of `control_size` one message with that much data takes.
pub const fn cmsg_space(size: usize) -> usize {
    // SAFETY: pure arithmetic.
    unsafe { libc::CMSG_SPACE(size as libc::c_uint) as usize }
}

const fn cmsg_len(size: usize) -> usize {
    // SAFETY: pure arithmetic.
    unsafe { libc::CMSG_LEN(size as libc::c_uint) as usize }
}

/// `recvmsg()`, where it is an error if anything did not fit: `EXFULL` for the data (unless with
/// `MSG_PEEK`), `ECHRNG` for the control messages. Descriptors are closed then. Pass
/// `MSG_CMSG_CLOEXEC` in all but exceptional cases.
pub fn recvmsg_safe(
    sockfd: BorrowedFd<'_>,
    iov: &mut [u8],
    control_size: usize,
    flags: i32,
) -> Result<ReceivedMessage> {
    let mut control = vec![0u64; control_size.div_ceil(8)];
    let mut m = ReceivedMessage::default();
    let mut iov = libc::iovec {
        iov_base: iov.as_mut_ptr().cast(),
        iov_len: iov.len(),
    };
    let mut mh = msghdr_empty();
    mh.msg_iov = &raw mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = if control_size == 0 {
        std::ptr::null_mut()
    } else {
        control.as_mut_ptr().cast()
    };
    mh.msg_controllen = control_size as _;
    let sender = RawSockaddr::fill(|sa, size| {
        // SAFETY: a variable of fill(), which it reads again when we are done.
        let size = unsafe { &mut *size };
        mh.msg_name = sa.cast();
        mh.msg_namelen = *size;
        // SAFETY: the header refers to buffers that outlive the call, along with their sizes.
        let n = unsafe { libc::recvmsg(sockfd.as_raw_fd(), &raw mut mh, flags) };
        *size = mh.msg_namelen;
        m.size = n.max(0) as usize;
        n.min(0) as libc::c_int
    })?;
    m.sender = (mh.msg_namelen > 0).then_some(sender);
    m.msg_flags = mh.msg_flags;

    // SAFETY: the kernel made it for us, nobody else owns it.
    let own = |fd: RawFd| unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the kernel has set the size to that of the control messages in the buffer.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const mh) };
    while !cmsg.is_null() {
        // SAFETY: points to a header that the kernel filled in.
        let c = unsafe { &*cmsg };
        // SAFETY: as above.
        let data = unsafe { libc::CMSG_DATA(cmsg) };
        // SAFETY: the length is that of the header and of the data behind it, even if truncated.
        let data = unsafe { std::slice::from_raw_parts(data, c.cmsg_len as usize - cmsg_len(0)) };
        let mut fds = data
            .as_chunks()
            .0
            .iter()
            .map(|fd| RawFd::from_ne_bytes(*fd));
        match (c.cmsg_level, c.cmsg_type) {
            (libc::SOL_SOCKET, libc::SCM_RIGHTS) => m.fds.extend(fds.map(own)),
            (libc::SOL_SOCKET, SCM_PIDFD) if data.len() == size_of::<RawFd>() => {
                // Negative if the kernel could not create one.
                m.pidfd = fds.next().filter(|fd| *fd >= 0).map(own);
            }
            (level, kind) => m.control.push((level, kind, data.to_vec())),
        }
        // SAFETY: as for the first one.
        cmsg = unsafe { libc::CMSG_NXTHDR(&raw const mh, cmsg) };
    }
    if m.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(Errno::ECHRNG);
    }
    if flags & libc::MSG_PEEK == 0 && m.msg_flags & libc::MSG_TRUNC != 0 {
        return Err(Errno::EXFULL);
    }
    Ok(m)
}

const SCM_SECURITY: i32 = 3;
const SCM_PIDFD: i32 = 4;

/// The counterpart of [`send_one_fd_iov`]. `EIO` if there was neither data nor a descriptor. More
/// than one descriptor is `ECHRNG`.
pub fn receive_one_fd_iov(
    transport_fd: BorrowedFd<'_>,
    iov: &mut [u8],
    flags: i32,
) -> Result<(usize, Option<OwnedFd>)> {
    let control_size = cmsg_space(size_of::<RawFd>());
    let mut m = recvmsg_safe(
        transport_fd,
        iov,
        control_size,
        libc::MSG_CMSG_CLOEXEC | flags,
    )?;
    // The alignment leaves room for a second one.
    let fd = if m.fds.len() == 1 { m.fds.pop() } else { None };
    if fd.is_none() && m.size == 0 {
        Err(Errno::EIO)
    } else {
        Ok((m.size, fd))
    }
}

pub fn receive_one_fd(transport_fd: BorrowedFd<'_>, flags: i32) -> Result<OwnedFd> {
    receive_one_fd_iov(transport_fd, &mut [], flags)?
        .1
        .ok_or(Errno::EIO)
}

/// The size of the next datagram. Peeking has the kernel verify checksums first, unlike
/// `FIONREAD`, so this is what the next `recvmsg()` will really return.
pub fn next_datagram_size_fd(fd: BorrowedFd<'_>) -> Result<usize> {
    // SAFETY: with a size of 0 nothing is written.
    match Errno::result(unsafe {
        libc::recv(
            fd.as_raw_fd(),
            std::ptr::null_mut(),
            0,
            libc::MSG_PEEK | libc::MSG_TRUNC,
        )
    }) {
        // Some sockets, such as AF_PACKET ones, do not support this.
        Ok(0) | Err(Errno::EOPNOTSUPP | Errno::EFAULT) => {}
        r => return r.map(|l| l as usize),
    }
    let mut k: libc::c_int = 0;
    // SAFETY: writes an int.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &raw mut k) })?;
    Ok(k as usize)
}

/// Accepts and closes all pending connections. `ENOTTY` if the socket is not listening.
pub fn flush_accept(fd: BorrowedFd<'_>) -> Result {
    // More than this is somebody trying to keep us busy.
    const MAX_FLUSH_ITERATIONS: u32 = 1024;
    if getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_ACCEPTCONN)? == 0 {
        // Checked early, since accept4() would report it like some transient network errors.
        return Err(Errno::ENOTTY);
    }
    for iteration in 0.. {
        match fd_wait_for_event(fd, libc::POLLIN, 0) {
            Err(Errno::EINTR) => continue,
            Ok(0) => return Ok(()),
            r => r?,
        };
        if iteration >= MAX_FLUSH_ITERATIONS {
            log_debug!("Failed to flush connections within {MAX_FLUSH_ITERATIONS} iterations.");
            return Err(Errno::EBUSY);
        }
        // SAFETY: with NULL the address is not asked for.
        match Errno::result(unsafe {
            libc::accept4(
                fd.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        }) {
            Ok(cfd) => safe_close(cfd),
            Err(Errno::EAGAIN) => return Ok(()),
            Err(e) if errno_is_accept_again(e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads all messages of a POSIX message queue. Returns their size.
pub fn flush_mqueue(fd: BorrowedFd<'_>) -> Result<usize> {
    let mut buf: Vec<u8> = Vec::new();
    let mut count = 0;
    loop {
        match fd_wait_for_event(fd, libc::POLLIN, 0) {
            Err(Errno::EINTR) => continue,
            Ok(0) => return Ok(count),
            r => r?,
        };
        if buf.is_empty() {
            // SAFETY: made of numbers, which may be zero.
            let mut attr: libc::mq_attr = unsafe { std::mem::zeroed() };
            // SAFETY: there is room for the answer.
            Errno::result(unsafe { libc::mq_getattr(fd.as_raw_fd(), &raw mut attr) })?;
            buf.resize(attr.mq_msgsize as usize, 0);
        }
        // SAFETY: the buffer goes with its size.
        match Errno::result(unsafe {
            libc::mq_receive(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                std::ptr::null_mut(),
            )
        }) {
            Ok(l) => count += l as usize,
            Err(Errno::EINTR) => {}
            Err(Errno::EAGAIN) => return Ok(count),
            Err(e) => return Err(e),
        }
    }
}

pub fn socket(family: i32, socket_type: i32, protocol: i32) -> Result<OwnedFd> {
    // SAFETY: takes no pointers.
    let fd = Errno::result(unsafe { libc::socket(family, socket_type, protocol) })?;
    // SAFETY: the descriptor is new, nobody else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn socketpair(family: i32, socket_type: i32, protocol: i32) -> Result<(OwnedFd, OwnedFd)> {
    let mut pair = [-1; 2];
    // SAFETY: there is room for two.
    Errno::result(unsafe { libc::socketpair(family, socket_type, protocol, pair.as_mut_ptr()) })?;
    // SAFETY: both descriptors are new, nobody else owns them.
    let [a, b] = pair.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    Ok((a, b))
}

/// A socket for ioctls on network interfaces.
pub fn socket_ioctl_fd() -> Result<OwnedFd> {
    // Any does since 4.6, and seccomp may deny us AF_INET.
    socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).or_else(|_| {
        socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_GENERIC,
        )
    })
}

/// `None` drops the binding.
pub fn socket_bind_to_ifname(fd: BorrowedFd<'_>, ifname: Option<&str>) -> Result {
    setsockopt_bytes(
        fd,
        libc::SOL_SOCKET,
        libc::SO_BINDTODEVICE,
        ifname.unwrap_or_default().as_bytes(),
    )
}

/// 0 drops the binding.
pub fn socket_bind_to_ifindex(fd: BorrowedFd<'_>, ifindex: i32) -> Result {
    if ifindex <= 0 {
        return socket_bind_to_ifname(fd, None);
    }
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_BINDTOIFINDEX, ifindex)
}

/// Binds to a random abstract name with more bits than the kernel's, and returns it.
pub fn socket_autobind(fd: BorrowedFd<'_>) -> Result<String> {
    let name = format!("@{}", random_u64());
    bind(fd, &sockaddr_un_set_path(&name)?)?;
    Ok(name)
}

pub fn socket_get_family(fd: BorrowedFd<'_>) -> Result<i32> {
    getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_DOMAIN)
}

fn family_or_unspec(fd: BorrowedFd<'_>, af: i32) -> Result<i32> {
    if af == libc::AF_UNSPEC {
        socket_get_family(fd)
    } else {
        Ok(af)
    }
}

/// In this and the following functions the family is determined for `AF_UNSPEC`.
pub fn socket_set_recvpktinfo(fd: BorrowedFd<'_>, af: i32, b: bool) -> Result {
    let (level, option) = match family_or_unspec(fd, af)? {
        libc::AF_INET => (libc::IPPROTO_IP, libc::IP_PKTINFO),
        libc::AF_INET6 => (libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO),
        libc::AF_NETLINK => (libc::SOL_NETLINK, libc::NETLINK_PKTINFO),
        libc::AF_PACKET => (libc::SOL_PACKET, libc::PACKET_AUXDATA),
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    setsockopt_int(fd, level, option, b.into())
}

pub fn socket_set_unicast_if(fd: BorrowedFd<'_>, af: i32, ifindex: i32) -> Result {
    const IP_UNICAST_IF: i32 = 50;
    const IPV6_UNICAST_IF: i32 = 76;
    socket_set_option(fd, af, IP_UNICAST_IF, IPV6_UNICAST_IF, ifindex.to_be())
}

pub fn socket_set_option(
    fd: BorrowedFd<'_>,
    af: i32,
    opt_ipv4: i32,
    opt_ipv6: i32,
    val: i32,
) -> Result {
    match family_or_unspec(fd, af)? {
        libc::AF_INET => setsockopt_int(fd, libc::IPPROTO_IP, opt_ipv4, val),
        libc::AF_INET6 => setsockopt_int(fd, libc::IPPROTO_IPV6, opt_ipv6, val),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

pub fn socket_set_recverr(fd: BorrowedFd<'_>, af: i32, b: bool) -> Result {
    socket_set_option(fd, af, libc::IP_RECVERR, libc::IPV6_RECVERR, b.into())
}

pub fn socket_set_recvttl(fd: BorrowedFd<'_>, af: i32, b: bool) -> Result {
    socket_set_option(fd, af, libc::IP_RECVTTL, libc::IPV6_RECVHOPLIMIT, b.into())
}

pub fn socket_set_ttl(fd: BorrowedFd<'_>, af: i32, ttl: i32) -> Result {
    socket_set_option(fd, af, libc::IP_TTL, libc::IPV6_UNICAST_HOPS, ttl)
}

pub fn socket_set_freebind(fd: BorrowedFd<'_>, af: i32, b: bool) -> Result {
    socket_set_option(fd, af, libc::IP_FREEBIND, libc::IPV6_FREEBIND, b.into())
}

pub fn socket_set_transparent(fd: BorrowedFd<'_>, af: i32, b: bool) -> Result {
    socket_set_option(
        fd,
        af,
        libc::IP_TRANSPARENT,
        libc::IPV6_TRANSPARENT,
        b.into(),
    )
}

pub fn socket_set_recvfragsize(fd: BorrowedFd<'_>, af: i32, b: bool) -> Result {
    const IP_RECVFRAGSIZE: i32 = 25;
    const IPV6_RECVFRAGSIZE: i32 = 77;
    socket_set_option(fd, af, IP_RECVFRAGSIZE, IPV6_RECVFRAGSIZE, b.into())
}

pub fn socket_get_mtu(fd: BorrowedFd<'_>, af: i32) -> Result<usize> {
    let mtu = match family_or_unspec(fd, af)? {
        libc::AF_INET => getsockopt_int(fd, libc::IPPROTO_IP, libc::IP_MTU)?,
        libc::AF_INET6 => getsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MTU)?,
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    if mtu <= 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(mtu as usize)
    }
}

fn connect_unix_path_simple(fd: BorrowedFd<'_>, path: &str) -> Result {
    connect(fd, &Sockaddr::Unix([path.as_bytes(), &[0]].concat()))
}

/// Connects to the socket inode that an `O_PATH` descriptor refers to.
pub fn connect_unix_inode(fd: BorrowedFd<'_>, inode_fd: BorrowedFd<'_>) -> Result {
    connect_unix_path_simple(fd, &format_proc_fd_path(inode_fd))
}

/// Connects to a socket in the file system, whatever the length of the path.
pub fn connect_unix_path(fd: BorrowedFd<'_>, dir_fd: BorrowedFd<'_>, path: &str) -> Result {
    // An empty one would be taken for an abstract address.
    if path.is_empty() {
        return Err(Errno::EINVAL);
    }
    if is_fdcwd(dir_fd) && path.len() < SUN_PATH_LEN {
        return connect_unix_path_simple(fd, path);
    }
    // There is no connectat(), and no room for longer paths, but there are links in /proc.
    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC;
    let inode_fd = if is_fdroot(dir_fd) {
        nix::fcntl::open(format!("/{path}").as_str(), flags, Mode::empty())?
    } else {
        openat(dir_fd, path, flags, Mode::empty())?
    };
    connect_unix_inode(fd, inode_fd.as_fd())
}

/// A bit mask of the groups a netlink socket is a member of, 32 per element.
pub fn netlink_socket_get_multicast_groups(fd: BorrowedFd<'_>) -> Result<Vec<u32>> {
    let mut size: libc::socklen_t = 0;
    let query = |groups: *mut u32, size: &mut libc::socklen_t| {
        // SAFETY: the pointer goes with its size, or is NULL to ask for the size.
        Errno::result(unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_LIST_MEMBERSHIPS,
                groups.cast(),
                size,
            )
        })
    };
    query(std::ptr::null_mut(), &mut size)?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut groups = vec![0u32; (size as usize).div_ceil(4)];
    let expected = size;
    query(groups.as_mut_ptr(), &mut size)?;
    if size != expected {
        Err(Errno::EIO)
    } else {
        Ok(groups)
    }
}

pub fn socket_get_cookie(fd: BorrowedFd<'_>) -> Result<u64> {
    getsockopt(fd, libc::SOL_SOCKET, libc::SO_COOKIE)
}

/// Maps the precedence bits to a value for `SO_PRIORITY`, exactly like the kernel does.
pub fn tos_to_priority(tos: u8) -> i32 {
    match tos & 0xe0 {
        0xc0 | 0xe0 => 7,
        0xa0 | 0x80 => 6,
        0x60 | 0x40 => 4,
        0x20 => 2,
        _ => 0,
    }
}

/// `fsetxattr()` on a socket, which has no path.
pub(crate) fn socket_setxattr(fd: BorrowedFd<'_>, name: &str, value: &str) -> Result {
    let name = CString::new(name).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the name is NUL terminated, the value goes with its size.
    Errno::result(unsafe {
        libc::fsetxattr(
            fd.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    })
    .map(drop)
}

/// Whether sockets that are not in the file system can have extended attributes (Linux 7.1).
pub fn socket_xattr_supported() -> Result<bool> {
    static CACHED: OnceLock<bool> = OnceLock::new();
    if let Some(b) = CACHED.get() {
        return Ok(*b);
    }
    let fd = socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)?;
    match socket_setxattr(fd.as_fd(), "user.testxxx", "1") {
        Ok(()) => Ok(*CACHED.get_or_init(|| true)),
        Err(e) if errno_is_not_supported(e) || e == Errno::EPERM => {
            Ok(*CACHED.get_or_init(|| false))
        }
        Err(e) => Err(log_debug_errno!(e, "Failed to set test xattr on socket")),
    }
}

#[cfg(test)]
#[path = "tests/socket_util.rs"]
mod tests;
