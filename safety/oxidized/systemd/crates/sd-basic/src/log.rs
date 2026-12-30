//! `src/basic/log.c`: messages to the journal with structured fields, falling
//! back to syslog, the kernel log and the console.

use std::cell::RefCell;
use std::fmt::{self, Display, Write as _};
use std::io::IoSlice;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use nix::sys::socket::{
    AddressFamily, MsgFlags, SockFlag, SockType, UnixAddr, connect, sendmsg, socket,
};

use crate::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_red, ansi_highlight_yellow, ansi_highlight_yellow4,
    ansi_normal, getenv_terminal_is_dumb,
};
use crate::env_util::secure_getenv_bool;
use crate::errno::{Errno, Result, errno_of, strerror};
use crate::time::{RateLimit, USEC_PER_SEC, format_timestamp, localtime_or_gmtime_usec, now};

pub const LOG_EMERG: i32 = libc::LOG_EMERG;
pub const LOG_ALERT: i32 = libc::LOG_ALERT;
pub const LOG_CRIT: i32 = libc::LOG_CRIT;
pub const LOG_ERR: i32 = libc::LOG_ERR;
pub const LOG_WARNING: i32 = libc::LOG_WARNING;
pub const LOG_NOTICE: i32 = libc::LOG_NOTICE;
pub const LOG_INFO: i32 = libc::LOG_INFO;
pub const LOG_DEBUG: i32 = libc::LOG_DEBUG;
/// As a maximum level: log nothing at all.
pub const LOG_NULL: i32 = LOG_EMERG - 1;

string_table! {
    pub enum LogTarget {
        Console = "console",
        Kmsg = "kmsg",
        Journal = "journal",
        Syslog = "syslog",
        // The ones above are single targets that can have a level of their own.
        ConsolePrefixed = "console-prefixed",
        JournalOrKmsg = "journal-or-kmsg",
        SyslogOrKmsg = "syslog-or-kmsg",
        Auto = "auto",
        Null = "null",
    }
}

const SINGLE_TARGETS: usize = 4;

pub const fn log_pri(level: i32) -> i32 {
    level & libc::LOG_PRIMASK
}

pub fn log_level_to_string(level: i32) -> Option<&'static str> {
    Some(match level {
        LOG_NULL => "null",
        LOG_EMERG => "emerg",
        LOG_ALERT => "alert",
        LOG_CRIT => "crit",
        LOG_ERR => "err",
        LOG_WARNING => "warning",
        LOG_NOTICE => "notice",
        LOG_INFO => "info",
        LOG_DEBUG => "debug",
        _ => return None,
    })
}

pub fn log_level_from_string(s: &str) -> Option<i32> {
    (LOG_NULL..=LOG_DEBUG)
        .find(|l| log_level_to_string(*l) == Some(s))
        .or_else(|| {
            s.parse()
                .ok()
                .filter(|l| (LOG_EMERG..=LOG_DEBUG).contains(l))
        })
}

struct State {
    target: LogTarget,
    max_level: i32,
    target_max_level: [i32; SINGLE_TARGETS],
    facility: i32,
    ratelimit_kmsg: bool,
    kmsg_limit: RateLimit,

    /// `None` while closed. Usually standard error, which is not ours to close.
    console: Option<RawFd>,
    console_owned: Option<OwnedFd>,
    syslog: Option<OwnedFd>,
    syslog_is_stream: bool,
    kmsg: Option<OwnedFd>,
    journal: Option<OwnedFd>,

    show_color: Option<bool>,
    show_location: bool,
    show_time: bool,
    show_tid: bool,

    upgrade_syslog_to_journal: bool,
    always_reopen_console: bool,
    open_when_needed: bool,
    prohibit_ipc: bool,
    identifier: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    target: LogTarget::Console,
    max_level: LOG_INFO,
    target_max_level: [i32::MAX; SINGLE_TARGETS],
    facility: libc::LOG_DAEMON,
    ratelimit_kmsg: true,
    kmsg_limit: RateLimit::new(5 * USEC_PER_SEC, 200),
    console: Some(libc::STDERR_FILENO),
    console_owned: None,
    syslog: None,
    syslog_is_stream: false,
    kmsg: None,
    journal: None,
    show_color: None,
    show_location: false,
    show_time: false,
    show_tid: false,
    upgrade_syslog_to_journal: false,
    always_reopen_console: false,
    open_when_needed: false,
    prohibit_ipc: false,
    identifier: None,
});

thread_local! {
    static HELD_ACROSS_FORK: RefCell<Option<MutexGuard<'static, State>>> = const { RefCell::new(None) };
}

extern "C" fn before_fork() {
    let guard = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    HELD_ACROSS_FORK.with_borrow_mut(|held| *held = Some(guard));
}

extern "C" fn after_fork() {
    HELD_ACROSS_FORK.with_borrow_mut(Option::take);
}

extern "C" fn register_fork_handlers() {
    // SAFETY: the handlers only use the lock and storage of their thread.
    unsafe { libc::pthread_atfork(Some(before_fork), Some(after_fork), Some(after_fork)) };
}

// When the program or library is loaded, not later: to register them takes a lock of the C library that fork() has as well. A child
// would wait forever for a thread that was about to do it.
#[used]
#[unsafe(link_section = ".init_array")]
static REGISTER_FORK_HANDLERS: extern "C" fn() = register_fork_handlers;

/// The child of a fork has only the thread that forked. If another one was
/// logging at that moment, the child would wait for it forever, so fork()
/// takes the lock itself.
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn getpid() -> i32 {
    std::process::id() as i32
}

fn above_stdio(fd: OwnedFd) -> OwnedFd {
    if fd.as_raw_fd() > 2 {
        return fd;
    }
    // SAFETY: duplicates a descriptor we own into one nobody else owns.
    match Errno::result(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) }) {
        // SAFETY: the duplicate is new, so nobody else owns it.
        Ok(new) => unsafe { OwnedFd::from_raw_fd(new) },
        Err(_) => fd,
    }
}

