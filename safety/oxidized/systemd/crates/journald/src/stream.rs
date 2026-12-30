//! `src/journal/journald-stream.c`: standard output and error of services.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use nix::sys::socket::{Shutdown, SockFlag, accept4, shutdown};
use nix::sys::stat::{SFlag, fstat};
use sd_basic::env_file::parse_env_file;
use sd_basic::errno::{errno_is_accept_again, errno_is_transient, errno_of};
use sd_basic::escape::cescape;
use sd_basic::fdset::FdSet;
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_randomize};
use sd_basic::log::{LOG_ERR, LOG_INFO, LOG_WARNING, log_pri};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::{parse_boolean, safe_atoi};
use sd_basic::process_util::pid_is_valid;
use sd_basic::selinux_util::mac_selinux_use;
use sd_basic::socket_address::getpeercred;
use sd_basic::socket_util::{getpeersec, send_one_fd_iov, socket_get_cookie};
use sd_basic::syslog_util::syslog_parse_priority;
use sd_basic::time::USEC_INFINITY;
use sd_basic::tmpfile_util::fopen_temporary;
use sd_basic::unit_name::{UNIT_NAME_MAX, UnitNameFlags, unit_name_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_warning,
    log_warning_errno,
};
use sd_event::{Enabled, Fired, PRIORITY_NORMAL, SourceId};
use sd_journal::{log_ratelimit_full, log_ratelimit_full_errno, log_ratelimit_full_errno_field};

use crate::client::client_context_check_keep_log;
use crate::console::manager_forward_console;
use crate::context::{
    client_context_acquire, client_context_maybe_refresh, client_context_release,
    client_context_test_priority,
};
use crate::kmsg::manager_forward_kmsg;
use crate::manager::*;
use crate::sync::{
    StreamSyncReq, manager_notify_stream, stream_sync_req_advance_revalidate, sync_req_drop_stream,
    sync_req_revalidate,
};
use crate::syslog::{manager_forward_syslog, syslog_fixup_facility};
use crate::wall::manager_forward_wall;

const STDOUT_STREAMS_MAX: usize = 64 * 1024;

/// The maximum length of a line of the setup protocol, which may contain a unit name. `LineMax=` may well be less.
const STDOUT_STREAM_SETUP_PROTOCOL_LINE_MAX: usize = UNIT_NAME_MAX - 1;

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLHUP: u32 = libc::EPOLLHUP as u32;

/// Why a record ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineBreak {
    Newline,
    Nul,
    LineMax,
    Eof,
    PidChange,
}

/// The line of the setup protocol that comes next, or `Running` after the last one
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StdoutStreamState {
    Identifier,
    UnitId,
    Priority,
    LevelPrefix,
    ForwardToSyslog,
    ForwardToKmsg,
    ForwardToConsole,
    Running,
}

/// Ascending in the order of their creation, and never reused.
pub type StreamId = u64;

pub struct StdoutStream {
    state: StdoutStreamState,

    pub fd: OwnedFd,

    ucred: libc::ucred,
    label: Option<String>,
    identifier: Option<Rc<[u8]>>,
    unit_id: Option<String>,
    priority: i32,
    level_prefix: bool,
    forward_to_syslog: bool,
    forward_to_kmsg: bool,
    forward_to_console: bool,

    /// The service manager has a copy of the descriptor.
    fdstore: bool,
    in_notify_queue: bool,

    buffer: Vec<u8>,
    /// How much of the buffer is in use
    length: usize,

    event_source: Option<SourceId>,

    state_file: Option<String>,

    /// The entry of the cache that this holds a reference to
    context: Option<libc::pid_t>,

    /// `_STREAM_ID=...`
    id_field: String,

    pub stream_sync_reqs: Vec<StreamSyncReq>,
}

/// Newest last
pub type StdoutStreams = BTreeMap<StreamId, StdoutStream>;

pub fn stdout_stream_free(m: &mut Manager, id: StreamId) {
    let Some(mut s) = m.stdout_streams.remove(&id) else {
        return;
    };
    for ssr in s.stream_sync_reqs.drain(..) {
        sync_req_drop_stream(m, ssr.req, id);
    }
    if let Some(c) = s.context {
        client_context_release(m, c);
    }
    if s.in_notify_queue {
        m.stdout_streams_notify_queue.retain(|i| *i != id);
    }
    m.event.drop_source(&mut s.event_source);
}

