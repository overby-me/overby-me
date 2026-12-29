//! `bus-socket.c`: authentication, and messages over sockets and pipes.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;

use sd_basic::errno::errno_is_transient;
use sd_basic::fd_util::{borrow_fd, fd_move_above_stdio, safe_close};
use sd_basic::hexdecoct::unhexchar;
use sd_basic::id128::Id128;
use sd_basic::inotify_util::{inotify_add_watch, inotify_init1};
use sd_basic::io_util::{fd_wait_for_event, flush_fd};
use sd_basic::process_util::pid_get_comm;
use sd_basic::random_util::random_u64;
use sd_basic::sd_daemon;
use sd_basic::socket_address::getpeercred;
use sd_basic::socket_util::{
    fd_inc_sndbuf, fd_increase_rxbuf, getpeergroups, getpeerpidfd, getpeersec,
};
use sd_basic::time::{now, usec_add};
use sd_basic::user_util::{parse_uid, uid_is_valid};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field};

use super::address::bus_next_address;
use super::bus::*;
use super::event::{bus_attach_inotify_event, bus_attach_io_events};
use super::message::*;
use super::process::{bus_rqueue_make_room, bus_start_running};
use super::types::*;
use super::util::*;
use crate::ffi::neg;

const SCM_PIDFD: c_int = 4;

const SNDBUF_SIZE: usize = 8 * 1024 * 1024;

const NO_IOVEC: libc::iovec = libc::iovec {
    iov_base: ptr::null_mut(),
    iov_len: 0,
};

/// A constant that nobody writes to, although the type of the pointer would allow it.
const fn constant(s: &'static [u8]) -> libc::iovec {
    libc::iovec {
        iov_base: s.as_ptr().cast_mut().cast(),
        iov_len: s.len(),
    }
}

/// Skips what was written.
unsafe fn iovec_advance(iov: &mut [libc::iovec], index: &mut usize, mut size: usize) {
    while size > 0 {
        let i = &mut iov[*index];
        if i.iov_len > size {
            i.iov_base = i.iov_base.byte_add(size);
            i.iov_len -= size;
            return;
        }
        size -= i.iov_len;
        *i = NO_IOVEC;
        *index += 1;
    }
}

unsafe fn transient_or_errno() -> c_int {
    let e = errno();
    if errno_is_transient(Errno::from_raw(e)) {
        0
    } else {
        -e
    }
}

/// `sendmsg()`, or `writev()` if that is no socket.
unsafe fn write_iovec(b: *mut sd_bus, mh: &libc::msghdr) -> isize {
    if !(*b).prefer_writev {
        let k = libc::sendmsg((*b).output_fd, mh, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL);
        if k >= 0 || errno() != libc::ENOTSOCK {
            return k;
        }
        (*b).prefer_writev = true;
    }
    libc::writev((*b).output_fd, mh.msg_iov, mh.msg_iovlen as c_int)
}

// Authentication

pub(super) unsafe fn bus_socket_auth_needs_write(b: *mut sd_bus) -> bool {
    let iov = &(*b).auth_iovec;
    iov.iter().skip((*b).auth_index).any(|i| i.iov_len > 0)
}

unsafe fn received<'a>(b: *mut sd_bus) -> &'a [u8] {
    if (*b).rbuffer.is_null() {
        &[]
    } else {
        std::slice::from_raw_parts((*b).rbuffer, (*b).rbuffer_size)
    }
}

unsafe fn drop_received(b: *mut sd_bus, n: usize) {
    (*b).rbuffer_size -= n;
    ptr::copy((*b).rbuffer.add(n), (*b).rbuffer, (*b).rbuffer_size);
}

/// The length of the line at the begin.
fn line_length(b: &[u8]) -> Option<usize> {
    b.windows(2).position(|w| w == b"\r\n")
}

/// `None` if it is not `OK` and 32 characters. The inner one is `None` if these are not hexadecimal.
fn parse_ok(line: &[u8]) -> Option<Option<Id128>> {
    let id = line.strip_prefix(b"OK ").filter(|id| id.len() == 32)?;
    let mut bytes = [0; 16];
    for (to, pair) in bytes.iter_mut().zip(id.as_chunks::<2>().0) {
        let (Some(x), Some(y)) = (unhexchar(pair[0]), unhexchar(pair[1])) else {
            return Some(None);
        };
        *to = x << 4 | y;
    }
    Some(Some(Id128::from_bytes(bytes)))
}