fn open_log_device(path: &std::ffi::CStr) -> Result<OwnedFd> {
    let flags = libc::O_WRONLY | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: the path is a C string that outlives the call.
    let fd = Errno::result(unsafe { libc::open(path.as_ptr(), flags) })?;
    // SAFETY: the descriptor is new, so nobody else owns it.
    Ok(above_stdio(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn log_socket(kind: SockType, path: &str) -> Result<OwnedFd> {
    let fd = above_stdio(socket(
        AddressFamily::Unix,
        kind,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?);
    let size: libc::c_int = 8 * 1024 * 1024;
    // Blocking, since messages would get lost too early otherwise, but not
    // forever in case the receiver waits for us.
    let limit = if getpid() == 1 {
        libc::timeval {
            tv_sec: 0,
            tv_usec: 10_000,
        }
    } else {
        libc::timeval {
            tv_sec: 10,
            tv_usec: 0,
        }
    };
    // SAFETY: both options are read from valid objects of the size given.
    unsafe {
        let set = |option, value: *const libc::c_void, len| {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                value,
                len as libc::socklen_t,
            )
        };
        if set(
            libc::SO_SNDBUFFORCE,
            (&raw const size).cast(),
            size_of_val(&size),
        ) < 0
        {
            set(
                libc::SO_SNDBUF,
                (&raw const size).cast(),
                size_of_val(&size),
            );
        }
        set(
            libc::SO_SNDTIMEO,
            (&raw const limit).cast(),
            size_of_val(&limit),
        );
    }
    connect(fd.as_raw_fd(), &UnixAddr::new(path)?)?;
    Ok(fd)
}

/// Whether standard error is what `$JOURNAL_STREAM` refers to.
pub fn stderr_is_journal() -> bool {
    // A forked child gets here as well, which could wait forever for the lock of std::env.
    let Some(e) = crate::env_util::getenv("JOURNAL_STREAM") else {
        return false;
    };
    let Some((dev, ino)) = e.split_once(':') else {
        return false;
    };
    let (Ok(dev), Ok(ino)) = (dev.parse::<u64>(), ino.parse::<u64>()) else {
        return false;
    };
    nix::sys::stat::fstat(std::io::stderr()).is_ok_and(|st| st.st_dev == dev && st.st_ino == ino)
}

impl State {
    fn close_console(&mut self) {
        (self.console, self.console_owned) = (None, None);
    }

    fn open_console(&mut self) -> Result {
        if !self.always_reopen_console {
            self.console_owned = None;
            self.console = Some(libc::STDERR_FILENO);
        } else if self.console_owned.is_none() {
            let fd = open_log_device(c"/dev/console")?;
            self.console = Some(fd.as_raw_fd());
            self.console_owned = Some(fd);
        }
        Ok(())
    }

    fn open_kmsg(&mut self) -> Result {
        if self.kmsg.is_none() {
            self.kmsg = Some(open_log_device(c"/dev/kmsg")?);
        }
        Ok(())
    }

    fn open_journal(&mut self) -> Result {
        if self.journal.is_none() {
            self.journal = Some(log_socket(
                SockType::Datagram,
                "/run/systemd/journal/socket",
            )?);
        }
        Ok(())
    }

    fn open_syslog(&mut self) -> Result {
        if self.syslog.is_none() {
            let (fd, is_stream) = match log_socket(SockType::Datagram, "/dev/log") {
                Ok(fd) => (fd, false),
                Err(_) => (log_socket(SockType::Stream, "/dev/log")?, true),
            };
            (self.syslog, self.syslog_is_stream) = (Some(fd), is_stream);
        }
        Ok(())
    }

    /// Opens what the target asks for, and closes everything else: the console
    /// so that a SAK does not kill us, syslog since its socket may be replaced.
    /// An open /dev/kmsg does no harm.
    fn open(&mut self) -> Result {
        use LogTarget as T;

        let target = self.target;
        if target == T::Null {
            (self.journal, self.syslog) = (None, None);
            self.close_console();
            return Ok(());
        }

        if getpid() == 1
            || stderr_is_journal()
            || matches!(
                target,
                T::Kmsg | T::Journal | T::JournalOrKmsg | T::Syslog | T::SyslogOrKmsg
            )
        {
            if !self.prohibit_ipc {
                if matches!(target, T::Auto | T::JournalOrKmsg | T::Journal)
                    && self.open_journal().is_ok()
                {
                    self.syslog = None;
                    self.close_console();
                    return Ok(());
                }
                if matches!(target, T::SyslogOrKmsg | T::Syslog) && self.open_syslog().is_ok() {
                    self.journal = None;
                    self.close_console();
                    return Ok(());
                }
            }
            if matches!(
                target,
                T::Auto | T::JournalOrKmsg | T::SyslogOrKmsg | T::Kmsg
            ) && self.open_kmsg().is_ok()
            {
                (self.journal, self.syslog) = (None, None);
                self.close_console();
                return Ok(());
            }
        }

        (self.journal, self.syslog) = (None, None);
        self.open_console()
    }

    fn close(&mut self) {
        (self.journal, self.syslog, self.kmsg) = (None, None, None);
        self.close_console();
    }

    fn set_target(&mut self, target: LogTarget) {
        self.target = match target {
            LogTarget::Syslog if self.upgrade_syslog_to_journal => LogTarget::Journal,
            LogTarget::SyslogOrKmsg if self.upgrade_syslog_to_journal => LogTarget::JournalOrKmsg,
            t => t,
        };
    }

    fn wants_journal(&self) -> bool {
        matches!(
            self.target,
            LogTarget::Auto | LogTarget::JournalOrKmsg | LogTarget::Journal
        )
    }

    fn identifier(&self) -> String {
        self.identifier.clone().unwrap_or_else(program_name)
    }

    fn write_to_console(&mut self, r: &Record, line: &str) -> Result<bool> {
        let Some(mut fd) = self.console else {
            return Ok(false);
        };
        let pri = log_pri(r.level);
        if pri > self.target_max_level[LogTarget::Console as usize] {
            return Ok(false);
        }

        let color = self.show_color == Some(true);
        let mut out = String::new();
        if self.target == LogTarget::ConsolePrefixed {
            let _ = write!(out, "<{}>", r.level);
        }
        if self.show_time
            && let Some(t) = format_timestamp(now(libc::CLOCK_REALTIME))
        {
            let _ = write!(out, "{t} ");
        }
        if self.show_tid {
            let _ = write!(out, "({}) ", gettid());
        }
        if self.show_location {
            let (on, off) = if color {
                (ansi_highlight_yellow4(), ansi_normal())
            } else {
                ("", "")
            };
            let _ = write!(out, "{on}{}:{}{off}: ", r.file, r.line);
        }
        let on = match pri {
            _ if !color => "",
            ..=LOG_ERR => ansi_highlight_red(),
            LOG_WARNING => ansi_highlight_yellow(),
            LOG_NOTICE => ansi_highlight(),
            LOG_DEBUG => ansi_grey(),
            _ => "",
        };
        out.push_str(on);
        if let Some(prefix) = r.prefix {
            let _ = write!(out, "{prefix}: ");
        }
        out.push_str(line);
        if !on.is_empty() {
            out.push_str(ansi_normal());
        }

        // The terminal may be in raw mode, so return to the first column.
        // SAFETY: isatty() accepts any number.
        let is_tty = unsafe { libc::isatty(fd) } == 1;
        out.push_str(if is_tty && !getenv_terminal_is_dumb() {
            "\r\n"
        } else {
            "\n"
        });

        match write_all_at_once(fd, out.as_bytes()) {
            // Somebody took the console away from us with vhangup().
            Err(Errno::EIO) if getpid() == 1 => {
                self.close_console();
                self.open_console()?;
                fd = self.console.ok_or(Errno::EIO)?;
                write_all_at_once(fd, out.as_bytes())?;
            }
            r => r?,
        }
        Ok(true)
    }

    fn write_to_syslog(&self, r: &Record, line: &str) -> Result<bool> {
        let Some(fd) = &self.syslog else {
            return Ok(false);
        };
        if log_pri(r.level) > self.target_max_level[LogTarget::Syslog as usize] {
            return Ok(false);
        }
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let tm = localtime_or_gmtime_usec(now(libc::CLOCK_REALTIME), false)?;
        let mut out = format!(
            "<{}>{} {:2} {:02}:{:02}:{:02} {}[{}]: ",
            r.level,
            MONTHS[tm.tm_mon as usize % 12],
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            self.identifier(),
            getpid(),
        );
        if let Some(prefix) = r.prefix {
            let _ = write!(out, "{prefix}: ");
        }
        out.push_str(line);
        if self.syslog_is_stream {
            out.push('\0');
        }
        send(fd, &[out.as_bytes()])?;
        Ok(true)
    }

    fn write_to_kmsg(&mut self, r: &Record, line: &str) -> Result<bool> {
        if self.kmsg.is_none() || log_pri(r.level) > self.target_max_level[LogTarget::Kmsg as usize]
        {
            return Ok(false);
        }
        let mut line = line;
        if self.ratelimit_kmsg && !self.kmsg_limit.below() {
            if self.kmsg_limit.num_dropped() > 1 {
                return Ok(false);
            }
            line = "Too many messages being logged to kmsg, ignoring";
        }
        let mut out = format!("<{}>{}[{}]: ", r.level, self.identifier(), getpid());
        if let Some(prefix) = r.prefix {
            let _ = write!(out, "{prefix}: ");
        }
        out.push_str(line);
        out.push('\n');
        let fd = self.kmsg.as_ref().ok_or(Errno::EBADF)?;
        write_all_at_once(fd.as_raw_fd(), out.as_bytes())?;
        Ok(true)
    }

    fn write_to_journal(&self, r: &Record, line: &str) -> Result<bool> {
        let Some(fd) = &self.journal else {
            return Ok(false);
        };
        if log_pri(r.level) > self.target_max_level[LogTarget::Journal as usize] {
            return Ok(false);
        }

        let mut out = Vec::with_capacity(512);
        let mut field = |name: &str, value: &dyn Display| {
            append_field(&mut out, name, value.to_string().as_bytes())
        };
        field("PRIORITY", &log_pri(r.level));
        field("SYSLOG_FACILITY", &(r.level >> 3));
        field("TID", &gettid());
        field("CODE_FILE", &r.file);
        field("CODE_LINE", &r.line);
        field("CODE_FUNC", &r.func);
        if r.error != 0 {
            field("ERRNO", &r.error);
        }
        for (name, value) in r.fields {
            field(name, value);
        }
        field("SYSLOG_IDENTIFIER", &self.identifier());
        match r.prefix {
            Some(prefix) => field("MESSAGE", &format_args!("{prefix}: {line}")),
            None => field("MESSAGE", &line),
        }
        let mut append = |raw: &[u8]| {
            if let Some(eq) = raw.iter().position(|b| *b == b'=') {
                let name = String::from_utf8_lossy(&raw[..eq]);
                append_field(&mut out, &name, &raw[eq + 1..]);
            }
        };
        // See log_dispatch() for why the variable may be gone.
        let _ = CONTEXT.try_with(|c| c.borrow().iter().flatten().for_each(|raw| append(raw)));
        r.extra.iter().for_each(|raw| append(raw));
        send(fd, &[&out])?;
        Ok(true)
    }

    fn dispatch(&mut self, r: &Record) {
        use LogTarget as T;

        if self.open_when_needed {
            let _ = self.open();
        }
        for line in r.message.split(['\n', '\r']).filter(|l| !l.is_empty()) {
            let mut k = Ok(false);
            if self.wants_journal() {
                k = self.write_to_journal(r, line);
                if k.is_err_and(|e| e != Errno::EAGAIN) {
                    self.journal = None;
                }
            }
            if matches!(self.target, T::SyslogOrKmsg | T::Syslog) {
                k = self.write_to_syslog(r, line);
                if k.is_err_and(|e| e != Errno::EAGAIN) {
                    self.syslog = None;
                }
            }
            if k != Ok(true)
                && matches!(
                    self.target,
                    T::Auto | T::SyslogOrKmsg | T::JournalOrKmsg | T::Kmsg
                )
            {
                if k.is_err() {
                    let _ = self.open_kmsg();
                }
                k = self.write_to_kmsg(r, line);
                if k.is_err() {
                    self.kmsg = None;
                    let _ = self.open_console();
                }
            }
            if k != Ok(true) {
                let _ = self.write_to_console(r, line);
            }
        }
        if self.open_when_needed {
            self.close();
        }
    }
}

/// Appends a field in the journal's native protocol, in which a value with a
/// newline has to be preceded by its length.
fn append_field(out: &mut Vec<u8>, name: &str, value: &[u8]) {
    out.extend_from_slice(name.as_bytes());
    if value.contains(&b'\n') {
        out.push(b'\n');
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
    } else {
        out.push(b'=');
    }
    out.extend_from_slice(value);
    out.push(b'\n');
}

fn send(fd: &OwnedFd, parts: &[&[u8]]) -> Result {
    let iov: Vec<_> = parts.iter().map(|p| IoSlice::new(p)).collect();
    sendmsg::<()>(fd.as_raw_fd(), &iov, &[], MsgFlags::MSG_NOSIGNAL, None).map(drop)
}

/// One call, since every write() to /dev/kmsg is a record of its own.
fn write_all_at_once(fd: RawFd, data: &[u8]) -> Result {
    // SAFETY: the buffer is valid for the length given.
    Errno::result(unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) }).map(drop)
}

fn gettid() -> i32 {
    // SAFETY: always succeeds.
    unsafe { libc::gettid() }
}

/// Upstream's `program_invocation_short_name`.
pub fn program_name() -> String {
    crate::argv_util::get_program_name()
}

thread_local! {
    static CONTEXT: RefCell<Vec<Vec<Vec<u8>>>> = const { RefCell::new(Vec::new()) };
    static PREFIX: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Whether it is worth the effort to collect the fields for a [`LogContext`].
pub fn log_context_enabled() -> bool {
    static ASKED_FOR: OnceLock<bool> = OnceLock::new();
    log_get_max_level() == LOG_DEBUG
        || *ASKED_FOR.get_or_init(|| {
            secure_getenv_bool("SYSTEMD_ENABLE_LOG_CONTEXT").unwrap_or_else(|e| {
                if e != Errno::ENXIO {
                    crate::log_debug_errno!(
                        e,
                        "Failed to parse $SYSTEMD_ENABLE_LOG_CONTEXT, ignoring"
                    );
                }
                false
            })
        })
}

/// Fields, as `NAME=value`, added to all messages until this is dropped.
pub struct LogContext(());

impl LogContext {
    pub fn push(fields: Vec<Vec<u8>>) -> Self {
        CONTEXT.with_borrow_mut(|c| c.push(fields));
        Self(())
    }
}

impl Drop for LogContext {
    fn drop(&mut self) {
        CONTEXT.with_borrow_mut(Vec::pop);
    }
}

/// `LOG_SET_PREFIX()`: what the messages of this thread are about, usually a unit, until this is
/// dropped.
pub struct LogPrefix(Option<String>);

impl LogPrefix {
    pub fn set(prefix: &str) -> Self {
        Self(PREFIX.replace(Some(prefix.to_owned())))
    }
}

impl Drop for LogPrefix {
    fn drop(&mut self) {
        PREFIX.set(self.0.take());
    }
}

/// One message. Use the macros of this module to create it.
pub struct Record<'a> {
    /// A priority, optionally combined with a facility.
    pub level: i32,
    /// The error it is about, or 0.
    pub error: i32,
    pub file: &'static str,
    pub line: u32,
    pub func: &'static str,
    /// What the message is about, usually the name of a unit.
    pub prefix: Option<&'a str>,
    pub message: &'a str,
    pub fields: &'a [(&'a str, &'a dyn Display)],
    /// More fields, as `NAME=value`.
    pub extra: &'a [Vec<u8>],
}

pub fn log_dispatch(r: &Record) {
    let mut s = state();
    if s.target == LogTarget::Null {
        return;
    }
    let mut level = r.level;
    if level & libc::LOG_FACMASK == 0 {
        level |= s.facility;
    }
    let mut dispatch = |prefix: Option<&str>| {
        s.dispatch(&Record {
            level,
            prefix: r.prefix.or(prefix),
            extra: r.extra,
            fields: r.fields,
            ..*r
        });
    };
    // Destructors of libraries log through us as well, when the variables of the main thread are gone already.
    if PREFIX
        .try_with(|p| dispatch(p.borrow().as_deref()))
        .is_err()
    {
        dispatch(None);
    }
}

/// Whether a message of this priority would be logged.
pub fn log_enabled(level: i32) -> bool {
    log_pri(level) <= state().max_level
}

pub fn log_open() -> Result {
    state().open()
}

pub fn log_close() {
    state().close();
}

/// Drops the descriptors without closing them, after somebody else did.
pub fn log_forget_fds() {
    let mut s = state();
    for fd in [
        s.console_owned.take(),
        s.syslog.take(),
        s.kmsg.take(),
        s.journal.take(),
    ]
    .into_iter()
    .flatten()
    {
        let _ = fd.into_raw_fd();
    }
    s.console = None;
}

pub fn log_set_target(target: LogTarget) {
    state().set_target(target);
}

pub fn log_set_target_and_open(target: LogTarget) {
    let mut s = state();
    s.set_target(target);
    let _ = s.open();
}

/// For tests with random input. Unlike upstream's, which logs nothing, all messages are put together and then go nowhere: that can fail
/// as well.
pub fn fuzz_setup_logging() {
    log_set_target(LogTarget::Null);
    log_set_max_level(LOG_DEBUG);
}

pub fn log_get_target() -> LogTarget {
    state().target
}

/// For signal handlers: never waits, `None` if a message was being logged just now.
pub fn log_try_get_target() -> Option<LogTarget> {
    STATE.try_lock().ok().map(|s| s.target)
}

pub fn log_set_target_from_string(e: &str) -> Result {
    log_set_target(LogTarget::from_string(e).ok_or(Errno::EINVAL)?);
    Ok(())
}

/// Returns the previous level.
pub fn log_set_max_level(level: i32) -> i32 {
    // For what logs with syslog() in this process, such as modules of PAM and NSS. Without any level nothing changes there.
    // SAFETY: always succeeds.
    unsafe { libc::setlogmask((1 << (level + 1)) - 1) };
    std::mem::replace(&mut state().max_level, level)
}

/// The level a target is limited to on its own, for one of the first four.
pub fn log_get_target_max_level(target: LogTarget) -> i32 {
    state().target_max_level[target as usize]
}

pub fn log_get_max_level() -> i32 {
    state().max_level
}

/// Accepts a list, in which `target:level` is about a single target.
pub fn log_set_max_level_from_string(e: &str) -> Result {
    for word in e.split(',').filter(|w| !w.is_empty()) {
        match word.split_once(':') {
            None => {
                log_set_max_level(log_level_from_string(word).ok_or(Errno::EINVAL)?);
            }
            Some((target, level)) => {
                let target = LogTarget::from_string(target).ok_or(Errno::EINVAL)? as usize;
                if target >= SINGLE_TARGETS {
                    return Err(Errno::EINVAL);
                }
                state().target_max_level[target] =
                    log_level_from_string(level).ok_or(Errno::EINVAL)?;
            }
        }
    }
    Ok(())
}

pub fn log_max_levels_to_string(level: i32) -> String {
    let mut out = log_level_to_string(level).map_or_else(|| level.to_string(), str::to_owned);
    for (target, max) in LogTarget::ALL.iter().zip(state().target_max_level) {
        if max != i32::MAX {
            let _ = write!(
                out,
                ",{target}:{}",
                log_level_to_string(max).unwrap_or("null")
            );
        }
    }
    out
}

pub fn log_set_facility(facility: i32) {
    state().facility = facility;
}

/// Overrides the program name that messages carry.
pub fn log_set_identifier(identifier: &str) {
    state().identifier = Some(identifier.to_owned());
}

pub fn log_show_color(b: bool) {
    state().show_color = Some(b);
}

pub fn log_get_show_color() -> bool {
    state().show_color == Some(true)
}

pub fn log_show_location(b: bool) {
    state().show_location = b;
}

pub fn log_get_show_location() -> bool {
    state().show_location
}

pub fn log_show_time(b: bool) {
    state().show_time = b;
}

pub fn log_get_show_time() -> bool {
    state().show_time
}

pub fn log_show_tid(b: bool) {
    state().show_tid = b;
}

pub fn log_get_show_tid() -> bool {
    state().show_tid
}

pub fn log_set_ratelimit_kmsg(b: bool) {
    state().ratelimit_kmsg = b;
}

pub fn log_on_console() -> bool {
    let s = state();
    matches!(s.target, LogTarget::Console | LogTarget::ConsolePrefixed)
        || (s.syslog.is_none() && s.kmsg.is_none() && s.journal.is_none())
}

pub fn log_set_upgrade_syslog_to_journal(b: bool) {
    let mut s = state();
    s.upgrade_syslog_to_journal = b;
    let target = s.target;
    s.set_target(target);
}

pub fn log_set_always_reopen_console(b: bool) {
    state().always_reopen_console = b;
}

pub fn log_set_open_when_needed(b: bool) {
    state().open_when_needed = b;
}

pub fn log_set_prohibit_ipc(b: bool) {
    state().prohibit_ipc = b;
}

/// Decides now what `auto` stands for, since that depends on standard error.
pub fn log_settle_target() {
    let mut s = state();
    if s.target == LogTarget::Auto {
        s.target = if getpid() != 1 && !stderr_is_journal() {
            LogTarget::Console
        } else if s.prohibit_ipc {
            LogTarget::Kmsg
        } else {
            LogTarget::JournalOrKmsg
        };
    }
}

/// Keeps logging to the current standard error when that is rearranged.
pub fn log_dup_console() -> Result {
    let mut s = state();
    let Some(fd) = s.console.filter(|fd| *fd < 3) else {
        return Ok(());
    };
    // SAFETY: takes numbers only, and fails if the first is no descriptor.
    let copy = Errno::result(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) })?;
    // SAFETY: the duplicate is new, so nobody else owns it.
    let copy = unsafe { OwnedFd::from_raw_fd(copy) };
    s.console = Some(copy.as_raw_fd());
    s.console_owned = Some(copy);
    Ok(())
}

