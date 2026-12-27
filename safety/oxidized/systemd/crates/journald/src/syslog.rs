//! `src/journal/journald-syslog.c`: /dev/log, and forwarding to a syslog daemon.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::rc::Rc;

use sd_basic::log::{LOG_INFO, LOG_WARNING, log_pri};
use sd_basic::parse_util::parse_pid;
use sd_basic::path_util::NAME_MAX;
use sd_basic::process_util::{getpid_cached, pid_is_valid};
use sd_basic::sd_messages::SD_MESSAGE_FORWARD_SYSLOG_MISSED;
use sd_basic::socket_address::sockaddr_un_set_path;
use sd_basic::syslog_util::syslog_parse_priority;
use sd_basic::time::{USEC_PER_SEC, Usec, localtime_or_gmtime_usec, now};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_event::{Fired, PRIORITY_NORMAL, SourceId};
use sd_journal::log_ratelimit_full_errno;

use crate::client::client_context_check_keep_log;
use crate::console::{header, manager_forward_console};
use crate::context::{client_context_get, client_context_test_priority};
use crate::kmsg::manager_forward_kmsg;
use crate::manager::*;
use crate::wall::manager_forward_wall;

/// How often to say that messages were not forwarded
const WARN_FORWARD_SYSLOG_MISSED_USEC: Usec = 30 * USEC_PER_SEC;

const WHITESPACE: &[u8] = b" \t\n\r";

/// Sends one datagram to `path`, in the name of somebody else if there is a `ucred`.
fn sendmsg_as(
    fd: BorrowedFd<'_>,
    path: &sd_basic::socket_address::RawSockaddr,
    data: &[u8],
    ucred: Option<&libc::ucred>,
) -> Result {
    const SPACE: usize = sd_basic::socket_util::cmsg_space(size_of::<libc::ucred>());
    let mut control = [0u64; SPACE.div_ceil(8)];
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // SAFETY: a plain structure, for which all zeroes means that there is nothing.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_name = path.as_ptr().cast_mut().cast();
    mh.msg_namelen = path.len();
    mh.msg_iov = &raw mut iov;
    mh.msg_iovlen = 1;
    if let Some(ucred) = ucred {
        mh.msg_control = control.as_mut_ptr().cast();
        mh.msg_controllen = SPACE as _;
        // SAFETY: the header refers to `control`, which has room for a message.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const mh) };
        // SAFETY: points into `control`, or is NULL if there was no room.
        let header = unsafe { cmsg.as_mut() }.ok_or(Errno::ENOBUFS)?;
        header.cmsg_level = libc::SOL_SOCKET;
        header.cmsg_type = libc::SCM_CREDENTIALS;
        // SAFETY: only calculates.
        header.cmsg_len = unsafe { libc::CMSG_LEN(size_of::<libc::ucred>() as _) } as _;
        mh.msg_controllen = header.cmsg_len;
        // SAFETY: the data follow the header.
        let p = unsafe { libc::CMSG_DATA(cmsg) }.cast::<libc::ucred>();
        // SAFETY: there is room for the structure, as SPACE is calculated from its size.
        unsafe { p.write_unaligned(*ucred) };
    }
    // SAFETY: all buffers that the header refers to outlive the call.
    let r = unsafe { libc::sendmsg(fd.as_raw_fd(), &raw const mh, libc::MSG_NOSIGNAL) };
    Errno::result(r).map(drop)
}

/// The time stamp of the message gets lost, there is no way to set it.
fn forward_syslog_iovec(m: &mut Manager, data: &[u8], ucred: Option<&libc::ucred>) {
    let j = format!("{}/syslog", m.runtime_directory);
    let sa = match sockaddr_un_set_path(&j) {
        Ok(sa) => sa.to_raw(),
        Err(e) => {
            log_debug_errno!(
                e,
                "Forwarding socket path {j} too long for AF_UNIX, not forwarding"
            );
            return;
        }
    };
    let Some(fd) = m.syslog_fd.as_ref().map(|fd| fd.as_fd()) else {
        return;
    };

    let mut r = sendmsg_as(fd, &sa, data, ucred);
    if let (Some(ucred), Err(Errno::ESRCH | Errno::EPERM)) = (ucred, r) {
        // The sender is gone by now, or we do not have CAP_SYS_ADMIN: do it in our name.
        let u = libc::ucred {
            pid: getpid_cached(),
            ..*ucred
        };
        r = sendmsg_as(fd, &sa, data, Some(&u));
    }
    match r {
        Ok(()) | Err(Errno::ENOENT) => {}
        // The syslog daemon is too slow. Do not wait for it.
        Err(Errno::EAGAIN) => m.n_forward_syslog_missed += 1,
        Err(e) => {
            log_debug_errno!(e, "Failed to forward syslog message");
        }
    }
}