pub fn stdout_stream_terminate(m: &mut Manager, id: StreamId) {
    let Some(s) = m.stdout_streams.get_mut(&id) else {
        return;
    };
    if let Some(f) = &s.state_file {
        let _ = std::fs::remove_file(f);
    }
    for ssr in std::mem::take(&mut s.stream_sync_reqs) {
        sync_req_drop_stream(m, ssr.req, id);
        sync_req_revalidate(m, ssr.req);
    }
    stdout_stream_free(m, id);
    let _ = manager_start_or_stop_idle_timer(m);
}

fn write_state(s: &StdoutStream, state_file: &str) -> Result {
    let _ = mkdir_parents(state_file, 0o755);
    let (mut f, temp_path) = fopen_temporary(state_file)?;

    let mut text = format!(
        "# This is private data. Do not parse\n\
         PRIORITY={}\n\
         LEVEL_PREFIX={}\n\
         FORWARD_TO_SYSLOG={}\n\
         FORWARD_TO_KMSG={}\n\
         FORWARD_TO_CONSOLE={}\n\
         STREAM_ID={}\n",
        s.priority,
        u8::from(s.level_prefix),
        u8::from(s.forward_to_syslog),
        u8::from(s.forward_to_kmsg),
        u8::from(s.forward_to_console),
        s.id_field.trim_start_matches("_STREAM_ID=")
    );
    if let Some(i) = s.identifier.as_ref().filter(|i| !i.is_empty()) {
        text += &format!("IDENTIFIER={}\n", cescape(i));
    }
    if let Some(u) = s.unit_id.as_ref().filter(|u| !u.is_empty()) {
        text += &format!("UNIT={}\n", cescape(u));
    }

    f.write_all(text.as_bytes())
        .and_then(|()| std::fs::rename(&temp_path, state_file))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temp_path);
            errno_of(&e)
        })
}

/// Saves the stream, so that we can be restarted and go on with it.
fn stdout_stream_save(m: &mut Manager, id: StreamId) -> Result {
    let Some(s) = m.stdout_streams.get_mut(&id) else {
        return Ok(());
    };
    if s.state != StdoutStreamState::Running {
        return Ok(());
    }

    let state_file = match &s.state_file {
        Some(f) => f.clone(),
        None => {
            // Device, inode and cookie of the socket: inode numbers are 32 bit wide and get reused, the cookie never
            // is. It comes last so that older versions can parse the name.
            let st = fstat(&s.fd).map_err(|e| {
                log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to stat connected stream")
            })?;
            let cookie = socket_get_cookie(s.fd.as_fd()).map_err(|e| {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to get cookie of connected stream"
                )
            })?;
            format!(
                "{}/streams/{}:{}:{cookie}",
                m.runtime_directory, st.st_dev, st.st_ino
            )
        }
    };
    s.state_file = Some(state_file.clone());

    if let Err(e) = write_state(s, &state_file) {
        let _ = std::fs::remove_file(&state_file);
        return Err(log_ratelimit_full_errno!(
            LOG_ERR,
            e,
            "Failed to save stream data {state_file}"
        ));
    }

    if !s.fdstore && !s.in_notify_queue {
        s.in_notify_queue = true;
        m.stdout_streams_notify_queue.push_front(id);
        if let Some(source) = m.notify_event_source
            && let Err(e) = m.event.set_enabled(source, Enabled::On)
        {
            log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to enable notify event source");
        }
    }
    Ok(())
}