/// Only PID 1 going down is an emergency for everybody.
pub fn log_emergency_level() -> i32 {
    if getpid() == 1 { LOG_EMERG } else { LOG_ERR }
}

/// Applies one switch of the kernel command line. Returns false if it is not
/// about logging.
pub fn log_parse_proc_cmdline_item(key: &str, value: Option<&str>) -> bool {
    let missing = |key: &str| {
        crate::log_warning!("Missing argument for {key}= kernel command line switch, ignoring.");
        true
    };
    let boolean = |what: &str, set: fn(bool)| {
        match parse_boolean(value.unwrap_or("1")) {
            Some(b) => set(b),
            None => crate::log_warning!(
                "Failed to parse {what} '{}', ignoring.",
                value.unwrap_or("")
            ),
        }
        true
    };
    match key.replace('-', "_").as_str() {
        "debug" if value.is_none() => {
            log_set_max_level(LOG_DEBUG);
            true
        }
        "systemd.log_target" => match value {
            None | Some("") => missing(key),
            Some(v) => {
                if log_set_target_from_string(v).is_err() {
                    crate::log_warning!("Failed to parse log target '{v}', ignoring.");
                }
                true
            }
        },
        "systemd.log_level" => match value {
            None | Some("") => missing(key),
            Some(v) => {
                if log_set_max_level_from_string(v).is_err() {
                    crate::log_warning!("Failed to parse log level setting '{v}', ignoring.");
                }
                true
            }
        },
        "systemd.log_color" => boolean("log color setting", log_show_color),
        "systemd.log_location" => boolean("log location setting", log_show_location),
        "systemd.log_tid" => boolean("log tid setting", log_show_tid),
        "systemd.log_time" => boolean("log time setting", log_show_time),
        "systemd.log_ratelimit_kmsg" => {
            boolean("log ratelimit kmsg boolean", log_set_ratelimit_kmsg)
        }
        _ => false,
    }
}