/// Expects `DATA` if there was no initial response, which there only is for `ANONYMOUS`, then `OK` with the ID of the server, and
/// `AGREE_UNIX_FD` if that was asked for.
unsafe fn bus_socket_auth_verify_client(b: *mut sd_bus) -> c_int {
    let mut rest = received(b);
    let mut lines = Vec::new();
    while lines.len() < 3
        && let Some(l) = line_length(rest)
    {
        lines.push(&rest[..l]);
        rest = &rest[l + 2..];
    }
    let expected = if (*b).anonymous_auth { 1 } else { 2 } + usize::from((*b).accept_fd);
    if lines.len() < expected {
        return 0;
    }

    let mut lines_read = lines.iter();
    if !(*b).anonymous_auth {
        // Old servers of this library replied with OK to AUTH without a response. That makes no difference.
        let first = lines_read.next();
        if !first.is_some_and(|l| *l == b"DATA" || (l.len() == 3 + 32 && l.starts_with(b"OK "))) {
            return -EPERM;
        }
    }
    let peer = match lines_read.next().and_then(|l| parse_ok(l)) {
        None => return -EPERM,
        Some(None) => return -EINVAL,
        Some(Some(peer)) => peer,
    };
    (*b).auth = if (*b).anonymous_auth {
        BusAuth::Anonymous
    } else {
        BusAuth::External
    };
    let server_id = Id128::from((*b).server_id);
    if !server_id.is_null() && server_id != peer {
        return -EPERM;
    }
    (*b).server_id = peer.into();
    if (*b).accept_fd {
        (*b).can_fds = lines_read
            .next()
            .is_some_and(|l| l.starts_with(b"AGREE_UNIX_FD"));
    }

    // Whatever more there is belongs to the first message.
    let n = lines.iter().take(expected).map(|l| l.len() + 2).sum();
    drop_received(b, n);
    check!(bus_start_running(b));
    1
}

/// The argument after a word, with the space before it.
fn argument<'a>(line: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    line.strip_prefix(word)
        .filter(|rest| rest.is_empty() || rest[0] == b' ')
}

/// What is in an argument like that.
fn unhex_token(p: &[u8]) -> Option<Vec<u8>> {
    let p = p.strip_prefix(b" ")?;
    if !p.len().is_multiple_of(2) {
        return None;
    }
    let token: Option<Vec<u8>> = p
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| Some(unhexchar(c[0])? << 4 | unhexchar(c[1])?))
        .collect();
    token.filter(|t| !t.contains(&0))
}

unsafe fn verify_anonymous_token(b: *mut sd_bus, p: &[u8]) -> bool {
    (*b).anonymous_auth && (p.is_empty() || unhex_token(p).is_some_and(utf8_is_valid))
}

/// Whoever wants that nobody else can connect has to look at `SO_PEERCRED` before there is a bus object. This is only the protocol.
unsafe fn verify_external_token(b: *mut sd_bus, p: &[u8]) -> bool {
    if !(*b).anonymous_auth && !(*b).ucred_valid {
        return false;
    }
    if p.is_empty() {
        return true;
    }
    let uid = unhex_token(p)
        .and_then(|t| String::from_utf8(t).ok())
        .and_then(|t| parse_uid(&t).ok());
    uid.is_some_and(|uid| (*b).anonymous_auth || uid == (*b).ucred.uid)
}

unsafe fn bus_socket_auth_write(b: *mut sd_bus, t: &[u8]) -> c_int {
    let iov = &raw mut (*b).auth_iovec[0];
    let old = (*iov).iov_len;
    let p: *mut u8 = libc::malloc(old + t.len()).cast();
    if p.is_null() {
        return -ENOMEM;
    }
    if old > 0 {
        ptr::copy_nonoverlapping((*iov).iov_base.cast(), p, old);
    }
    ptr::copy_nonoverlapping(t.as_ptr(), p.add(old), t.len());
    *iov = libc::iovec {
        iov_base: p.cast(),
        iov_len: old + t.len(),
    };
    replace(&raw mut (*b).auth_buffer, p.cast());
    (*b).auth_index = 0;
    0
}

/// The reply to a line, except to `BEGIN` after a successful authentication.
unsafe fn auth_reply(b: *mut sd_bus, line: &[u8]) -> Vec<u8> {
    let ok = |b: *mut sd_bus| format!("OK {}\r\n", Id128::from((*b).server_id)).into_bytes();
    if let Some(p) = argument(line, b"AUTH ANONYMOUS") {
        if !verify_anonymous_token(b, p) {
            return b"REJECTED\r\n".to_vec();
        }
        (*b).auth = BusAuth::Anonymous;
        return if p.is_empty() {
            b"DATA\r\n".to_vec()
        } else {
            ok(b)
        };
    }
    if let Some(p) = argument(line, b"AUTH EXTERNAL") {
        if !verify_external_token(b, p) {
            return b"REJECTED\r\n".to_vec();
        }
        (*b).auth = BusAuth::External;
        return if p.is_empty() {
            b"DATA\r\n".to_vec()
        } else {
            ok(b)
        };
    }
    if argument(line, b"AUTH").is_some() {
        return b"REJECTED EXTERNAL ANONYMOUS\r\n".to_vec();
    }
    if line == b"CANCEL" || argument(line, b"ERROR").is_some() {
        (*b).auth = BusAuth::Invalid;
        return b"REJECTED\r\n".to_vec();
    }
    if let Some(p) = argument(line, b"DATA") {
        let good = match (*b).auth {
            BusAuth::Invalid => return b"ERROR\r\n".to_vec(),
            BusAuth::Anonymous => verify_anonymous_token(b, p),
            BusAuth::External => verify_external_token(b, p),
        };
        if good {
            return ok(b);
        }
        (*b).auth = BusAuth::Invalid;
        return b"REJECTED\r\n".to_vec();
    }
    if line == b"NEGOTIATE_UNIX_FD" && (*b).auth != BusAuth::Invalid && (*b).accept_fd {
        (*b).can_fds = true;
        return b"AGREE_UNIX_FD\r\n".to_vec();
    }
    b"ERROR\r\n".to_vec()
}

