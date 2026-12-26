//! The receiving side of sd_notify(), including descriptors.

use crate::async_util::asynchronous_close_many;
use crate::constants::{NOTIFY_BUFFER_MAX, NOTIFY_FD_MAX};
use crate::errno::errno_is_transient;
use crate::fdset::FdSet;
use crate::log::LOG_WARNING;
use crate::pidref::PidRef;
use crate::process_util::pid_is_valid;
use crate::socket_util::{ReceivedMessage, cmsg_space, recvmsg_safe};
use crate::strv::strv_split_newlines;
use crate::{Errno, Result};
use std::os::fd::{BorrowedFd, RawFd};

pub struct NotifyMessage {
    /// The lines of the message, usually assignments.
    pub tags: Vec<String>,
    pub ucred: libc::ucred,
    /// The sender, with a pidfd if the kernel sent one.
    pub pidref: PidRef,
    pub fds: FdSet,
}

/// Lines that are not UTF-8 are left out: they are invalid in any field, but do not matter to the
/// other ones.
fn valid_lines(data: &[u8]) -> String {
    let lines = data.split(|c| *c == b'\n').filter_map(|line| {
        std::str::from_utf8(line)
            .inspect_err(|_| {
                log_warning!("Line in notification message is not UTF-8 clean, ignoring.")
            })
            .ok()
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn parse(m: &ReceivedMessage, data: &[u8]) -> Option<(Vec<String>, libc::ucred)> {
    let Some(ucred) = m.ucred().filter(|c| pid_is_valid(c.pid)) else {
        log_warning!("Got notification datagram lacking valid credential information, ignoring.");
        return None;
    };
    // A single one at the end is fine.
    let data = data.strip_suffix(&[0]).unwrap_or(data);
    if data.contains(&0) {
        log_warning!("Got notification message with embedded NUL, ignoring.");
        return None;
    }
    let tags = strv_split_newlines(&valid_lines(data));
    if tags.is_none() {
        log_warning!("Got notification message with a backslash at the end, ignoring.");
    }
    Some((tags?, ucred))
}

/// Receives one message. An invalid one is to be ignored, so it is reported as `EAGAIN` like none at
/// all. Closing descriptors may block, so use `FdSet::close(true)` for those that remain.
pub fn notify_recv_with_fds_strv(fd: BorrowedFd<'_>) -> Result<NotifyMessage> {
    let mut buffer = [0; NOTIFY_BUFFER_MAX];
    let control_size = cmsg_space(size_of::<libc::ucred>())
        + cmsg_space(size_of::<RawFd>())
        + cmsg_space(size_of::<RawFd>() * NOTIFY_FD_MAX);
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    let mut m = match recvmsg_safe(fd, &mut buffer, control_size, flags) {
        Ok(m) => m,
        Err(e) if errno_is_transient(e) => return Err(Errno::EAGAIN),
        Err(e @ Errno::ECHRNG) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Got message with truncated control data (too many fds sent?), ignoring."
            );
            return Err(Errno::EAGAIN);
        }
        Err(e @ Errno::EXFULL) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Got message with truncated payload data, ignoring."
            );
            return Err(Errno::EAGAIN);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to receive notification message"
            ));
        }
    };

    let Some((tags, ucred)) = parse(&m, &buffer[..m.size]) else {
        asynchronous_close_many(m.fds);
        return Err(Errno::EAGAIN);
    };
    let mut fds = FdSet::new();
    for fd in std::mem::take(&mut m.fds) {
        fds.put(fd);
    }
    let mut pidref = PidRef::from_pid(ucred.pid);
    pidref.fd = m.pidfd.take();
    Ok(NotifyMessage {
        tags,
        ucred,
        pidref,
        fds,
    })
}

#[cfg(test)]
#[path = "tests/notify_recv.rs"]
mod tests;