pub fn log_parse_environment_variables() {
    let env = |name| std::env::var(name).ok();

    if let Some(e) = env("SYSTEMD_LOG_TARGET")
        && log_set_target_from_string(&e).is_err()
    {
        crate::log_warning!("Failed to parse log target '{e}', ignoring.");
    }

    // An explicit level wins over the general wish for debug output.
    if let Some(e) = env("SYSTEMD_LOG_LEVEL") {
        if let Err(r) = log_set_max_level_from_string(&e) {
            crate::log_warning_errno!(r, "Failed to parse log level '{e}', ignoring");
        }
    } else if let Some(e) = env("DEBUG_INVOCATION") {
        match parse_boolean(&e) {
            Some(true) => {
                log_set_max_level(LOG_DEBUG);
            }
            Some(false) => {}
            None => crate::log_warning!(
                "Failed to parse $DEBUG_INVOCATION value, ignoring: Invalid argument"
            ),
        }
    }

    type Switch = (&'static str, &'static str, fn(bool));
    let switches: [Switch; 5] = [
        ("SYSTEMD_LOG_COLOR", "log color", log_show_color),
        ("SYSTEMD_LOG_LOCATION", "log location", log_show_location),
        ("SYSTEMD_LOG_TIME", "log time", log_show_time),
        ("SYSTEMD_LOG_TID", "log tid", log_show_tid),
        (
            "SYSTEMD_LOG_RATELIMIT_KMSG",
            "log ratelimit kmsg boolean",
            log_set_ratelimit_kmsg,
        ),
    ];
    for (name, what, set) in switches {
        if let Some(e) = env(name) {
            match parse_boolean(&e) {
                Some(b) => set(b),
                None => crate::log_warning!("Failed to parse {what} '{e}', ignoring."),
            }
        }
    }
}