unsafe fn bus_socket_auth_verify_server(b: *mut sd_bus) -> c_int {
    let buffer = received(b);
    match buffer.first() {
        None => return 0,
        Some(0) => {}
        Some(_) => return -EIO,
    }
    if buffer.len() < 3 {
        return 0;
    }
    if (*b).auth_rbegin == 0 {
        (*b).auth_rbegin = 1;
    }
    let mut processed = 0;
    loop {
        let begin = (*b).auth_rbegin;
        let Some(l) = line_length(&buffer[begin..]) else {
            return processed;
        };
        let line = &buffer[begin..begin + l];
        let next = begin + l + 2;
        if line == b"BEGIN" && (*b).auth != BusAuth::Invalid {
            // Whatever is queued belongs to the authentication, and has to be gone before this ends.
            if bus_socket_auth_needs_write(b) {
                return 1;
            }
            drop_received(b, next);
            return bus_start_running(b);
        }
        let reply = auth_reply(b, line);
        check!(bus_socket_auth_write(b, &reply));
        (*b).auth_rbegin = next;
        processed = 1;
    }
}

unsafe fn bus_socket_auth_verify(b: *mut sd_bus) -> c_int {
    if (*b).is_server {
        bus_socket_auth_verify_server(b)
    } else {
        bus_socket_auth_verify_client(b)
    }
}

unsafe fn bus_socket_write_auth(b: *mut sd_bus) -> c_int {
    if !bus_socket_auth_needs_write(b) {
        return 0;
    }
    let index = (*b).auth_index;
    let iov = &raw mut (*b).auth_iovec;
    let mut mh: libc::msghdr = std::mem::zeroed();
    mh.msg_iov = (*iov).as_mut_ptr().add(index);
    mh.msg_iovlen = (*iov).len() - index;

    // An identity that connect_as() took for SO_PEERCRED belongs here as well.
    let (uid, gid) = ((*b).connect_as_uid, (*b).connect_as_gid);
    let mut control = [0u64; 8];
    if uid_is_valid(uid) || uid_is_valid(gid) {
        let ucred = libc::ucred {
            pid: libc::getpid(),
            uid: if uid_is_valid(uid) {
                uid
            } else {
                libc::getuid()
            },
            gid: if uid_is_valid(gid) {
                gid
            } else {
                libc::getgid()
            },
        };
        let size = size_of::<libc::ucred>() as c_uint;
        mh.msg_control = control.as_mut_ptr().cast();
        mh.msg_controllen = libc::CMSG_SPACE(size) as usize;
        let cmsg = libc::CMSG_FIRSTHDR(&raw const mh);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_CREDENTIALS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(size) as usize;
        libc::CMSG_DATA(cmsg)
            .cast::<libc::ucred>()
            .write_unaligned(ucred);
    }
    let k = write_iovec(b, &mh);
    if k < 0 {
        return transient_or_errno();
    }
    iovec_advance(&mut *iov, &mut (*b).auth_index, k.cast_unsigned());
    // A server only looks at BEGIN when everything was written.
    bus_socket_auth_verify(b)
}

// Reading

/// Room for as many descriptors as one message may have.
#[repr(C, align(8))]
struct Control([MaybeUninit<u8>; 16 + size_of::<c_int>() * BUS_FDS_MAX]);

/// What `recvmsg()` brought beyond the data.
#[derive(Default)]
struct Ancillary {
    /// To be closed by whoever does not take them.
    fds: Vec<OwnedFd>,
    flags: c_int,
}