fn stdout_stream_log(m: &mut Manager, id: StreamId, mut p: &[u8], line_break: LineBreak) {
    let Some(s) = m.stdout_streams.get(&id) else {
        return;
    };
    let ucred = s.ucred;

    if let Some(c) = s.context {
        client_context_maybe_refresh(m, c, None, None, None, USEC_INFINITY);
    } else if pid_is_valid(ucred.pid) {
        let (label, unit_id) = (s.label.clone(), s.unit_id.clone());
        match client_context_acquire(
            m,
            ucred.pid,
            Some(&ucred),
            label.as_deref(),
            unit_id.as_deref(),
        ) {
            Ok(c) => {
                if let Some(s) = m.stdout_streams.get_mut(&id) {
                    s.context = Some(c);
                }
            }
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to acquire client context, ignoring"
                );
            }
        }
    }

    let Some(s) = m.stdout_streams.get(&id) else {
        return;
    };
    let context = s.context;
    let mut priority = s.priority;
    if s.level_prefix
        && let Some((prio, n)) = syslog_parse_priority(p, priority, false)
    {
        priority = prio;
        p = &p[n..];
    }

    let c = context.and_then(|c| m.client_contexts.get(c));
    if !client_context_test_priority(c, priority)
        || p.is_empty()
        || !client_context_check_keep_log(c, p)
    {
        return;
    }

    let identifier = s.identifier.clone();
    let i = identifier.as_deref();
    let (to_syslog, to_kmsg, to_console) = (
        s.forward_to_syslog || m.config.forward_to_syslog,
        s.forward_to_kmsg || m.config.forward_to_kmsg,
        s.forward_to_console || m.config.forward_to_console,
    );

    let mut iovec = Fields::new();
    iovec.push(b"_TRANSPORT=stdout");
    iovec.push(s.id_field.as_bytes());
    iovec.push_fmt(format_args!("PRIORITY={}", log_pri(priority)));
    if log_fac(priority) != 0 {
        iovec.push_fmt(format_args!("SYSLOG_FACILITY={}", log_fac(priority)));
    }
    if let Some(i) = i {
        iovec.push_field("SYSLOG_IDENTIFIER", i);
    }
    match line_break {
        // The common case is not worth a field.
        LineBreak::Newline => {}
        LineBreak::Nul => iovec.push(b"_LINE_BREAK=nul"),
        LineBreak::LineMax => iovec.push(b"_LINE_BREAK=line-max"),
        LineBreak::Eof => iovec.push(b"_LINE_BREAK=eof"),
        LineBreak::PidChange => iovec.push(b"_LINE_BREAK=pid-change"),
    }
    iovec.push_field("MESSAGE", p);

    if to_syslog {
        manager_forward_syslog(m, syslog_fixup_facility(priority), i, p, Some(&ucred), None);
    }
    if to_kmsg {
        manager_forward_kmsg(m, priority, i, p, Some(&ucred));
    }
    if to_console {
        manager_forward_console(m, priority, i, p, Some(&ucred));
    }
    if m.config.forward_to_wall {
        manager_forward_wall(m, priority, i, p, Some(&ucred));
    }

    manager_dispatch_message(m, &iovec.slices(), context, None, priority, 0);
}

/// Facility and level in one number, unlike `log_level_from_string()`, which refuses a facility.
fn syslog_parse_priority_and_facility(s: &str) -> Result<i32> {
    let prio = safe_atoi(s)?;
    if (0..=999).contains(&prio) {
        Ok(prio)
    } else {
        Err(Errno::ERANGE)
    }
}