/// The environment, and in the service manager and its children the kernel command line, too.
pub fn log_parse_environment() {
    if getpid() == 1 || crate::argv_util::invoked_by_systemd() {
        let _ = crate::proc_cmdline::proc_cmdline_parse(
            |key, value| {
                log_parse_proc_cmdline_item(key, value);
                Ok(())
            },
            crate::proc_cmdline::ProcCmdlineFlags::STRIP_RD_PREFIX,
        );
    }
    log_parse_environment_variables();
}

// Not parse_util's, which in turn may log.
fn parse_boolean(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "yes" | "y" | "true" | "t" | "on" => Some(true),
        "0" | "no" | "n" | "false" | "f" | "off" => Some(false),
        _ => None,
    }
}

/// The setup of a daemon or tool.
pub fn log_setup() {
    log_set_target(LogTarget::Auto);
    log_parse_environment();
    let _ = log_open();
    if log_on_console() && state().show_color.is_none() {
        log_show_color(true);
    }
}

/// What the `_errno` macros accept as the error.
pub trait ToErrno {
    fn to_errno(&self) -> Errno;
}

impl ToErrno for Errno {
    fn to_errno(&self) -> Errno {
        *self
    }
}

impl ToErrno for std::io::Error {
    fn to_errno(&self) -> Errno {
        errno_of(self)
    }
}