unsafe fn parse_cmsgs(mh: &libc::msghdr) -> Ancillary {
    let mut a = Ancillary {
        fds: Vec::new(),
        flags: mh.msg_flags,
    };
    let mut cmsg = libc::CMSG_FIRSTHDR(mh);
    while !cmsg.is_null() {
        let (level, type_) = ((*cmsg).cmsg_level, (*cmsg).cmsg_type);
        let data: *const c_int = libc::CMSG_DATA(cmsg).cast::<c_void>().cast();
        let n = ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / size_of::<c_int>();
        let fds = || (0..n).map(|i| OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
        match (level, type_) {
            (libc::SOL_SOCKET, libc::SCM_RIGHTS) => a.fds.extend(fds()),
            (libc::SOL_SOCKET, SCM_PIDFD) => {
                log_debug!("Got unexpected auxiliary pidfd, ignoring.");
                fds().for_each(drop);
            }
            _ => log_debug!(
                "Got unexpected auxiliary data with level={level} and type={type_}, ignoring."
            ),
        }
        cmsg = libc::CMSG_NXTHDR(mh, cmsg);
    }
    a
}

/// Reads until the buffer has `size` bytes, or less. `None` if there is nothing right now.
unsafe fn receive(b: *mut sd_bus, size: usize) -> std::result::Result<Option<Ancillary>, c_int> {
    let p = libc::realloc((*b).rbuffer.cast(), size);
    if p.is_null() {
        return Err(-ENOMEM);
    }
    (*b).rbuffer = p.cast();
    let mut iov = libc::iovec {
        iov_base: (*b).rbuffer.add((*b).rbuffer_size).cast(),
        iov_len: size - (*b).rbuffer_size,
    };

    let mut k = -1;
    let mut a = Ancillary::default();
    if !(*b).prefer_readv {
        let mut control = MaybeUninit::<Control>::uninit();
        let mut mh: libc::msghdr = std::mem::zeroed();
        mh.msg_iov = &raw mut iov;
        mh.msg_iovlen = 1;
        mh.msg_control = control.as_mut_ptr().cast();
        mh.msg_controllen = size_of::<Control>();
        k = libc::recvmsg(
            (*b).input_fd,
            &raw mut mh,
            libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
        );
        if k >= 0 {
            a = parse_cmsgs(&mh);
        } else if errno() == libc::ENOTSOCK {
            (*b).prefer_readv = true;
        }
    }
    if (*b).prefer_readv {
        k = libc::readv((*b).input_fd, &raw const iov, 1);
    }
    if k < 0 {
        return match transient_or_errno() {
            0 => Ok(None),
            r => Err(r),
        };
    }
    if k == 0 {
        return Err(-ECONNRESET);
    }
    if a.flags & libc::MSG_TRUNC != 0 {
        return Err(-libc::EXFULL);
    }
    (*b).rbuffer_size += k.cast_unsigned();
    Ok(Some(a))
}

unsafe fn bus_socket_read_auth(b: *mut sd_bus) -> c_int {
    let r = bus_socket_auth_verify(b);
    if r != 0 {
        return r;
    }
    let n = ((*b).rbuffer_size * 2).clamp(256, BUS_AUTH_SIZE_MAX);
    if (*b).rbuffer_size >= n {
        return -ENOBUFS;
    }
    let a = match receive(b, n) {
        Ok(Some(a)) => a,
        Ok(None) => return 0,
        Err(r) => return r,
    };
    if a.flags & libc::MSG_CTRUNC != 0 {
        return -libc::ECHRNG;
    }
    if !a.fds.is_empty() {
        // Nobody sends any before the first message. They are closed.
        return -EIO;
    }
    match bus_socket_auth_verify(b) {
        0 => 1,
        r => r,
    }
}

unsafe fn bus_socket_setup(b: *mut sd_bus) {
    // As large as is allowed.
    let _ = fd_increase_rxbuf(borrow_fd((*b).input_fd), SNDBUF_SIZE);
    let _ = fd_inc_sndbuf(borrow_fd((*b).output_fd), SNDBUF_SIZE);
    (*b).message_version = 1;
}

unsafe fn bus_get_peercred(b: *mut sd_bus) {
    let fd = borrow_fd((*b).input_fd);
    if let Ok(ucred) = getpeercred(fd) {
        (*b).ucred = ucred;
        (*b).ucred_valid = true;
    }
    let unexpected = |e: &Errno| !matches!(e, Errno::EOPNOTSUPP | Errno::ENOPROTOOPT);
    match getpeersec(fd) {
        Ok(label) => replace(&raw mut (*b).label, to_c(label)),
        Err(e) if unexpected(&e) => {
            log_debug_errno!(e, "Failed to determine peer security context, ignoring");
        }
        Err(_) => {}
    }
    match getpeergroups(fd) {
        Ok(groups) => (*b).groups = Some(groups),
        Err(e) if unexpected(&e) => {
            log_debug_errno!(e, "Failed to determine peer's group list, ignoring");
        }
        Err(_) => {}
    }
    match getpeerpidfd(fd) {
        Ok(pidfd) => safe_close(std::mem::replace(&mut (*b).pidfd, pidfd.into_raw_fd())),
        Err(e) => {
            log_debug_errno!(e, "Failed to determine peer pidfd, ignoring");
        }
    }

    // The name of its socket may say who the peer is, see bind_description(). A NUL byte has to be left at the end.
    (*b).sockaddr_peer = SockAddr::zeroed();
    let mut l = size_of::<SockAddr>() as libc::socklen_t - 1;
    let r = libc::getpeername(
        (*b).input_fd,
        (&raw mut (*b).sockaddr_peer).cast(),
        &raw mut l,
    );
    (*b).sockaddr_size_peer = if r < 0 { 0 } else { l };
}

unsafe fn bus_socket_start_auth_client(b: *mut sd_bus) -> c_int {
    // Everything at once, without waiting for the replies. The name is the one that the reference implementation uses: "anonymous".
    let auth: &[u8] = if (*b).anonymous_auth {
        b"\0AUTH ANONYMOUS 616e6f6e796d6f7573\r\n"
    } else {
        b"\0AUTH EXTERNAL\r\nDATA\r\n"
    };
    (*b).auth_iovec = if (*b).accept_fd {
        [
            constant(auth),
            constant(b"NEGOTIATE_UNIX_FD\r\n"),
            constant(b"BEGIN\r\n"),
        ]
    } else {
        [constant(auth), constant(b"BEGIN\r\n"), NO_IOVEC]
    };
    bus_socket_write_auth(b)
}

pub(super) unsafe fn bus_socket_start_auth(b: *mut sd_bus) -> c_int {
    bus_get_peercred(b);
    bus_set_state(b, BusState::Authenticating);
    (*b).auth_timeout = usec_add(now(libc::CLOCK_MONOTONIC), BUS_AUTH_TIMEOUT);

    // Only these can pass descriptors.
    let is_unix = |fd| sd_daemon::sd_is_socket(borrow_fd(fd), libc::AF_UNIX, 0, Some(false));
    if is_unix((*b).input_fd) != Ok(true) || is_unix((*b).output_fd) != Ok(true) {
        (*b).accept_fd = false;
    }
    if (*b).is_server {
        bus_socket_read_auth(b)
    } else {
        bus_socket_start_auth_client(b)
    }
}

// Connecting

/// Watches all parts of the path of the socket, so that something happens when it may be there. What happens is not looked at, everything
/// is just tried again.
unsafe fn bus_socket_inotify_setup(b: *mut sd_bus, path: &[u8]) -> Result {
    if (*b).inotify_fd < 0 {
        let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?;
        (*b).inotify_fd = fd_move_above_stdio(fd).into_raw_fd();
    }
    let fd = borrow_fd((*b).inotify_fd);
    let path = str::from_utf8(path).ok().ok_or(Errno::EINVAL)?;
    let mut absolute = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", sd_basic::path_util::safe_getcwd()?)
    };

    // Of the innermost directory that exists it matters if something appears in it, of all above it if they go away.
    let mut new_watches = vec![inotify_add_watch(
        fd,
        "/",
        libc::IN_CREATE | libc::IN_MOVED_TO,
    )?];
    let mut done = 0;
    let mut max_follow = 32;
    loop {
        let rest = &absolute[done..];
        let slashes = rest.bytes().take_while(|b| *b == b'/').count();
        let l = rest[slashes..].find('/').unwrap_or(rest.len() - slashes);
        let name = &rest[slashes..slashes + l];
        if slashes + l == 0 {
            break;
        }
        if name.is_empty() {
            // A slash at the end is for a directory.
            return Err(Errno::EISDIR);
        }
        let next = done + slashes + l;
        if name == "." {
            done = next;
            continue;
        }
        let prefix = &absolute[..next];
        let mask = libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_ATTRIB
            | libc::IN_CREATE
            | libc::IN_MOVED_TO
            | libc::IN_DONT_FOLLOW;
        match inotify_add_watch(fd, prefix, mask) {
            Ok(wd) => new_watches.push(wd),
            // It is not there yet, or there is a cycle right now.
            Err(Errno::ENOENT | Errno::ELOOP) => break,
            Err(e) => return Err(e),
        }

        let destination = match std::fs::read_link(prefix) {
            Ok(d) => d.into_os_string().into_string().ok().ok_or(Errno::EINVAL)?,
            Err(e) if e.raw_os_error() == Some(EINVAL) => {
                done = next;
                continue;
            }
            Err(e) => return Err(sd_basic::errno::errno_of(&e)),
        };
        if destination.is_empty() {
            return Err(Errno::EINVAL);
        }
        if max_follow == 0 {
            return Err(Errno::ELOOP);
        }
        max_follow -= 1;
        if destination.starts_with('/') {
            absolute = destination + &absolute[next..];
            done = 0;
        } else {
            absolute = format!("{}/{destination}{}", &absolute[..done], &absolute[next..]);
        }
    }

    for wd in &(*b).inotify_watches {
        if !new_watches.contains(wd) {
            libc::inotify_rm_watch(fd.as_raw_fd(), *wd);
        }
    }
    (*b).inotify_watches = new_watches;
    Ok(())
}

