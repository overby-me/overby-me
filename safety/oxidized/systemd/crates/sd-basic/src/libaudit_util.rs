//! The messages of libaudit that we send, straight to the kernel.

use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::fileio::read_one_line_file;
use crate::fs_util::readlink_malloc;
use crate::io_util::fd_wait_for_event;
use crate::log::{LOG_DEBUG, LOG_WARNING};
use crate::socket_util::socket;
use crate::time::{USEC_PER_MSEC, Usec};
use crate::{Errno, Result};
use nix::sys::socket::{MsgFlags, NetlinkAddr, sendto};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const AUDIT_GET: u16 = 1000;
const AUDIT_GET_FEATURE: u16 = 1019;
const AUDIT_USER: u16 = 1005;
pub const AUDIT_ADD_USER: i32 = 1114;
pub const AUDIT_ADD_GROUP: i32 = 1116;
pub const AUDIT_SERVICE_START: i32 = 1130;
pub const AUDIT_SERVICE_STOP: i32 = 1131;

const HEADER: usize = size_of::<libc::nlmsghdr>();
/// How often to wait for the acknowledgement of the kernel, and how long.
const ACK_RETRIES: u32 = 10;
const ACK_TIMEOUT: Usec = 100 * USEC_PER_MSEC;

fn send_request(fd: BorrowedFd<'_>, kind: u16, payload: &[u8]) -> Result<u32> {
    static SEQUENCE: AtomicU32 = AtomicU32::new(1);
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);

    let len = HEADER + payload.len();
    let mut message = Vec::with_capacity(len.next_multiple_of(4));
    message.extend_from_slice(&(len as u32).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16).to_ne_bytes());
    message.extend_from_slice(&seq.to_ne_bytes());
    message.extend_from_slice(&0u32.to_ne_bytes());
    message.extend_from_slice(payload);
    message.resize(len.next_multiple_of(4), 0);

    let kernel = NetlinkAddr::new(0, 0);
    sendto(fd.as_raw_fd(), &message, &kernel, MsgFlags::MSG_NOSIGNAL)?;
    Ok(seq)
}

/// The type, sequence number and error of a reply, the last one if it is an acknowledgement.
fn parse_reply(b: &[u8]) -> Option<(u16, u32, Option<i32>)> {
    let u32_at = |at: usize| Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let kind = u16::from_ne_bytes(b.get(4..6)?.try_into().ok()?);
    let error = if i32::from(kind) == libc::NLMSG_ERROR {
        u32_at(HEADER).map(|e| e as i32)
    } else {
        None
    };
    Some((kind, u32_at(8)?, error))
}

fn wait_for_ack(fd: BorrowedFd<'_>, seq: u32) -> Result {
    let mut buffer = [0u8; 9000];
    for _ in 0..ACK_RETRIES {
        // SAFETY: the buffer is as large as said.
        let r = Errno::result(unsafe {
            libc::recv(
                fd.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::MSG_DONTWAIT,
            )
        });
        match r {
            Err(Errno::EINTR) => {}
            Err(Errno::EAGAIN) => drop(fd_wait_for_event(fd, libc::POLLIN, ACK_TIMEOUT)?),
            Err(e) => return Err(e),
            Ok(n) => match parse_reply(&buffer[..n as usize]) {
                Some((_, s, Some(0))) if s == seq => return Ok(()),
                Some((_, s, Some(e))) if s == seq => return Err(Errno::from_raw(-e)),
                // About something else, or late.
                _ => {}
            },
        }
    }
    // Like libaudit, assume that the message made it.
    Ok(())
}

fn request(fd: BorrowedFd<'_>, kind: u16, payload: &[u8]) -> Result {
    let seq = send_request(fd, kind, payload)?;
    wait_for_ack(fd, seq)
}

pub fn audit_open() -> Result<OwnedFd> {
    socket(
        libc::AF_NETLINK,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC,
        libc::NETLINK_AUDIT,
    )
}

/// A kernel without support for audit is nothing to warn about.
pub fn open_audit_fd_or_warn() -> Result<OwnedFd> {
    audit_open().map_err(|e| {
        let level = if errno_is_not_supported(e) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to connect to audit log, ignoring")
    })
}