impl<T: ToErrno> ToErrno for &T {
    fn to_errno(&self) -> Errno {
        (*self).to_errno()
    }
}

/// For messages that C gives the result of a call, whether it failed or not: 0 is no error, and makes no `ERRNO=`.
impl ToErrno for Option<Errno> {
    fn to_errno(&self) -> Errno {
        self.unwrap_or(Errno::UnknownErrno)
    }
}

impl<T, E: ToErrno> ToErrno for std::result::Result<T, E> {
    fn to_errno(&self) -> Errno {
        self.as_ref().err().map_or(Errno::UnknownErrno, E::to_errno)
    }
}

/// The error that a message is about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cause {
    #[default]
    None,
    /// Its description comes after the message, like ": %m".
    Described(Errno),
    /// The message does not say what it is, there is only the field `ERRNO=`.
    Field(Errno),
}

impl Cause {
    pub fn errno(self) -> Option<Errno> {
        match self {
            Self::Described(e) | Self::Field(e) if e != Errno::UnknownErrno => Some(e),
            _ => None,
        }
    }

    /// The whole message.
    pub fn describe(self, message: fmt::Arguments<'_>) -> String {
        match self {
            Self::Described(e) => format!("{message}: {}", strerror(e)),
            _ => message.to_string(),
        }
    }
}