fn is_whitespace(c: &u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn stdout_stream_line(m: &mut Manager, id: StreamId, line: &[u8], line_break: LineBreak) -> Result {
    use StdoutStreamState as State;

    // C's strstrip() removes whitespace at the end in place, thus from the line that is logged as well, unless there is
    // nothing else in it.
    let start = line
        .iter()
        .position(|c| !is_whitespace(c))
        .unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|c| !is_whitespace(c))
        .map_or(line.len(), |i| i + 1);
    let line = &line[..end];
    let p = &line[start..];

    let Some(s) = m.stdout_streams.get_mut(&id) else {
        return Ok(());
    };
    if s.state == State::Running {
        stdout_stream_log(m, id, line, line_break);
        return Ok(());
    }
    if line_break != LineBreak::Newline {
        log_ratelimit_full!(
            LOG_WARNING,
            "Control protocol line not properly terminated."
        );
        return Err(Errno::EINVAL);
    }

    let text = std::str::from_utf8(p).ok().ok_or(Errno::EINVAL);
    let boolean = |what: &str| -> Result<bool> {
        text.and_then(parse_boolean)
            .map_err(|e| log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to parse {what} line"))
    };
    match s.state {
        State::Identifier => {
            if !p.is_empty() {
                s.identifier = Some(p.into());
            }
            s.state = State::UnitId;
        }
        State::UnitId => {
            if s.ucred.uid == 0
                && let Ok(u) = text
                && unit_name_is_valid(u, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE)
            {
                s.unit_id = Some(u.to_owned());
            }
            s.state = State::Priority;
        }
        State::Priority => {
            s.priority = text
                .and_then(syslog_parse_priority_and_facility)
                .map_err(|e| {
                    log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to parse log priority line")
                })?;
            s.state = State::LevelPrefix;
        }
        State::LevelPrefix => {
            s.level_prefix = boolean("level prefix")?;
            s.state = State::ForwardToSyslog;
        }
        State::ForwardToSyslog => {
            s.forward_to_syslog = boolean("forward to syslog")?;
            s.state = State::ForwardToKmsg;
        }
        State::ForwardToKmsg => {
            s.forward_to_kmsg = boolean("copy to kmsg")?;
            s.state = State::ForwardToConsole;
        }
        State::ForwardToConsole => {
            s.forward_to_console = text.and_then(parse_boolean).inspect_err(|e| {
                // Upstream's message is without the error.
                log_ratelimit_full_errno_field!(
                    LOG_WARNING,
                    *e,
                    "Failed to parse copy to console line."
                );
            })?;
            s.state = State::Running;
            let _ = stdout_stream_save(m, id);
        }
        State::Running => {}
    }
    Ok(())
}

/// Looks for lines in `p`, and returns how much of it they took. Without `force_flush` a line that is not complete
/// stays where it is.
fn stdout_stream_scan(
    m: &mut Manager,
    id: StreamId,
    mut p: &[u8],
    force_flush: Option<LineBreak>,
) -> Result<usize> {
    let total = p.len();
    loop {
        let line_max = match m.stdout_streams.get(&id) {
            None => return Ok(total),
            Some(s) if s.state != StdoutStreamState::Running => {
                STDOUT_STREAM_SETUP_PROTOCOL_LINE_MAX
            }
            Some(_) => m.config.line_max,
        };
        let window = &p[..p.len().min(line_max)];
        let (found, skip, line_break) = match window.iter().position(|c| matches!(c, b'\n' | 0)) {
            Some(n) if window[n] == 0 => (n, n + 1, LineBreak::Nul),
            Some(n) => (n, n + 1, LineBreak::Newline),
            None if p.len() >= line_max => (line_max, line_max, LineBreak::LineMax),
            None => break,
        };
        stdout_stream_line(m, id, &p[..found], line_break)?;
        p = &p[skip..];
    }

    if let Some(line_break) = force_flush.filter(|_| !p.is_empty()) {
        stdout_stream_line(m, id, p, line_break)?;
        p = &[];
    }
    Ok(total - p.len())
}

/// Reads and processes what is there. An error is the end of the stream.
fn stdout_stream_read(m: &mut Manager, id: StreamId, buffer: &mut Vec<u8>) -> Result {
    let Some(s) = m.stdout_streams.get(&id) else {
        return Ok(());
    };
    let mut length = s.length;

    // Always leave room for another 512 bytes. The size doubles, as it does upstream.
    if length + 512 >= buffer.len() {
        buffer.resize(2 * (length + 1 + 1024), 0);
    }
    let limit =
        (buffer.len() - 1).min(m.config.line_max.max(STDOUT_STREAM_SETUP_PROTOCOL_LINE_MAX));
    if length > limit {
        // LineMax= was lowered by a reload: C fails an assertion here.
        length = limit;
    }

    let received = match receive(s.fd.as_fd(), &mut buffer[length..limit]) {
        Ok(r) => r,
        Err(e) if errno_is_transient(e) => return Ok(()),
        Err(e) => {
            return Err(log_ratelimit_full_errno!(
                LOG_WARNING,
                e,
                "Failed to read from stream"
            ));
        }
    };
    let mut l = received.size;

    if l == 0 {
        let _ = stdout_stream_scan(m, id, &buffer[..length], Some(LineBreak::Eof));
        return Err(Errno::ENODATA);
    }

    // The sender changes when a child inherits the descriptor. Then the credentials of the peer are still those of
    // the parent, which might have exited already.
    let mut start = 0;
    let pid = s.ucred.pid;
    if let Some(ucred) = received.ucred.filter(|u| u.pid != pid) {
        // What the other process left half finished
        stdout_stream_scan(m, id, &buffer[..length], Some(LineBreak::PidChange))?;
        if let Some(s) = m.stdout_streams.get_mut(&id) {
            s.ucred = ucred;
            if let Some(c) = s.context.take() {
                client_context_release(m, c);
            }
        }
        start = length;
    } else {
        l += length;
        if let (Some(s), Some(ucred)) = (m.stdout_streams.get_mut(&id), received.ucred) {
            s.ucred = ucred;
        }
    }

    let consumed = stdout_stream_scan(m, id, &buffer[start..start + l], None)?;
    buffer.copy_within(start + consumed..start + l, 0);

    let Some(s) = m.stdout_streams.get_mut(&id) else {
        return Ok(());
    };
    s.length = l - consumed;

    let reqs: Vec<_> = s.stream_sync_reqs.iter().map(|ssr| ssr.req).collect();
    for req in reqs {
        stream_sync_req_advance_revalidate(m, id, req, consumed as u64);
    }
    Ok(())
}

fn stdout_stream_process(m: &mut Manager, id: StreamId, revents: u32) {
    if revents | EPOLLIN | EPOLLHUP != EPOLLIN | EPOLLHUP {
        log_error!("Got invalid event from epoll for stdout stream: {revents:x}");
        stdout_stream_terminate(m, id);
        return;
    }

    let Some(s) = m.stdout_streams.get_mut(&id) else {
        return;
    };
    let mut buffer = std::mem::take(&mut s.buffer);
    let r = stdout_stream_read(m, id, &mut buffer);
    if let Some(s) = m.stdout_streams.get_mut(&id) {
        s.buffer = buffer;
    }
    if r.is_err() {
        stdout_stream_terminate(m, id);
    }
}

pub fn stdout_stream_install(m: &mut Manager, fd: OwnedFd) -> Result<StreamId> {
    let ucred = getpeercred(fd.as_fd()).map_err(|e| {
        log_ratelimit_full_errno!(LOG_ERR, e, "Failed to determine peer credentials")
    })?;

    let mut label = None;
    if mac_selinux_use() {
        match getpeersec(fd.as_fd()) {
            Ok(l) => label = Some(l),
            Err(Errno::EOPNOTSUPP) => {}
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to determine peer security context"
                );
            }
        }
    }

    let _ = shutdown(fd.as_raw_fd(), Shutdown::Write);

    let id = m.next_stream_id;
    m.next_stream_id += 1;

    let handler = Rc::new(move |m: &mut Manager, _: SourceId, fired: Fired| {
        if let Fired::Io { revents, .. } = fired {
            stdout_stream_process(m, id, revents);
        }
        Ok(())
    });
    let source = m
        .event
        .add_io(fd.as_raw_fd(), EPOLLIN, handler)
        .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Failed to add stream to event loop"))?;
    if let Err(e) = m.event.set_priority(source, PRIORITY_NORMAL + 5) {
        m.event.remove(source);
        return Err(log_ratelimit_full_errno!(
            LOG_ERR,
            e,
            "Failed to adjust stdout event source priority"
        ));
    }

    m.stdout_streams.insert(
        id,
        StdoutStream {
            state: StdoutStreamState::Identifier,
            fd,
            ucred,
            label,
            identifier: None,
            unit_id: None,
            priority: LOG_INFO,
            level_prefix: false,
            forward_to_syslog: false,
            forward_to_kmsg: false,
            forward_to_console: false,
            fdstore: false,
            in_notify_queue: false,
            buffer: Vec::new(),
            length: 0,
            event_source: Some(source),
            state_file: None,
            context: None,
            id_field: id_field(sd_id128_randomize()),
            stream_sync_reqs: Vec::new(),
        },
    );

    let _ = manager_start_or_stop_idle_timer(m);
    Ok(id)
}

