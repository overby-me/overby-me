//! `src/journal/journald-audit.c`

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::fd_nonblock;
use sd_basic::hexdecoct::unhexchar;
use sd_basic::log::{LOG_ERR, LOG_NOTICE};
use sd_basic::socket_util::socket;
use sd_basic::string_util::{enable_disable, enabled_disabled};
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno};
use sd_event::{Fired, SourceId};
use sd_journal::audit_type::audit_type_name;
use sd_journal::log_ratelimit_full;

use crate::config::AuditSetMode;
use crate::manager::*;

/// Maximum number of extra fields we'll import from audit messages
const N_IOVEC_AUDIT_FIELDS: usize = 64;

const NETLINK_AUDIT: i32 = 9;
const AUDIT_NLGRP_READLOG: u32 = 1;
const AUDIT_SET: u16 = 1001;
const AUDIT_USER: u16 = 1005;
const AUDIT_FIRST_USER_MSG: u16 = 1100;
const AUDIT_STATUS_ENABLED: u32 = 1;
/// Of `struct nlmsghdr`, which has no padding behind it
const NLMSG_HDRLEN: usize = 16;

const WHITESPACE: &[u8] = b" \t\n\r";

/// How values are written
#[derive(Clone, Copy, PartialEq, Eq)]
enum Map {
    Simple,
    /// In quotes, or in hexadecimal digits
    String,
    /// The same, with control characters replaced by spaces
    StringPrintable,
}

type MapField = (&'static str, &'static str, Map);

/// Fields in front of `msg='`. All of these are trusted, hence the underscore. Those that are not listed here are
/// called `_AUDIT_FIELD_XYZ=`.
const MAP_FIELDS_KERNEL: &[MapField] = &[
    ("pid=", "_PID=", Map::Simple),
    ("ppid=", "_PPID=", Map::Simple),
    ("uid=", "_UID=", Map::Simple),
    ("euid=", "_EUID=", Map::Simple),
    ("fsuid=", "_FSUID=", Map::Simple),
    ("gid=", "_GID=", Map::Simple),
    ("egid=", "_EGID=", Map::Simple),
    ("fsgid=", "_FSGID=", Map::Simple),
    ("tty=", "_TTY=", Map::Simple),
    ("ses=", "_AUDIT_SESSION=", Map::Simple),
    ("auid=", "_AUDIT_LOGINUID=", Map::Simple),
    ("subj=", "_SELINUX_CONTEXT=", Map::Simple),
    ("comm=", "_COMM=", Map::String),
    ("exe=", "_EXE=", Map::String),
    ("proctitle=", "_CMDLINE=", Map::StringPrintable),
    // No names of our own for these, but they are known to be strings.
    ("path=", "_AUDIT_FIELD_PATH=", Map::String),
    ("dev=", "_AUDIT_FIELD_DEV=", Map::String),
    ("name=", "_AUDIT_FIELD_NAME=", Map::String),
];

/// Fields within `msg='`, which are not trusted. The others are called `AUDIT_FIELD_XYZ=`.
const MAP_FIELDS_USERSPACE: &[MapField] = &[
    ("cwd=", "AUDIT_FIELD_CWD=", Map::String),
    ("cmd=", "AUDIT_FIELD_CMD=", Map::String),
    ("acct=", "AUDIT_FIELD_ACCT=", Map::String),
    ("exe=", "AUDIT_FIELD_EXE=", Map::String),
    ("comm=", "AUDIT_FIELD_COMM=", Map::String),
];

/// The value up to the next space, and how long it is.
fn map_simple_field(p: &[u8]) -> (Vec<u8>, usize) {
    let n = p.iter().position(|c| *c == b' ').unwrap_or(p.len());
    (p[..n].to_vec(), n)
}