fn forward_syslog_raw(m: &mut Manager, priority: i32, buffer: &[u8], ucred: Option<&libc::ucred>) {
    if log_pri(priority) <= m.config.max_level_syslog {
        forward_syslog_iovec(m, buffer, ucred);
    }
}

/// `strftime("%h %e %T ")` in the C locale, which is the one of the journal daemon
fn header_time(tm: &libc::tm) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.get(tm.tm_mon as usize).copied().unwrap_or("?");
    format!(
        "{month} {:2} {:02}:{:02}:{:02} ",
        tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec
    )
}

pub fn manager_forward_syslog(
    m: &mut Manager,
    priority: i32,
    identifier: Option<&[u8]>,
    message: &[u8],
    ucred: Option<&libc::ucred>,
    tv: Option<Usec>,
) {
    if log_pri(priority) > m.config.max_level_syslog {
        return;
    }
    let t = tv.map_or_else(
        || now(libc::CLOCK_REALTIME),
        |t| t / USEC_PER_SEC * USEC_PER_SEC,
    );
    let Ok(tm) = localtime_or_gmtime_usec(t, false) else {
        return;
    };

    let mut data = format!("<{priority}>{}", header_time(&tm)).into_bytes();
    data.extend_from_slice(&header(identifier, ucred));
    data.extend_from_slice(cstring(message));
    forward_syslog_iovec(m, &data, ucred);
}

pub fn syslog_fixup_facility(priority: i32) -> i32 {
    if log_fac(priority) == 0 {
        log_pri(priority) | libc::LOG_USER
    } else {
        priority
    }
}

/// Takes `identifier[pid]:` from the front of a message. Returns how long that is with the whitespace around it,
/// the identifier, and the PID, which is 0 if there is none.
pub fn syslog_parse_identifier(buf: &[u8]) -> (usize, Option<Vec<u8>>, libc::pid_t) {
    let start = buf.iter().take_while(|c| WHITESPACE.contains(c)).count();
    let p = &buf[start..];
    let e = p.iter().take_while(|c| !WHITESPACE.contains(c)).count();
    let Some(mut identifier) = p[..e].strip_suffix(b":") else {
        return (0, None, 0);
    };

    let mut pid = 0;
    if let Some(i) = identifier.strip_suffix(b"]")
        && let Some(k) = i.iter().rposition(|c| *c == b'[')
    {
        pid = std::str::from_utf8(&i[k + 1..])
            .ok()
            .and_then(|p| parse_pid(p).ok())
            .unwrap_or(0);
        identifier = &i[..k];
    }

    // One that is longer than this is likely some data in a wrong format.
    let identifier = (identifier.len() <= NAME_MAX).then(|| identifier.to_vec());

    // A single space is the separator.
    let separator = usize::from(p.get(e).is_some_and(|c| WHITESPACE.contains(c)));
    (start + e + separator, identifier, pid)
}

/// The length of a time stamp like `Dec 26 19:35:03 `, 0 if there is none.
fn syslog_skip_timestamp(buf: &[u8]) -> usize {
    // L is a letter, N a digit, and S a digit or a space.
    const SEQUENCE: &[u8] = b"LLL SN SN:SN:SN ";
    let matches = |(s, c): (&u8, &u8)| match s {
        b'L' => c.is_ascii_alphabetic(),
        b'N' => c.is_ascii_digit(),
        b'S' => c.is_ascii_digit() || *c == b' ',
        s => s == c,
    };
    if buf.len() >= SEQUENCE.len() && SEQUENCE.iter().zip(buf).all(matches) {
        SEQUENCE.len()
    } else {
        0
    }
}