fn id_field(id: Id128) -> String {
    format!("_STREAM_ID={id}")
}

fn stdout_stream_new(m: &mut Manager, listen_fd: RawFd, revents: u32) -> Result {
    if revents != EPOLLIN {
        log_error!("Got invalid event from epoll for stdout fd: {revents:x}");
        return Err(Errno::EIO);
    }

    let fd = match accept4(listen_fd, SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC) {
        // SAFETY: it is new.
        Ok(fd) => unsafe { own_fd(fd) },
        Err(e) if errno_is_accept_again(e) => return Ok(()),
        Err(e) => {
            return Err(log_ratelimit_full_errno!(
                LOG_ERR,
                e,
                "Failed to accept stdout connection"
            ));
        }
    };

    if m.stdout_streams.len() >= STDOUT_STREAMS_MAX {
        let pid = getpeercred(fd.as_fd()).map_or(0, |u| u.pid);
        // The client should not have to wait until the message below is written.
        drop(fd);
        manager_driver_message(
            m,
            pid,
            None,
            "Too many stdout streams, refusing connection.",
            &[],
        );
        manager_notify_stream(m, None);
        return Ok(());
    }

    let r = stdout_stream_install(m, fd);
    // There is one less in the queue of connections now, which synchronization requests may wait for.
    manager_notify_stream(m, r.ok());
    r.map(drop)
}