impl From<Option<Errno>> for Cause {
    fn from(error: Option<Errno>) -> Self {
        error.map_or(Self::None, Self::Described)
    }
}

/// Behind the macros.
pub fn log_internal(
    level: i32,
    cause: impl Into<Cause>,
    (file, line, func): (&'static str, u32, &'static str),
    fields: &[(&str, &dyn Display)],
    message: fmt::Arguments<'_>,
) {
    if !log_enabled(level) {
        return;
    }
    let cause = cause.into();
    let message = cause.describe(message);
    log_dispatch(&Record {
        level,
        error: cause.errno().map_or(0, |e| e as i32),
        file,
        line,
        func,
        prefix: None,
        message: &message,
        fields,
        extra: &[],
    });
}

/// `log_full!(level, "format", args...)`
#[macro_export]
macro_rules! log_full {
    ($level:expr, $($arg:tt)+) => {
        $crate::log::log_internal($level, None, (file!(), line!(), module_path!()), &[], format_args!($($arg)+))
    };
}

/// `log_full_errno!(level, error, "format", args...)` appends ": " and the
/// description of the error, and evaluates to the error as an `Errno`.
#[macro_export]
macro_rules! log_full_errno {
    ($level:expr, $error:expr, $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::log::log_internal(
            $level, Some(error), (file!(), line!(), module_path!()), &[], format_args!($($arg)+));
        error
    }};
}

/// `log_full_errno!` without the description, where upstream's message has no `%m`: the error is
/// only in the field `ERRNO=`.
#[macro_export]
macro_rules! log_full_errno_field {
    ($level:expr, $error:expr, $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::log::log_internal(
            $level, $crate::log::Cause::Field(error), (file!(), line!(), module_path!()), &[], format_args!($($arg)+));
        error
    }};
}

/// Logs that there is no memory, and evaluates to `ENOMEM`.
#[macro_export]
macro_rules! log_oom {
    () => {
        $crate::log_error_errno_field!($crate::Errno::ENOMEM, "Out of memory.")
    };
}

/// `SYNTHETIC_ERRNO()`: a message about a mistake that we have noticed ourselves. It has no `ERRNO=`, and evaluates to the errno.
#[macro_export]
macro_rules! log_full_synthetic {
    ($level:expr, $errno:expr, $($arg:tt)+) => {{
        $crate::log_full!($level, $($arg)+);
        $errno
    }};
}
#[macro_export]
macro_rules! log_debug_synthetic {
    ($errno:expr, $($arg:tt)+) => { $crate::log_full_synthetic!($crate::log::LOG_DEBUG, $errno, $($arg)+) };
}
#[macro_export]
macro_rules! log_error_synthetic {
    ($errno:expr, $($arg:tt)+) => { $crate::log_full_synthetic!($crate::log::LOG_ERR, $errno, $($arg)+) };
}

/// `log_struct!(level, ["FIELD" => value, ...], "format", args...)`
#[macro_export]
macro_rules! log_struct {
    ($level:expr, [$($name:expr => $value:expr),* $(,)?], $($arg:tt)+) => {
        $crate::log::log_internal(
            $level, None, (file!(), line!(), module_path!()), &[$(($name, &$value)),*], format_args!($($arg)+))
    };
}

/// `log_struct!` with an error like `log_full_errno_field!`.
#[macro_export]
macro_rules! log_struct_errno_field {
    ($level:expr, $error:expr, [$($name:expr => $value:expr),* $(,)?], $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::log::log_internal(
            $level, $crate::log::Cause::Field(error), (file!(), line!(), module_path!()), &[$(($name, &$value)),*],
            format_args!($($arg)+));
        error
    }};
}

/// `log_struct!` with an error like `log_full_errno!`.
#[macro_export]
macro_rules! log_struct_errno {
    ($level:expr, $error:expr, [$($name:expr => $value:expr),* $(,)?], $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::log::log_internal(
            $level, Some(error), (file!(), line!(), module_path!()), &[$(($name, &$value)),*],
            format_args!($($arg)+));
        error
    }};
}