/// `None` if the value is in neither of the two formats of the kernel.
fn map_string_field(p: &[u8], filter_printable: bool) -> Option<(Vec<u8>, usize)> {
    if let Some(s) = p.strip_prefix(b"\"") {
        let e = s.iter().position(|c| *c == b'"')?;
        return Some((s[..e].to_vec(), e + 2));
    }
    unhexchar(*p.first()?)?;
    let (digits, n) = map_simple_field(p);
    let mut value = Vec::with_capacity(n / 2);
    for d in digits.chunks(2) {
        let x = unhexchar(d[0])? << 4 | unhexchar(*d.get(1)?)?;
        value.push(if filter_printable { x.max(b' ') } else { x });
    }
    Some((value, n))
}

/// Any `name=value`, with the name made of capitals and underscores
fn map_generic_field(prefix: &str, p: &[u8]) -> Option<(String, Vec<u8>, usize)> {
    let e = p
        .iter()
        .take(16)
        .position(|c| *c == b'=')
        .filter(|e| *e > 0)?;
    if !p[..e]
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return None;
    }
    let name: String = p[..e]
        .iter()
        .map(|c| {
            if *c == b'-' {
                '_'
            } else {
                char::from(c.to_ascii_uppercase())
            }
        })
        .collect();
    let (value, n) = map_simple_field(&p[e + 1..]);
    Some((format!("{prefix}{name}="), value, e + 1 + n))
}

fn map_all_fields(
    mut p: &[u8],
    map_fields: &[MapField],
    prefix: &str,
    handle_msg: bool,
    iovec: &mut Vec<Vec<u8>>,
) {
    let space = |p: &[u8]| p.iter().take_while(|c| WHITESPACE.contains(c)).count();
    loop {
        if iovec.len() >= N_IOVEC_AUDIT_FIELDS {
            log_debug!(
                "More fields in audit message than audit field limit ({N_IOVEC_AUDIT_FIELDS}), skipping remaining fields"
            );
            return;
        }

        p = &p[space(p)..];
        if p.is_empty() {
            return;
        }

        if handle_msg && let Some(v) = p.strip_prefix(b"msg='") {
            // What user space sent: always the last field, and not escaped.
            if let Some(c) = v.strip_suffix(b"'") {
                map_all_fields(c, MAP_FIELDS_USERSPACE, "AUDIT_FIELD_", false, iovec);
            }
            return;
        }

        let known = map_fields.iter().find_map(|(audit, journal, map)| {
            let v = p.strip_prefix(audit.as_bytes())?;
            let (value, n) = match map {
                Map::Simple => map_simple_field(v),
                _ => map_string_field(v, *map == Map::StringPrintable)?,
            };
            Some(((*journal).to_owned(), value, audit.len() + n))
        });
        match known.or_else(|| map_generic_field(prefix, p)) {
            Some((name, value, n)) => {
                iovec.push([name.as_bytes(), &value].concat());
                p = &p[n..];
            }
            None => {
                let n = p
                    .iter()
                    .position(|c| WHITESPACE.contains(c))
                    .unwrap_or(p.len());
                p = &p[n..];
            }
        }
    }
}

/// `audit(SECONDS.MILLISECONDS:ID):`, and what follows
fn parse_header(data: &[u8]) -> Option<(u64, u64, u64, &[u8])> {
    // Like sscanf(), with leading whitespace and a sign
    let number = |p: &mut &[u8], end: u8| -> Option<u64> {
        let e = p.iter().position(|c| *c == end)?;
        let n = std::str::from_utf8(&p[..e])
            .ok()?
            .trim_start()
            .parse()
            .ok()?;
        *p = &p[e + 1..];
        Some(n)
    };
    let mut p = data.strip_prefix(b"audit(")?;
    let seconds = number(&mut p, b'.')?;
    let msec = number(&mut p, b':')?;
    let id = number(&mut p, b')')?;
    let p = p.strip_prefix(b":")?;
    let n = p.iter().take_while(|c| WHITESPACE.contains(c)).count();
    Some((seconds, msec, id, &p[n..]))
}