/// Whether auditd has told the kernel that it takes the messages.
pub fn audit_daemon_is_running() -> Result<bool> {
    // struct audit_status: mask, enabled, failure, pid ...
    const PID: usize = HEADER + 3 * size_of::<u32>();
    let fd = audit_open()?;
    let seq = send_request(fd.as_fd(), AUDIT_GET, &[])?;
    let mut buffer = [0u8; 9000];
    for _ in 0..ACK_RETRIES {
        let r = nix::sys::socket::recv(fd.as_raw_fd(), &mut buffer, MsgFlags::MSG_DONTWAIT);
        let n = match r {
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => {
                fd_wait_for_event(fd.as_fd(), libc::POLLIN, ACK_TIMEOUT)?;
                continue;
            }
            r => r?,
        };
        let message = &buffer[..n];
        match parse_reply(message) {
            Some((AUDIT_GET, s, _)) if s == seq => {
                let pid = message.get(PID..PID + 4).ok_or(Errno::EBADMSG)?;
                return Ok(pid != [0; 4]);
            }
            Some((_, s, Some(e))) if s == seq && e != 0 => return Err(Errno::from_raw(-e)),
            // The acknowledgement, which can come first, or something else.
            _ => {}
        }
    }
    Err(Errno::ETIMEDOUT)
}

/// Whether there is any point in talking to audit.
pub fn use_audit() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let fd = match audit_open() {
            Ok(fd) => fd,
            Err(e) if errno_is_privilege(e) || errno_is_not_supported(e) => {
                log_debug_errno!(
                    e,
                    "Won't talk to audit, because feature or privilege absent"
                );
                return false;
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Unexpected error while creating audit socket, proceeding with its use"
                );
                return true;
            }
        };
        match request(fd.as_fd(), AUDIT_GET_FEATURE, &[]) {
            Ok(()) => true,
            // That is what the kernel says outside of the initial user namespace.
            Err(e @ Errno::ECONNREFUSED) => {
                log_debug_errno!(e, "Won't talk to audit");
                false
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to make request on audit fd, ignoring");
                true
            }
        }
    })
}

/// In quotes, or in hexadecimal digits if it contains something special.
fn encode_value(value: &str) -> String {
    if value.bytes().any(|c| c == b'"' || c <= b' ' || c >= 0x7f) {
        value.bytes().map(|c| format!("{c:02X}")).collect()
    } else {
        format!("\"{value}\"")
    }
}

fn terminal_name() -> Option<String> {
    let name = nix::unistd::ttyname(std::io::stdin()).ok()?;
    let name = name.to_str()?;
    Some(name.strip_prefix("/dev/").unwrap_or(name).to_owned())
}

/// `audit_log_user_comm_message()`: a message about the program itself, or `comm`.
pub fn audit_log_user_comm_message(
    fd: BorrowedFd<'_>,
    kind: i32,
    message: &str,
    comm: &str,
    success: bool,
) -> Result {
    let comm = if comm.is_empty() {
        read_one_line_file("/proc/self/comm").ok()
    } else {
        Some(comm.to_owned())
    };
    let exe = readlink_malloc("/proc/self/exe").ok();
    let encoded = |v: Option<String>| v.map_or_else(|| "?".to_owned(), |v| encode_value(&v));
    let text = format!(
        "{message} comm={} exe={} hostname=? addr=? terminal={} res={}",
        encoded(comm),
        encoded(exe),
        terminal_name().as_deref().unwrap_or("?"),
        if success { "success" } else { "failed" }
    );
    let mut payload = text.into_bytes();
    payload.push(0);

    match request(
        fd,
        u16::try_from(kind).map_err(|_e| Errno::EINVAL)?,
        &payload,
    ) {
        // Nobody listens, since audit is turned off.
        Err(Errno::ECONNREFUSED) => Ok(()),
        // An unprivileged process is as good as one on a system without audit.
        Err(Errno::EPERM) if !nix::unistd::getuid().is_root() => Ok(()),
        // An old kernel does not know this type.
        Err(Errno::EINVAL) => request(fd, AUDIT_USER, &payload),
        r => r,
    }
}

/// `audit_log_user_avc_message()`: about a decision that SELinux has made for this program.
pub fn audit_log_user_avc_message(
    fd: BorrowedFd<'_>,
    kind: i32,
    message: &str,
    uid: libc::uid_t,
) -> Result {
    let exe = readlink_malloc("/proc/self/exe").ok();
    let text = format!(
        "{message} exe={} sauid={uid} hostname=? addr=? terminal={}",
        exe.map_or_else(|| "?".to_owned(), |v| encode_value(&v)),
        terminal_name().as_deref().unwrap_or("?")
    );
    let mut payload = text.into_bytes();
    payload.push(0);
    request(
        fd,
        u16::try_from(kind).map_err(|_e| Errno::EINVAL)?,
        &payload,
    )
}