/// Gives our end of the socket a name that says who we are, for tools and the server: something random, the name of the process, and the
/// description of the connection.
unsafe fn bind_description(b: *mut sd_bus, fd: c_int) -> c_int {
    let mut description = ptr::null();
    sd_bus_get_description(b, &raw mut description);
    let comm = pid_get_comm(0).ok().filter(|comm| !comm.contains('/'));
    if description.is_null() && comm.is_none() {
        // The kernel makes up a name.
        return 0;
    }
    let mut address: libc::sockaddr_un = std::mem::zeroed();
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // The first byte stays 0, which is what makes the name one that is not in the file system.
    let mut name = format!(
        "\0{:x}/bus/{}/",
        random_u64(),
        comm.as_deref().unwrap_or_default()
    )
    .into_bytes();
    name.extend_from_slice(opt_cs(description).unwrap_or_default());
    name.truncate(address.sun_path.len());
    for (to, from) in address.sun_path.iter_mut().zip(&name) {
        *to = *from as c_char;
    }
    let l = std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len();
    if libc::bind(fd, (&raw const address).cast(), l as libc::socklen_t) < 0 {
        -errno()
    } else {
        0
    }
}

/// Connects, as somebody else if `uid=` or `gid=` is in the address, so that the peer sees these.
unsafe fn connect_as(b: *mut sd_bus) -> c_int {
    let (uid, gid) = ((*b).connect_as_uid, (*b).connect_as_gid);
    let connect = || {
        Errno::result(libc::connect(
            (*b).input_fd,
            (&raw const (*b).sockaddr).cast(),
            (*b).sockaddr_size,
        ))
        .map(drop)
    };
    let r = if !uid_is_valid(uid) && !uid_is_valid(gid) {
        connect()
    } else {
        ::sd_bus::run_in_child(c"(sd-setresuid)", || {
            Errno::result(libc::setgroups(0, ptr::null()))?;
            if uid_is_valid(gid) {
                Errno::result(libc::setresgid(gid, gid, gid))?;
            }
            if uid_is_valid(uid) {
                Errno::result(libc::setresuid(uid, uid, uid))?;
            }
            connect()
        })
    };
    r.map_or_else(neg, |()| 0)
}