pub fn manager_process_syslog_message(
    m: &mut Manager,
    buf: &[u8],
    ucred: Option<&libc::ucred>,
    tv: Option<Usec>,
    label: Option<&str>,
) {
    let mut context = None;
    if let Some(u) = ucred.filter(|u| pid_is_valid(u.pid)) {
        match client_context_get(m, u.pid, ucred, label, None) {
            Ok(c) => context = Some(c),
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to retrieve credentials for PID {}, ignoring",
                    u.pid
                );
            }
        }
    }

    // The message without whitespace around it, up to the first NUL. NUL bytes at the end count as whitespace.
    let end = buf
        .iter()
        .rposition(|c| *c != 0 && !WHITESPACE.contains(c))
        .map_or(0, |i| i + 1);
    let leading_ws = buf[..end]
        .iter()
        .take_while(|c| WHITESPACE.contains(c))
        .count();
    let mut msg = cstring(&buf[leading_ws..end]);
    // Whether anything of it gets lost
    let mut store_raw = msg.len() != buf.len();

    let mut priority = libc::LOG_USER | LOG_INFO;
    if let Some((p, n)) = syslog_parse_priority(msg, priority, true) {
        priority = p;
        msg = &msg[n..];
    }

    let c = context.and_then(|c| m.client_contexts.get(c));
    if !client_context_test_priority(c, priority) {
        return;
    }

    let (syslog_ts, rest) = msg.split_at(syslog_skip_timestamp(msg));
    if syslog_ts.is_empty() {
        store_raw = true;
    }

    let (n, identifier, pid) = syslog_parse_identifier(rest);
    let msg = &rest[n..];
    let identifier = identifier.as_deref();

    if !client_context_check_keep_log(c, msg) {
        return;
    }

    if m.config.forward_to_syslog {
        forward_syslog_raw(m, priority, buf, ucred);
    }
    if m.config.forward_to_kmsg {
        manager_forward_kmsg(m, priority, identifier, msg, ucred);
    }
    if m.config.forward_to_console {
        manager_forward_console(m, priority, identifier, msg, ucred);
    }
    if m.config.forward_to_wall {
        manager_forward_wall(m, priority, identifier, msg, ucred);
    }

    let mut iovec = Fields::new();
    iovec.push(b"_TRANSPORT=syslog");
    iovec.push_fmt(format_args!("PRIORITY={}", log_pri(priority)));
    if log_fac(priority) != 0 {
        iovec.push_fmt(format_args!("SYSLOG_FACILITY={}", log_fac(priority)));
    }
    if let Some(i) = identifier {
        iovec.push_field("SYSLOG_IDENTIFIER", i);
    }
    if pid_is_valid(pid) {
        iovec.push_fmt(format_args!("SYSLOG_PID={pid}"));
    }
    if !syslog_ts.is_empty() {
        iovec.push_field("SYSLOG_TIMESTAMP", syslog_ts);
    }
    iovec.push_field("MESSAGE", msg);
    if store_raw {
        iovec.push_field("SYSLOG_RAW", buf);
    }

    manager_dispatch_message(m, &iovec.slices(), context, tv, priority, 0);
}

pub fn manager_open_syslog_socket(m: &mut Manager, syslog_socket: &str) -> Result {
    let fd = manager_open_socket(m.syslog_fd.take(), syslog_socket, libc::SOCK_DGRAM)?;

    set_passcred(fd.as_fd()).map_err(|e| log_error_errno!(e, "Failed to enable SO_PASSCRED"))?;
    refuse_fds(fd.as_fd());
    set_passsec(fd.as_fd(), "Failed to enable SO_PASSSEC, ignoring");
    set_timestamp(fd.as_fd()).map_err(|e| log_error_errno!(e, "Failed to enable SO_TIMESTAMP"))?;

    m.event.drop_source(&mut m.syslog_event_source);

    let handler = Rc::new(|m: &mut Manager, _: SourceId, fired: Fired| match fired {
        Fired::Io { revents, .. } => manager_process_datagram(m, Datagram::Syslog, revents),
        _ => Ok(()),
    });
    let source = m
        .event
        .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add syslog sevrer fd to event loop"))?;
    m.syslog_event_source = Some(source);
    m.syslog_fd = Some(fd);
    m.event
        .set_priority(source, PRIORITY_NORMAL + 5)
        .map_err(|e| log_error_errno!(e, "Failed to adjust syslog event source priority"))
}

pub fn manager_maybe_warn_forward_syslog_missed(m: &mut Manager) {
    if m.n_forward_syslog_missed == 0 {
        return;
    }
    let n = now(libc::CLOCK_MONOTONIC);
    if m.last_warn_forward_syslog_missed + WARN_FORWARD_SYSLOG_MISSED_USEC > n {
        return;
    }

    let message = format!(
        "Forwarding to syslog missed {} messages.",
        m.n_forward_syslog_missed
    );
    manager_driver_message(m, 0, Some(SD_MESSAGE_FORWARD_SYSLOG_MISSED), &message, &[]);

    m.n_forward_syslog_missed = 0;
    m.last_warn_forward_syslog_missed = n;
}

#[cfg(test)]
#[path = "tests/syslog.rs"]
mod tests;
