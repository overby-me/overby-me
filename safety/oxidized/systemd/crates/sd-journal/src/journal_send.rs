//! Sending messages to journald, with its native protocol or as a stream.

use std::fmt;
use std::io::IoSlice;
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockType, UnixAddr, sendmsg, socket};
use sd_basic::argv_util::get_program_name_bytes;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::{errno_of, strerror};
use sd_basic::fd_util::{AT_FDCWD, fd_nonblock};
use sd_basic::fileio::LONG_LINE_MAX;
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_EMERG, LOG_ERR};
use sd_basic::memfd_util::{MFD_ALLOW_SEALING, memfd_new_full, memfd_set_sealed};
use sd_basic::socket_util::{connect_unix_path, fd_inc_sndbuf};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::syslog_util::log_namespace_name_valid;
use sd_basic::{Errno, Result};

const SNDBUF_SIZE: usize = 8 * 1024 * 1024;

const JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";

/// Where in the source a message comes from, see [`code_location`](crate::code_location).
#[derive(Clone, Copy, Debug)]
pub struct CodeLocation<'a> {
    pub file: &'a str,
    pub line: u32,
    pub func: &'a str,
}

impl CodeLocation<'_> {
    fn fields(&self) -> [String; 3] {
        [
            format!("CODE_FILE={}", self.file),
            format!("CODE_LINE={}", self.line),
            format!("CODE_FUNC={}", self.func),
        ]
    }
}

/// The location of the invocation. There is no macro for the name of a function, hence it is that of the module.
#[macro_export]
macro_rules! code_location {
    () => {
        $crate::journal_send::CodeLocation {
            file: file!(),
            line: line!(),
            func: module_path!(),
        }
    };
}

/// One descriptor for the whole process, with all its threads and children, hence nothing may assume to be its
/// only user. It is never closed.
fn journal_fd() -> Result<BorrowedFd<'static>> {
    static FD: AtomicI32 = AtomicI32::new(-1);

    let mut raw: RawFd = FD.load(SeqCst);
    if raw < 0 {
        let fd = socket(
            AddressFamily::Unix,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            None,
        )?;
        let _ = fd_inc_sndbuf(fd.as_fd(), SNDBUF_SIZE);
        raw = match FD.compare_exchange(-1, fd.as_raw_fd(), SeqCst, SeqCst) {
            Ok(_) => fd.into_raw_fd(),
            Err(other) => other,
        };
    }
    // SAFETY: whoever set it gave up the ownership.
    Ok(unsafe { BorrowedFd::borrow_raw(raw) })
}

/// Whether sending should fail with `EAGAIN` (and then go through a file) if journald does not keep up. Returns
/// whether that changed.
pub fn journal_fd_nonblock(nonblock: bool) -> Result<bool> {
    fd_nonblock(journal_fd()?, nonblock)
}

/// `None` if there is nothing to log.
fn format_message(priority: i32, message: fmt::Arguments<'_>) -> Result<Option<[String; 2]>> {
    if !(LOG_EMERG..=LOG_DEBUG).contains(&priority) {
        return Err(Errno::EINVAL);
    }

    let message = message.to_string();
    if message.len() >= LONG_LINE_MAX - 8 {
        return Err(Errno::ENOBUFS);
    }

    // The whitespace in front is kept.
    let message = trim_end(message.as_bytes());
    if message.is_empty() {
        return Ok(None);
    }
    Ok(Some([
        format!("MESSAGE={}", String::from_utf8_lossy(message)),
        format!("PRIORITY={priority}"),
    ]))
}