/// The path of a socket in the file system.
unsafe fn file_system_path(b: *mut sd_bus) -> Option<Vec<u8>> {
    let un = (&raw const (*b).sockaddr).cast::<libc::sockaddr_un>();
    if (*b).sockaddr.family() != libc::AF_UNIX || (*un).sun_path[0] == 0 {
        return None;
    }
    Some(
        (*un)
            .sun_path
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect(),
    )
}

/// A socket for the address, above the descriptors that have a meaning.
pub(super) unsafe fn bus_socket_new(b: *mut sd_bus) -> c_int {
    let fd = libc::socket(
        (*b).sockaddr.family(),
        libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    );
    if fd < 0 { -errno() } else { fd }
}

pub(super) unsafe fn bus_socket_take(b: *mut sd_bus, fd: c_int) {
    let fd = fd_move_above_stdio(OwnedFd::from_raw_fd(fd)).into_raw_fd();
    (*b).input_fd = fd;
    (*b).output_fd = fd;
    bus_socket_setup(b);
}

pub(super) unsafe fn bus_socket_connect(b: *mut sd_bus) -> c_int {
    let mut inotify_done = false;
    loop {
        log_debug!(
            "sd-bus: starting bus {} by connecting to {}...",
            Na((*b).description),
            Na((*b).address)
        );
        let mut fd = Fd(check!(bus_socket_new(b)));
        if (*b).sockaddr.family() == libc::AF_UNIX {
            check!(bind_description(b, fd.0));
        }
        bus_socket_take(b, fd.take());
        let r = connect_as(b);
        if r == 0 {
            break;
        }
        if r == -libc::EINPROGRESS {
            bus_close_inotify_fd(b);
            // It is this already, unless we waited for the socket to appear.
            bus_set_state(b, BusState::Opening);
            return 1;
        }
        // It is not there, or it is from somebody who is gone.
        let path = match r {
            _ if !(*b).watch_bind => None,
            r if r == -ENOENT || r == -ECONNREFUSED => file_system_path(b),
            _ => None,
        };
        let Some(path) = path else {
            return r;
        };
        bus_close_io_fds(b);
        if inotify_done {
            bus_set_state(b, BusState::WatchBind);
            return 1;
        }
        if let Err(e) = bus_socket_inotify_setup(b, &path) {
            bus_close_inotify_fd(b);
            return neg(e);
        }
        // It may have appeared before we watched, so try once more.
        inotify_done = true;
    }
    bus_close_inotify_fd(b);
    bus_socket_start_auth(b)
}