/// About the account called `name`, by the program `pgname`.
pub fn audit_log_acct_message(
    fd: BorrowedFd<'_>,
    kind: i32,
    pgname: &str,
    op: &str,
    name: &str,
    success: bool,
) -> Result {
    let text = format!(
        "op={op} acct={} exe=\"{pgname}\" hostname=? addr=? terminal={} res={}",
        encode_value(name),
        terminal_name().as_deref().unwrap_or("?"),
        if success { "success" } else { "failed" }
    );
    let mut payload = text.into_bytes();
    payload.push(0);
    match request(
        fd,
        u16::try_from(kind).map_err(|_e| Errno::EINVAL)?,
        &payload,
    ) {
        Err(Errno::ECONNREFUSED) => Ok(()),
        Err(Errno::EPERM) if !nix::unistd::getuid().is_root() => Ok(()),
        r => r,
    }
}

/// What `audit_log_acct_message()` takes, for whoever knows more than [`audit_log_acct_message`] here.
pub struct AccountMessage<'a> {
    pub operation: &'a str,
    pub name: &'a str,
    /// The other machine.
    pub host: Option<String>,
    /// Else the first of standard input, output and error that is a terminal.
    pub tty: Option<String>,
    pub success: bool,
}

/// `_get_tty()`
fn standard_terminal() -> Option<String> {
    let name = [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO]
        .into_iter()
        .find_map(|fd| {
            // SAFETY: only for this call. A closed one is an error.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            nix::unistd::ttyname(fd).ok()
        })?;
    let s = std::fs::symlink_metadata(&name).ok()?;
    let name = name.to_str()?;
    let device = name.strip_prefix("/dev/");
    let is_tty = std::os::unix::fs::FileTypeExt::is_char_device(&s.file_type())
        && (std::os::unix::fs::MetadataExt::nlink(&s) == 1 || device.is_some());
    is_tty.then(|| device.unwrap_or(name).to_owned())
}

/// `_resolve_addr()`
fn numeric_address(host: &str) -> Option<String> {
    let mut addresses = std::net::ToSocketAddrs::to_socket_addrs(&(host, 0)).ok()?;
    Some(addresses.next()?.ip().to_string())
}

/// `audit_log_acct_message()` of libaudit 4.2, for programs that have no name for themselves and know the name of the account.
pub fn audit_log_account(fd: BorrowedFd<'_>, kind: i32, m: &AccountMessage<'_>) -> Result {
    // UT_NAMESIZE
    let name = m.name.get(..32).unwrap_or(m.name);
    let exe = readlink_malloc("/proc/self/exe").ok();
    let tty = match m.tty.as_deref() {
        Some(tty) => Some(tty.to_owned()).filter(|t| !t.is_empty()),
        None => standard_terminal(),
    };
    let remote = m.host.as_deref().filter(|h| !h.is_empty());
    let local = tty.as_deref().is_some_and(|t| {
        ["pts", "tty", "/dev/tty", "/dev/pts"]
            .iter()
            .any(|p| t.starts_with(p))
    });
    let host = match remote {
        Some(host) => host.to_owned(),
        None if local => nix::unistd::gethostname()?.to_string_lossy().into_owned(),
        None => "?".to_owned(),
    };
    let text = format!(
        "op={} acct={} exe={} hostname={host} addr={} terminal={} res={}",
        m.operation,
        encode_value(name),
        encode_value(exe.as_deref().unwrap_or("?")),
        remote.and_then(numeric_address).as_deref().unwrap_or("?"),
        tty.as_deref().unwrap_or("?"),
        if m.success { "success" } else { "failed" }
    );
    let mut payload = text.into_bytes();
    payload.push(0);
    let kind = u16::try_from(kind).map_err(|_e| Errno::EINVAL)?;
    match request(fd, kind, &payload) {
        Err(Errno::ECONNREFUSED) => Ok(()),
        Err(Errno::EINVAL) if (1100..1200).contains(&kind) => request(fd, AUDIT_USER, &payload),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_characters_are_encoded() {
        assert_eq!(encode_value("systemd"), "\"systemd\"");
        assert_eq!(encode_value("a b"), "612062");
        assert_eq!(encode_value("a\"b"), "612262");
    }

    #[test]
    fn acknowledgements_are_parsed() {
        let mut b = Vec::new();
        b.extend_from_slice(&36u32.to_ne_bytes());
        b.extend_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        b.extend_from_slice(&[0; 2]);
        b.extend_from_slice(&7u32.to_ne_bytes());
        b.extend_from_slice(&[0; 4]);
        assert_eq!(parse_reply(&b), Some((libc::NLMSG_ERROR as u16, 7, None)));
        b.extend_from_slice(&(-libc::EPERM).to_ne_bytes());
        assert_eq!(
            parse_reply(&b),
            Some((libc::NLMSG_ERROR as u16, 7, Some(-libc::EPERM)))
        );
        assert_eq!(parse_reply(&b[..10]), None);
    }
}