#[macro_export]
macro_rules! log_debug { ($($arg:tt)+) => { $crate::log_full!($crate::log::LOG_DEBUG, $($arg)+) }; }
#[macro_export]
macro_rules! log_info { ($($arg:tt)+) => { $crate::log_full!($crate::log::LOG_INFO, $($arg)+) }; }
#[macro_export]
macro_rules! log_notice { ($($arg:tt)+) => { $crate::log_full!($crate::log::LOG_NOTICE, $($arg)+) }; }
#[macro_export]
macro_rules! log_warning { ($($arg:tt)+) => { $crate::log_full!($crate::log::LOG_WARNING, $($arg)+) }; }
#[macro_export]
macro_rules! log_error { ($($arg:tt)+) => { $crate::log_full!($crate::log::LOG_ERR, $($arg)+) }; }
#[macro_export]
macro_rules! log_emergency {
    ($($arg:tt)+) => { $crate::log_full!($crate::log::log_emergency_level(), $($arg)+) };
}
#[macro_export]
macro_rules! log_debug_errno {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno!($crate::log::LOG_DEBUG, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_info_errno {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno!($crate::log::LOG_INFO, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_notice_errno {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno!($crate::log::LOG_NOTICE, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_warning_errno {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno!($crate::log::LOG_WARNING, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_error_errno {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno!($crate::log::LOG_ERR, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_emergency_errno {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno!($crate::log::log_emergency_level(), $e, $($arg)+) };
}

#[macro_export]
macro_rules! log_debug_errno_field {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno_field!($crate::log::LOG_DEBUG, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_info_errno_field {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno_field!($crate::log::LOG_INFO, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_notice_errno_field {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno_field!($crate::log::LOG_NOTICE, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_warning_errno_field {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno_field!($crate::log::LOG_WARNING, $e, $($arg)+) };
}
#[macro_export]
macro_rules! log_error_errno_field {
    ($e:expr, $($arg:tt)+) => { $crate::log_full_errno_field!($crate::log::LOG_ERR, $e, $($arg)+) };
}

/// Where a unit file setting is: unit, file, and line (0 if not known).
#[derive(Clone, Copy, Default)]
pub struct SyntaxLocation<'a> {
    pub unit: Option<&'a str>,
    pub config_file: Option<&'a str>,
    pub config_line: u32,
}

/// SD_MESSAGE_INVALID_CONFIGURATION
const MESSAGE_INVALID_CONFIGURATION: &str = "c772d24e9a884cbeb9ea12625c306c01";

/// Behind [`log_syntax_full()`](crate::conf_parser::log_syntax_full).
pub(crate) fn log_syntax_internal(
    at: SyntaxLocation<'_>,
    level: i32,
    error: impl Into<Cause>,
    code: (&'static str, u32, &'static str),
    message: fmt::Arguments<'_>,
) {
    let mut fields: Vec<(&str, &dyn Display)> =
        vec![("MESSAGE_ID", &MESSAGE_INVALID_CONFIGURATION)];
    if let Some(file) = &at.config_file {
        fields.push(("CONFIG_FILE", file));
        if at.config_line > 0 {
            fields.push(("CONFIG_LINE", &at.config_line));
        }
    }
    if let Some(unit) = &at.unit {
        fields.push((if getpid() == 1 { "UNIT" } else { "USER_UNIT" }, unit));
    }
    match (at.config_file, at.unit) {
        (Some(file), _) if at.config_line > 0 => {
            log_internal(
                level,
                error,
                code,
                &fields,
                format_args!("{file}:{}: {message}", at.config_line),
            );
        }
        (Some(file), _) => log_internal(
            level,
            error,
            code,
            &fields,
            format_args!("{file}: {message}"),
        ),
        (None, Some(unit)) => log_internal(
            level,
            error,
            code,
            &fields,
            format_args!("{unit}: {message}"),
        ),
        (None, None) => log_internal(level, error, code, &fields, message),
    }
}

/// `log_syntax!(location, level, "format", args...)`
#[macro_export]
macro_rules! log_syntax {
    ($at:expr, $level:expr, $($arg:tt)+) => {
        $crate::conf_parser::log_syntax_full(
            $at, $level, None, (file!(), line!(), module_path!()), format_args!($($arg)+))
    };
}

/// Like `log_syntax!`, with an error that is appended and returned.
#[macro_export]
macro_rules! log_syntax_errno {
    ($at:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::conf_parser::log_syntax_full(
            $at, $level, Some(error), (file!(), line!(), module_path!()), format_args!($($arg)+));
        error
    }};
}

/// `log_syntax_errno!` for messages that do not say what the error is.
#[macro_export]
macro_rules! log_syntax_errno_field {
    ($at:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::conf_parser::log_syntax_full(
            $at, $level, $crate::log::Cause::Field(error), (file!(), line!(), module_path!()), format_args!($($arg)+));
        error
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_targets_have_names() {
        assert_eq!(log_level_from_string("err"), Some(LOG_ERR));
        assert_eq!(log_level_from_string("null"), Some(LOG_NULL));
        assert_eq!(log_level_from_string("7"), Some(LOG_DEBUG));
        assert_eq!(log_level_from_string("8"), None);
        assert_eq!(
            LogTarget::from_string("journal-or-kmsg"),
            Some(LogTarget::JournalOrKmsg)
        );
    }

    #[test]
    fn a_child_can_log_no_matter_what_other_threads_do() {
        use std::sync::atomic::{AtomicBool, Ordering};

        static STOP: AtomicBool = AtomicBool::new(false);
        let busy = std::thread::spawn(|| {
            while !STOP.load(Ordering::Relaxed) {
                // Holds the lock most of the time.
                let guard = state();
                std::hint::black_box(&guard.max_level);
                std::thread::yield_now();
            }
        });
        for _ in 0..200 {
            // SAFETY: the child only takes the lock and leaves.
            unsafe {
                let pid = libc::fork();
                assert!(pid >= 0);
                if pid == 0 {
                    libc::alarm(5);
                    drop(state());
                    libc::_exit(0);
                }
                let mut status = 0;
                assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
                assert!(libc::WIFEXITED(status), "the child hung");
            }
        }
        STOP.store(true, Ordering::Relaxed);
        busy.join().unwrap();
    }

    /// Modules that others write use syslog(), which has a limit of its own. In a child, since other tests log.
    #[test]
    fn syslog_has_the_same_limit() {
        // SAFETY: the child only changes its own limits, and 0 for a mask asks for the one there is.
        unsafe {
            let pid = libc::fork();
            if pid == 0 {
                let limits = [(LOG_DEBUG, 0xff), (LOG_ERR, 0xf), (LOG_NULL, 0xf)];
                let good = limits.iter().all(|(level, mask)| {
                    log_set_max_level(*level);
                    libc::setlogmask(0) == *mask
                });
                libc::_exit(i32::from(!good));
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
            assert_eq!(status, 0);
        }
    }

    #[test]
    fn multi_line_values_are_length_prefixed() {
        let mut out = Vec::new();
        append_field(&mut out, "A", b"b");
        append_field(&mut out, "C", b"d\ne");
        assert_eq!(out, b"A=b\nC\n\x03\0\0\0\0\0\0\0d\ne\n");
    }
}