pub(super) unsafe fn bus_socket_exec(b: *mut sd_bus) -> c_int {
    log_debug!(
        "sd-bus: starting bus {} with {}...",
        Na((*b).description),
        Na((*b).exec_path)
    );
    let mut s = [-1; 2];
    if libc::socketpair(
        libc::AF_UNIX,
        libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        0,
        s.as_mut_ptr(),
    ) < 0
    {
        return -errno();
    }
    let (mut ours, theirs) = (Fd(s[0]), Fd(s[1]));
    let only_path = [(*b).exec_path, ptr::null_mut()];
    let argv = if (*b).exec_argv.is_null() {
        only_path.as_ptr()
    } else {
        (*b).exec_argv
    };

    let pid = match ::sd_bus::fork_for_child() {
        Ok(pid) => pid,
        Err(e) => return -(e as c_int),
    };
    if pid == 0 {
        // Another thread may have had any lock, so only what is async-signal-safe is allowed here.
        libc::prctl(libc::PR_SET_NAME, c"(sd-busexec)".as_ptr());
        ::sd_bus::reset_signals();
        let flags = libc::fcntl(theirs.0, libc::F_GETFL);
        // No program expects that of its standard input.
        libc::fcntl(theirs.0, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        if libc::dup2(theirs.0, 0) >= 0 && libc::dup2(theirs.0, 1) >= 0 {
            libc::close_range(3, c_uint::MAX, 0);
            // select() cannot use more, and who can uses more raises the limit.
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) >= 0 && limit.rlim_cur > 1024 {
                limit.rlim_cur = 1024;
                libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit);
            }
            libc::execvp((*b).exec_path, argv.cast());
        }
        libc::_exit(libc::EXIT_FAILURE);
    }
    (*b).busexec_pid = pid;
    drop(theirs);
    bus_socket_take(b, ours.take());
    bus_socket_start_auth(b)
}

pub(super) unsafe fn bus_socket_take_fd(b: *mut sd_bus) -> c_int {
    bus_socket_setup(b);
    bus_socket_start_auth(b)
}

// Messages

unsafe fn bus_message_setup_iovec(m: *mut sd_bus_message) -> c_int {
    if !(*m).iovec.is_empty() {
        return 0;
    }
    let mut iovec = vec![libc::iovec {
        iov_base: (*m).header.cast(),
        iov_len: bus_message_body_begin(m),
    }];
    for part in parts(m) {
        let r = bus_body_part_map(part);
        if r < 0 {
            (*m).poisoned = true;
            return r;
        }
        iovec.push(libc::iovec {
            iov_base: (*part).data.cast(),
            iov_len: (*part).size,
        });
    }
    (*m).iovec = iovec;
    0
}

/// Writes from `index` on, and adds how much that was. 0 if nothing can be written right now.
pub(super) unsafe fn bus_socket_write_message(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    index: &mut usize,
) -> c_int {
    if *index >= bus_message_size(m) {
        return 0;
    }
    check!(bus_message_setup_iovec(m));
    let mut iov = (*m).iovec.clone();
    let mut j = 0;
    iovec_advance(&mut iov, &mut j, *index);

    let mut mh: libc::msghdr = std::mem::zeroed();
    mh.msg_iov = iov.as_mut_ptr();
    mh.msg_iovlen = iov.len();
    let mut control = Vec::new();
    if (*m).n_fds > 0 && *index == 0 {
        let size = ((*m).n_fds * size_of::<c_int>()) as c_uint;
        let space = libc::CMSG_SPACE(size) as usize;
        control.resize(space.div_ceil(8), 0u64);
        mh.msg_control = control.as_mut_ptr().cast();
        mh.msg_controllen = space;
        let cmsg = libc::CMSG_FIRSTHDR(&raw const mh);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(size) as usize;
        ptr::copy_nonoverlapping((*m).fds.cast::<u8>(), libc::CMSG_DATA(cmsg), size as usize);
    }
    let k = write_iovec(bus, &mh);
    if k < 0 {
        return transient_or_errno();
    }
    *index += k.cast_unsigned();
    1
}

/// How long the next message is, or how much is needed to know that.
unsafe fn bus_socket_read_message_need(bus: *mut sd_bus) -> std::result::Result<usize, c_int> {
    let Some(header) = received(bus).first_chunk::<HEADER_SIZE>() else {
        // No message is shorter: each one has at least one field.
        return Ok(HEADER_SIZE + 8);
    };
    let u32_at = |i: usize| {
        let bytes = [header[i], header[i + 1], header[i + 2], header[i + 3]];
        match header[0] {
            b'l' => Ok(u32::from_le_bytes(bytes)),
            b'B' => Ok(u32::from_be_bytes(bytes)),
            _ => Err(-EBADMSG),
        }
    };
    let (body_size, fields_size) = (u32_at(4)? as usize, u32_at(12)? as usize);
    let sum = HEADER_SIZE
        .saturating_add(align8(fields_size))
        .saturating_add(body_size);
    if sum >= BUS_MESSAGE_SIZE_MAX {
        return Err(-ENOBUFS);
    }
    Ok(sum)
}