fn stdout_stream_load(m: &mut Manager, id: StreamId, fname: &str) -> Result {
    let Some(stream) = m.stdout_streams.get_mut(&id) else {
        return Ok(());
    };
    let state_file = format!("{}/streams/{fname}", m.runtime_directory);
    stream.state_file = Some(state_file.clone());

    let keys = [
        "PRIORITY",
        "LEVEL_PREFIX",
        "FORWARD_TO_SYSLOG",
        "FORWARD_TO_KMSG",
        "FORWARD_TO_CONSOLE",
        "IDENTIFIER",
        "UNIT",
        "STREAM_ID",
    ];
    let [
        priority,
        level_prefix,
        to_syslog,
        to_kmsg,
        to_console,
        identifier,
        unit,
        stream_id,
    ] = parse_env_file(&state_file, keys).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to read: {state_file}");
    })?;

    if let Some(i) = identifier {
        stream.identifier = Some(i.into_bytes().into());
    }
    if unit.is_some() {
        stream.unit_id = unit;
    }
    if let Some(Ok(p)) = priority.map(|p| syslog_parse_priority_and_facility(&p)) {
        stream.priority = p;
    }
    for (value, field) in [
        (level_prefix, &mut stream.level_prefix),
        (to_syslog, &mut stream.forward_to_syslog),
        (to_kmsg, &mut stream.forward_to_kmsg),
        (to_console, &mut stream.forward_to_console),
    ] {
        if let Some(Ok(b)) = value.map(|v| parse_boolean(&v)) {
            *field = b;
        }
    }
    if let Some(Ok(id)) = stream_id.map(|id| sd_id128_from_string(&id)) {
        stream.id_field = id_field(id);
    }
    Ok(())
}

fn stdout_stream_restore(m: &mut Manager, fname: &str, fd: OwnedFd) -> Result {
    if m.stdout_streams.len() >= STDOUT_STREAMS_MAX {
        log_warning!("Too many stdout streams, refusing restoring of stream.");
        return Err(Errno::ENOBUFS);
    }

    let id = stdout_stream_install(m, fd)?;
    if let Some(s) = m.stdout_streams.get_mut(&id) {
        s.state = StdoutStreamState::Running;
        s.fdstore = true;
    }
    let _ = stdout_stream_load(m, id, fname);
    Ok(())
}

/// Device, inode, and cookie, which older versions did not have. Like sscanf(), this does not mind if there is
/// something behind the numbers.
fn parse_state_file_name(fname: &str) -> Option<(u64, u64, Option<u64>)> {
    let number = |s: &str| -> Option<(u64, usize)> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        Some((s[..n].parse().ok()?, n))
    };
    let (dev, n) = number(fname)?;
    let rest = fname[n..].strip_prefix(':')?;
    let (ino, n) = number(rest)?;
    let cookie = rest[n..].strip_prefix(':').and_then(number).map(|(c, _)| c);
    Some((dev, ino, cookie))
}