fn trim_end(s: &[u8]) -> &[u8] {
    let end = s
        .iter()
        .rposition(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
        .map_or(0, |i| i + 1);
    &s[..end]
}

fn send_strings(fields: &[&[String]]) -> Result {
    let iov: Vec<_> = fields
        .iter()
        .flat_map(|f| f.iter())
        .map(|f| f.as_bytes())
        .collect();
    sd_journal_sendv(&iov)
}

/// `sd_journal_print(LOG_INFO, format_args!("Hello {name}"))`
pub fn sd_journal_print(priority: i32, message: fmt::Arguments<'_>) -> Result {
    match format_message(priority, message)? {
        Some(m) => send_strings(&[&m]),
        None => Ok(()),
    }
}

pub fn sd_journal_print_with_location(
    priority: i32,
    location: &CodeLocation<'_>,
    message: fmt::Arguments<'_>,
) -> Result {
    match format_message(priority, message)? {
        Some(m) => send_strings(&[&m, &location.fields()]),
        None => Ok(()),
    }
}

/// Sends a message of `FIELD=value` strings, whose trailing whitespace is stripped.
pub fn sd_journal_send(fields: &[impl AsRef<str>]) -> Result {
    let iov: Vec<_> = fields
        .iter()
        .map(|f| trim_end(f.as_ref().as_bytes()))
        .collect();
    sd_journal_sendv(&iov)
}

pub fn sd_journal_send_with_location(
    location: &CodeLocation<'_>,
    fields: &[impl AsRef<str>],
) -> Result {
    let location = location.fields();
    let iov: Vec<_> = location
        .iter()
        .map(|f| f.as_bytes())
        .chain(fields.iter().map(|f| trim_end(f.as_ref().as_bytes())))
        .collect();
    sd_journal_sendv(&iov)
}

/// Sends a message of `FIELD=value` items, with values of any kind. If there is no journald this is no error.
pub fn sd_journal_sendv(iov: &[&[u8]]) -> Result {
    if iov.is_empty() {
        return Err(Errno::EINVAL);
    }

    let mut lengths = Vec::with_capacity(iov.len());
    let mut fields = Vec::with_capacity(iov.len());
    let mut have_syslog_identifier = false;
    for i in iov {
        if i.len() <= 1 {
            return Err(Errno::EINVAL);
        }
        let c = i
            .iter()
            .position(|b| *b == b'=')
            .filter(|c| *c > 0)
            .ok_or(Errno::EINVAL)?;
        let (name, value) = (&i[..c], &i[c + 1..]);
        if name.contains(&b'\n') {
            return Err(Errno::EINVAL);
        }
        have_syslog_identifier |= name == b"SYSLOG_IDENTIFIER";
        lengths.push((value.len() as u64).to_le_bytes());
        fields.push((name, value));
    }

    let mut w = Vec::with_capacity(iov.len() * 5 + 3);
    for ((i, length), (name, value)) in iov.iter().zip(&lengths).zip(&fields) {
        if value.contains(&b'\n') {
            // The name of the variable, a newline, the size, the data, and a final newline
            w.extend([
                IoSlice::new(name),
                IoSlice::new(b"\n"),
                IoSlice::new(length),
                IoSlice::new(value),
            ]);
        } else {
            w.push(IoSlice::new(i));
        }
        w.push(IoSlice::new(b"\n"));
    }

    // Everything else that could be added here is much nicer to retrieve from the outside.
    let program = get_program_name_bytes().and_then(|name| String::from_utf8(name).ok());
    if let Some(program) = &program
        && !have_syslog_identifier
        && string_is_safe(program, StringSafeFlags::empty())
    {
        w.extend([
            IoSlice::new(b"SYSLOG_IDENTIFIER="),
            IoSlice::new(program.as_bytes()),
            IoSlice::new(b"\n"),
        ]);
    }

    let fd = journal_fd()?;
    let sa = UnixAddr::new(JOURNAL_SOCKET)?;
    match sendmsg(fd.as_raw_fd(), &w, &[], MsgFlags::MSG_NOSIGNAL, Some(&sa)) {
        Ok(_) | Err(Errno::ENOENT) => return Ok(()),
        Err(Errno::EMSGSIZE | Errno::ENOBUFS | Errno::EAGAIN) => {}
        Err(e) => return Err(e),
    }

    // The message does not fit, so pass a descriptor of a file with it to the other side.
    let buffer_fd = memfd_new_full(Some("journal-data"), MFD_ALLOW_SEALING)?;
    nix::sys::uio::writev(&buffer_fd, &w)?;
    memfd_set_sealed(buffer_fd.as_fd())?;

    let fds = [buffer_fd.as_raw_fd()];
    let control = [nix::sys::socket::ControlMessage::ScmRights(&fds)];
    match sendmsg(
        fd.as_raw_fd(),
        &[],
        &control,
        MsgFlags::MSG_NOSIGNAL,
        Some(&sa),
    ) {
        Ok(_) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn sd_journal_sendv_with_location(location: &CodeLocation<'_>, iov: &[&[u8]]) -> Result {
    if iov.is_empty() {
        return Err(Errno::EINVAL);
    }
    let location = location.fields();
    let iov: Vec<_> = iov
        .iter()
        .copied()
        .chain(location.iter().map(|f| f.as_bytes()))
        .collect();
    sd_journal_sendv(&iov)
}

fn format_perror(message: &str, error: Errno) -> [String; 3] {
    let separator = if message.is_empty() { "" } else { ": " };
    [
        format!("PRIORITY={LOG_ERR}"),
        format!("MESSAGE={message}{separator}{}", strerror(error)),
        format!("ERRNO={}", error as i32),
    ]
}

/// Logs what `perror()` prints, for an error given explicitly.
pub fn sd_journal_perror(message: &str, error: Errno) -> Result {
    send_strings(&[&format_perror(message, error)])
}

pub fn sd_journal_perror_with_location(
    location: &CodeLocation<'_>,
    message: &str,
    error: Errno,
) -> Result {
    send_strings(&[&location.fields(), &format_perror(message, error)])
}

/// The socket for streams, `None` if the name of the namespace is invalid.
pub fn journal_stream_path(log_namespace: Option<&str>) -> Option<String> {
    match log_namespace {
        None => Some("/run/systemd/journal/stdout".into()),
        Some(n) => log_namespace_name_valid(n).then(|| format!("/run/systemd/journal.{n}/stdout")),
    }
}

/// A stream whose lines become messages with this priority. With `level_prefix` lines can start with a priority like
/// `<3>`.
pub fn sd_journal_stream_fd(
    identifier: Option<&str>,
    priority: i32,
    level_prefix: bool,
) -> Result<OwnedFd> {
    sd_journal_stream_fd_with_namespace(None, identifier, priority, level_prefix)
}

pub fn sd_journal_stream_fd_with_namespace(
    namespace: Option<&str>,
    identifier: Option<&str>,
    priority: i32,
    level_prefix: bool,
) -> Result<OwnedFd> {
    let identifier = identifier.unwrap_or_default().as_bytes();
    journal_stream_fd(namespace, identifier, priority, level_prefix)
}

/// Likewise, with an identifier that may not be UTF-8
pub fn journal_stream_fd(
    mut namespace: Option<&str>,
    identifier: &[u8],
    priority: i32,
    level_prefix: bool,
) -> Result<OwnedFd> {
    if !(LOG_EMERG..=LOG_DEBUG).contains(&priority) {
        return Err(Errno::EINVAL);
    }

    // With $LOG_NAMESPACE this is a mount namespace in which /run/systemd/journal/ is that of the log namespace.
    if namespace.is_some()
        && let Some(env) = secure_getenv("LOG_NAMESPACE")
    {
        if namespace != Some(env.as_str()) {
            return Err(Errno::EREMOTE);
        }
        namespace = None;
    }

    let path = journal_stream_path(namespace).ok_or(Errno::EINVAL)?;

    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    connect_unix_path(fd.as_fd(), AT_FDCWD, &path)?;
    let stream = UnixStream::from(fd);
    stream.shutdown(Shutdown::Read).map_err(|e| errno_of(&e))?;
    let fd = OwnedFd::from(stream);

    let _ = fd_inc_sndbuf(fd.as_fd(), SNDBUF_SIZE);

    // Identifier, unit, priority, level prefix, and whether to forward to syslog, kmsg and the console
    let mut header = identifier.to_vec();
    header.extend(format!("\n\n{priority}\n{}\n0\n0\n0\n", i32::from(level_prefix)).bytes());
    loop_write(fd.as_fd(), header)?;
    Ok(fd)
}

#[cfg(test)]
#[path = "tests/journal_send.rs"]
mod tests;