unsafe fn bus_socket_make_message(bus: *mut sd_bus, size: usize) -> c_int {
    check!(bus_rqueue_make_room(bus));
    let rest = &received(bus)[size..];
    let mut b: *mut u8 = ptr::null_mut();
    if !rest.is_empty() {
        b = libc::malloc(rest.len()).cast();
        if b.is_null() {
            return -ENOMEM;
        }
        ptr::copy_nonoverlapping(rest.as_ptr(), b, rest.len());
    }

    let mut t = Owned::NULL;
    let r = bus_message_from_malloc(
        bus,
        (*bus).rbuffer.cast(),
        size,
        (*bus).fds,
        (*bus).n_fds,
        (*bus).got_ctrunc,
        ptr::null(),
        t.out(),
    );
    if r == -EBADMSG {
        log_debug_errno_field!(
            Errno::EBADMSG,
            "Received invalid message from connection {}, dropping.",
            Na((*bus).description)
        );
        free((*bus).rbuffer);
        // C forgets to close them.
        close_many((*bus).fds, (*bus).n_fds);
        free((*bus).fds);
    } else if r < 0 {
        free(b);
        return r;
    }
    (*bus).rbuffer = b;
    (*bus).rbuffer_size -= size;
    (*bus).fds = ptr::null_mut();
    (*bus).n_fds = 0;
    (*bus).got_ctrunc = false;
    if !t.0.is_null() {
        (*bus).read_counter += 1;
        (*t.0).read_counter = (*bus).read_counter;
        let queued = bus_message_ref_queued(t.0, bus);
        (*bus).rqueue.push_back(queued);
    }
    1
}

/// The descriptors belong to the message that is being read.
unsafe fn take_fds(bus: *mut sd_bus, a: Ancillary) -> c_int {
    if !(*bus).can_fds {
        return if a.fds.is_empty() { 0 } else { -EIO };
    }
    // If the kernel left some out before, nobody knows how many, and the numbers of these would be wrong. So they are closed. The
    // message can be read, but not the descriptors that are not there.
    if !(*bus).got_ctrunc && !a.fds.is_empty() {
        let n = (*bus).n_fds + a.fds.len();
        let new = libc::realloc((*bus).fds.cast(), n * size_of::<c_int>());
        if new.is_null() {
            return -ENOMEM;
        }
        (*bus).fds = new.cast();
        for fd in a.fds {
            (*bus)
                .fds
                .add((*bus).n_fds)
                .write(fd_move_above_stdio(fd).into_raw_fd());
            (*bus).n_fds += 1;
        }
    }
    if a.flags & libc::MSG_CTRUNC != 0 {
        (*bus).got_ctrunc = true;
    }
    0
}

/// 1 if something was read, which may not be all of a message.
pub(super) unsafe fn bus_socket_read_message(bus: *mut sd_bus) -> c_int {
    macro_rules! need {
        () => {
            match bus_socket_read_message_need(bus) {
                Ok(need) if (*bus).rbuffer_size >= need => {
                    return bus_socket_make_message(bus, need);
                }
                Ok(need) => need,
                Err(r) => return r,
            }
        };
    }
    let need = need!();
    let a = match receive(bus, need) {
        Ok(Some(a)) => a,
        Ok(None) => return 0,
        Err(r) => return r,
    };
    check!(take_fds(bus, a));
    need!();
    1
}

// States

pub(super) unsafe fn bus_socket_process_opening(b: *mut sd_bus) -> c_int {
    let fd = borrow_fd((*b).output_fd);
    let events = match fd_wait_for_event(fd.as_fd(), libc::POLLOUT, 0) {
        Ok(events) => events,
        Err(e) if errno_is_transient(e) => return 0,
        Err(e) => return neg(e),
    };
    if events & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) == 0 {
        return 0;
    }
    let mut error: c_int = 0;
    let mut l = size_of::<c_int>() as libc::socklen_t;
    let r = libc::getsockopt(
        fd.as_raw_fd(),
        libc::SOL_SOCKET,
        libc::SO_ERROR,
        (&raw mut error).cast(),
        &raw mut l,
    );
    if r < 0 {
        error = errno();
    } else if error == 0 && events & (libc::POLLERR | libc::POLLHUP) != 0 {
        error = ECONNREFUSED;
    }
    if error == 0 {
        return bus_socket_start_auth(b);
    }
    (*b).last_connect_error = error;
    bus_next_address(b)
}

pub(super) unsafe fn bus_socket_process_authenticating(b: *mut sd_bus) -> c_int {
    if now(libc::CLOCK_MONOTONIC) >= (*b).auth_timeout {
        return -ETIMEDOUT;
    }
    match bus_socket_write_auth(b) {
        0 => bus_socket_read_auth(b),
        r => r,
    }
}

pub(super) unsafe fn bus_socket_process_watch_bind(b: *mut sd_bus) -> c_int {
    match flush_fd(borrow_fd((*b).inotify_fd)) {
        Ok(0) => return 0,
        Ok(_) => {}
        Err(e) => return neg(e),
    }
    log_debug!("Got inotify event on bus {}.", Na((*b).description));
    let r = check!(bus_socket_connect(b));
    check!(bus_attach_io_events(b));
    check!(bus_attach_inotify_event(b));
    r
}