pub fn process_audit_string(m: &mut Manager, audit_type: u16, data: &[u8]) {
    if data.contains(&0) {
        return;
    }
    let Some((seconds, msec, id, p)) = parse_header(data).filter(|h| !h.3.is_empty()) else {
        return;
    };

    let type_name = audit_type_name(i32::from(audit_type));
    let mut iovec = Fields::new();
    iovec.push(b"_TRANSPORT=audit");
    iovec.push_fmt(format_args!("_AUDIT_TYPE={audit_type}"));
    iovec.push_fmt(format_args!("_AUDIT_ID={id}"));
    iovec.push(b"SYSLOG_FACILITY=4");
    iovec.push(b"SYSLOG_IDENTIFIER=audit");
    iovec.push_fmt(format_args!("_AUDIT_TYPE_NAME={type_name}"));
    iovec.push_field("MESSAGE", &[type_name.as_bytes(), b" ", p].concat());

    let mut fields = Vec::new();
    map_all_fields(p, MAP_FIELDS_KERNEL, "_AUDIT_FIELD_", true, &mut fields);
    fields.iter().for_each(|f| iovec.push(f));

    let usec = seconds
        .wrapping_mul(USEC_PER_SEC)
        .wrapping_add(msec.wrapping_mul(USEC_PER_MSEC));
    manager_dispatch_message(m, &iovec.slices(), None, Some(usec), LOG_NOTICE, 0);
}

/// `sender` is the port of the netlink socket the message comes from.
pub fn manager_process_audit_message(
    m: &mut Manager,
    buffer: &[u8],
    ucred: Option<&libc::ucred>,
    sender: Option<u32>,
) {
    if buffer.len() < NLMSG_HDRLEN {
        return;
    }
    if sender != Some(0) {
        log_debug!("Audit netlink message from invalid sender.");
        return;
    }
    if ucred.is_none_or(|u| u.pid != 0) {
        log_debug!("Audit netlink message with invalid credentials.");
        return;
    }

    let nlmsg_len = u32::from_ne_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    let nlmsg_type = u16::from_ne_bytes([buffer[4], buffer[5]]);
    let Some(data) = buffer.get(NLMSG_HDRLEN..nlmsg_len) else {
        log_ratelimit_full!(LOG_ERR, "Audit netlink message truncated.");
        return;
    };

    // What is below the first of user space are control messages of netlink and audit, except for one.
    if nlmsg_type < AUDIT_FIRST_USER_MSG && nlmsg_type != AUDIT_USER {
        return;
    }
    process_audit_string(m, nlmsg_type, data);
}

fn manager_set_kernel_audit(m: &Manager) -> Result {
    #[repr(C)]
    struct Request {
        header: libc::nlmsghdr,
        // struct audit_status: mask, enabled, and what is not set
        body: [u32; 11],
    }

    let Some(fd) = &m.audit_fd else { return Ok(()) };
    let enable = match m.config.set_audit {
        AuditSetMode::Keep => return Ok(()),
        mode => mode == AuditSetMode::Yes,
    };

    let mut request = Request {
        header: libc::nlmsghdr {
            nlmsg_len: size_of::<Request>() as u32,
            nlmsg_type: AUDIT_SET,
            nlmsg_flags: libc::NLM_F_REQUEST as u16,
            nlmsg_seq: 1,
            nlmsg_pid: 0,
        },
        body: [0; 11],
    };
    request.body[0] = AUDIT_STATUS_ENABLED;
    request.body[1] = u32::from(enable);

    // SAFETY: a plain structure, for which all zeroes means an unnamed address.
    let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    sa.nl_family = libc::AF_NETLINK as u16;
    // SAFETY: both structures outlive the call, and go with their sizes.
    let r = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            (&raw const request).cast(),
            size_of_val(&request),
            libc::MSG_NOSIGNAL,
            (&raw const sa).cast(),
            size_of_val(&sa) as u32,
        )
    };
    let r = Errno::result(r);
    match r {
        Ok(n) if n as usize == size_of_val(&request) => {}
        // This includes errors: upstream takes -1 for a wrong size.
        _ => {
            return Err(log_warning_errno!(
                Errno::EIO,
                "Failed to {} kernel auditing",
                enable_disable(enable)
            ));
        }
    }

    // The reply does not matter, there is nothing to do about it.
    log_debug!("Auditing in kernel is {}.", enabled_disabled(enable));
    Ok(())
}

