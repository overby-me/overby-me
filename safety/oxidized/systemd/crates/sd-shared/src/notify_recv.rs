//! `src/shared/notify-recv.c`: the receiving side of `sd_notify()`, for
//! programs that wait for a child of theirs to become ready.

use std::os::fd::{AsFd, OwnedFd, RawFd};

use sd_basic::async_util::asynchronous_close_many;
use sd_basic::constants::{NOTIFY_BUFFER_MAX, NOTIFY_FD_MAX};
use sd_basic::errno::errno_is_transient;
use sd_basic::pidref::PidRef;
use sd_basic::process_util::pid_is_valid;
use sd_basic::socket_util::{cmsg_space, recvmsg_safe, setsockopt_int, socket, socket_autobind};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning,
    log_warning_errno_field,
};

const SO_PASSPIDFD: libc::c_int = 76;
const SO_PASSRIGHTS: libc::c_int = 83;

/// A socket under a random name, and what to set `$NOTIFY_SOCKET` to.
pub fn notify_socket_prepare() -> Result<(OwnedFd, String)> {
    notify_socket_prepare_full(false)
}

/// The same for a server that takes descriptors, to be read with [`sd_basic::notify_recv`].
pub fn notify_socket_prepare_full(accept_fds: bool) -> Result<(OwnedFd, String)> {
    let socket_type = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let socket = socket(libc::AF_UNIX, socket_type, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to create notification socket"))?;
    let fd = socket.as_fd();
    let path = socket_autobind(fd)
        .map_err(|e| log_debug_errno!(e, "Failed to bind notification socket"))?;

    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
        .map_err(|e| log_debug_errno!(e, "Failed to enable SO_PASSCRED on notification socket"))?;
    // Newer kernels only.
    if let Err(e) = setsockopt_int(fd, libc::SOL_SOCKET, SO_PASSPIDFD, 1) {
        log_debug_errno!(
            e,
            "Failed to enable SO_PASSPIDFD on notification socket, ignoring"
        );
    }
    if !accept_fds && let Err(e) = setsockopt_int(fd, libc::SOL_SOCKET, SO_PASSRIGHTS, 0) {
        log_debug_errno!(
            e,
            "Failed to disable SO_PASSRIGHTS on notification socket, ignoring"
        );
    }
    Ok((socket, path))
}

/// Receives a message and who sent it. An invalid message is ignored, i.e.
/// reported as EAGAIN like no message at all. Descriptors are closed.
pub fn notify_recv(fd: &OwnedFd) -> Result<(String, PidRef)> {
    let mut buf = [0u8; NOTIFY_BUFFER_MAX];
    let control_size = cmsg_space(size_of::<libc::ucred>())
        + cmsg_space(size_of::<RawFd>())
        + cmsg_space(size_of::<RawFd>() * NOTIFY_FD_MAX);
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    let mut m = recvmsg_safe(fd.as_fd(), &mut buf, control_size, flags).map_err(|e| match e {
        e if errno_is_transient(e) => Errno::EAGAIN,
        Errno::ECHRNG => {
            log_warning_errno_field!(
                e,
                "Got message with truncated control data (unexpected fds sent?), ignoring."
            );
            Errno::EAGAIN
        }
        Errno::EXFULL => {
            log_warning_errno_field!(e, "Got message with truncated payload data, ignoring.");
            Errno::EAGAIN
        }
        e => log_error_errno!(e, "Failed to receive notification message"),
    })?;
    let fds = std::mem::take(&mut m.fds);
    if !fds.is_empty() {
        log_debug!("Received fds via notification while none is expected, closing all.");
        asynchronous_close_many(fds);
    }

    let Some(ucred) = m.ucred().filter(|u| pid_is_valid(u.pid)) else {
        log_warning!("Got notification datagram lacking valid credential information, ignoring.");
        return Err(Errno::EAGAIN);
    };
    // A single trailing NUL is tolerated.
    let data = &buf[..m.size];
    let text = data.strip_suffix(&[0]).unwrap_or(data);
    if text.contains(&0) {
        log_warning!("Got notification message with embedded NUL, ignoring.");
        return Err(Errno::EAGAIN);
    }
    let mut sender = PidRef::from_pid(ucred.pid);
    sender.fd = m.pidfd.take();
    Ok((String::from_utf8_lossy(text).into_owned(), sender))
}