fn restore_stream_from_file(
    m: &mut Manager,
    path: &str,
    fname: &str,
    fds: &mut FdSet,
    with_cookie: bool,
) -> Result {
    let Some((st_dev, st_ino, cookie)) =
        parse_state_file_name(fname).filter(|n| n.2.is_some() == with_cookie)
    else {
        return Ok(());
    };

    let mut found = None;
    for fd in fds.iter() {
        let Some(borrowed) = fds.get(fd) else {
            continue;
        };
        let st = fstat(borrowed).map_err(|e| log_error_errno!(e, "Failed to stat {fname}"))?;
        if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFSOCK
            && (st.st_dev, st.st_ino) == (st_dev, st_ino)
            && cookie.is_none_or(|c| socket_get_cookie(borrowed) == Ok(c))
        {
            found = Some(fd);
            break;
        }
    }
    if let Some(fd) = found {
        let _ = stdout_stream_restore(m, fname, fds.remove(fd)?);
        return Ok(());
    }

    log_debug!("Cannot restore stream file {fname}");
    if let Err(e) = std::fs::remove_file(format!("{path}/{fname}")) {
        log_warning_errno!(e, "Failed to remove {path}/{fname}");
    }
    Ok(())
}

/// Takes the connections of streams out of what the service manager kept for us. Without any all state files go.
pub fn manager_restore_streams(m: &mut Manager, fds: &mut FdSet) -> Result {
    let path = format!("{}/streams", m.runtime_directory);
    let d = match std::fs::read_dir(&path) {
        Ok(d) => d,
        Err(e) if errno_of(&e) == Errno::ENOENT => return Ok(()),
        Err(e) => return Err(log_warning_errno!(e, "Failed to enumerate {path}")),
    };
    let names = d
        .map(|de| de.map(|de| de.file_name()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| log_error_errno!(e, "Failed to read streams directory"))?;

    // Those with a cookie first: files without one get what is left over. Since inode numbers are reused they could
    // take a descriptor that belongs to somebody else.
    for with_cookie in [true, false] {
        for name in names.iter().filter_map(|n| n.to_str()) {
            restore_stream_from_file(m, &path, name, fds, with_cookie)?;
        }
    }
    Ok(())
}

pub fn manager_open_stdout_socket(m: &mut Manager, stdout_socket: &str) -> Result {
    let fd = manager_open_socket(m.stdout_fd.take(), stdout_socket, libc::SOCK_STREAM)?;

    set_passcred(fd.as_fd()).map_err(|e| log_error_errno!(e, "Failed to enable SO_PASSCRED"))?;
    refuse_fds(fd.as_fd());

    let handler = Rc::new(|m: &mut Manager, _: SourceId, fired: Fired| match fired {
        Fired::Io { fd, revents } => stdout_stream_new(m, fd, revents),
        _ => Ok(()),
    });
    let source = m
        .event
        .add_io(fd.as_raw_fd(), EPOLLIN, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add stdout fd to event source"))?;
    m.stdout_event_source = Some(source);
    m.stdout_fd = Some(fd);
    m.event
        .set_priority(source, PRIORITY_NORMAL + 5)
        .map_err(|e| log_error_errno!(e, "Failed to adjust priority of stdout event source"))
}

/// Has the service manager keep the connection of the stream in front of the queue, so that we get it back when we are
/// started again.
pub fn stdout_stream_send_notify(m: &mut Manager) {
    let Some(notify_fd) = m.notify_fd.as_ref().map(|fd| fd.as_fd()) else {
        return;
    };
    let Some(id) = m.stdout_streams_notify_queue.front().copied() else {
        return;
    };
    if let Some(s) = m.stdout_streams.get_mut(&id) {
        match send_one_fd_iov(
            notify_fd,
            Some(s.fd.as_fd()),
            b"FDSTORE=1",
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        ) {
            Err(Errno::EAGAIN) => return,
            Err(e) => {
                log_error_errno!(
                    e,
                    "Failed to send stream file descriptor to service manager"
                );
            }
            Ok(()) => {
                log_debug!("Successfully sent stream file descriptor to service manager.");
                s.fdstore = true;
            }
        }
        s.in_notify_queue = false;
    }
    m.stdout_streams_notify_queue.pop_front();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_files_have_two_or_three_numbers() {
        assert_eq!(parse_state_file_name("8:12:34"), Some((8, 12, Some(34))));
        assert_eq!(parse_state_file_name("8:12"), Some((8, 12, None)));
        assert_eq!(parse_state_file_name("8:12:"), Some((8, 12, None)));
        assert_eq!(parse_state_file_name("8"), None);
        assert_eq!(parse_state_file_name(".#8:12:34abc"), None);
    }
}