/// `None` if there is no such thing.
fn open_audit_socket() -> Option<OwnedFd> {
    let fd = match socket(
        libc::AF_NETLINK,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        NETLINK_AUDIT,
    ) {
        Ok(fd) => fd,
        Err(e) if errno_is_not_supported(e) => {
            log_debug!("Audit not supported in the kernel.");
            return None;
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to create audit socket, ignoring");
            return None;
        }
    };

    // SAFETY: a plain structure, for which all zeroes means an unnamed address.
    let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    sa.nl_family = libc::AF_NETLINK as u16;
    sa.nl_groups = AUDIT_NLGRP_READLOG;
    // SAFETY: the address outlives the call, and goes with its size.
    let r = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const sa).cast(),
            size_of_val(&sa) as u32,
        )
    };
    let r = Errno::result(r);
    if let Err(e) = r {
        log_warning_errno!(
            e,
            "Failed to join audit multicast group. \
             The kernel is probably too old or multicast reading is not supported. Ignoring"
        );
        return None;
    }
    Some(fd)
}

pub fn manager_open_audit(m: &mut Manager) -> Result {
    let fd = match m.audit_fd.take() {
        Some(fd) => {
            let _ = fd_nonblock(fd.as_fd(), true);
            fd
        }
        None => match open_audit_socket() {
            Some(fd) => fd,
            None => return Ok(()),
        },
    };

    set_passcred(fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to set SO_PASSCRED on audit socket"))?;

    let handler = Rc::new(|m: &mut Manager, _: SourceId, fired: Fired| match fired {
        Fired::Io { revents, .. } => manager_process_datagram(m, Datagram::Audit, revents),
        _ => Ok(()),
    });
    let source = m
        .event
        .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add audit fd to event loop"))?;
    m.audit_event_source = Some(source);
    m.audit_fd = Some(fd);

    let _ = manager_set_kernel_audit(m);
    Ok(())
}

pub fn manager_reset_kernel_audit(m: &Manager, old_set_audit: AuditSetMode) {
    if m.config.set_audit != old_set_audit {
        let _ = manager_set_kernel_audit(m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(p: &str) -> Vec<String> {
        let mut v = Vec::new();
        map_all_fields(
            p.as_bytes(),
            MAP_FIELDS_KERNEL,
            "_AUDIT_FIELD_",
            true,
            &mut v,
        );
        v.into_iter()
            .map(|f| String::from_utf8(f).unwrap())
            .collect()
    }

    #[test]
    fn known_and_other_fields() {
        assert_eq!(
            fields("pid=1 uid=0 comm=\"systemd\" exe=2F62696E arch=c000003e foo-bar=x"),
            [
                "_PID=1",
                "_UID=0",
                "_COMM=systemd",
                "_EXE=/bin",
                "_AUDIT_FIELD_ARCH=c000003e",
                "_AUDIT_FIELD_FOO_BAR=x"
            ]
        );
        assert_eq!(fields("proctitle=610062"), ["_CMDLINE=a b"]);
        // Neither quoted nor hexadecimal
        assert_eq!(fields("comm=xyz"), ["_AUDIT_FIELD_COMM=xyz"]);
        assert_eq!(fields("comm=abc"), ["_AUDIT_FIELD_COMM=abc"]);
        assert_eq!(fields("nothing averyveryverylongname=1 =x"), [""; 0]);
    }

    #[test]
    fn messages_of_user_space_are_not_trusted() {
        assert_eq!(
            fields("pid=1 msg='unit=foo comm=\"systemd\" res=success'"),
            [
                "_PID=1",
                "AUDIT_FIELD_UNIT=foo",
                "AUDIT_FIELD_COMM=systemd",
                "AUDIT_FIELD_RES=success"
            ]
        );
        assert_eq!(fields("pid=1 msg='unit=foo"), ["_PID=1"]);
    }

    #[test]
    fn header() {
        assert_eq!(
            parse_header(b"audit(1234.567:89): a=1"),
            Some((1234, 567, 89, &b"a=1"[..]))
        );
        assert_eq!(parse_header(b"audit(1234.567): a=1"), None);
        assert_eq!(parse_header(b"foo"), None);
    }
}
