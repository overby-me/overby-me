//! `src/login/logind-inhibit.c`: locks that delay or block shutdown, sleep and so on. Whoever holds one has the writing
//! side of a FIFO, and releases the lock by closing it.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::{mkfifo, unlink};
use sd_basic::env_file::parse_env_file;
use sd_basic::escape::{UnescapeFlags, cescape, cunescape};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::io_util::pipe_eof;
use sd_basic::mkdir::{MkdirFlags, mkdir_safe_label};
use sd_basic::parse_util::safe_atou64;
use sd_basic::pidref::{PidRef, pidref_acquire_pidfd_id, pidref_is_set, pidref_set_pidstr};
use sd_basic::string_util::strna;
use sd_basic::time::DualTimestamp;
use sd_basic::user_util::{UID_INVALID, parse_uid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_warning_errno_field, string_table,
};
use sd_event::{PRIORITY_IDLE, SourceId};
use sd_varlink::json::{Builder, Value, json_underscorify};

use crate::logind::{InhibitorId, Manager};
use crate::logind_core::manager_get_session_by_pidref;
use crate::logind_dbus::manager_send_changed;
use crate::logind_session::session_is_active;
use crate::state_file::{StateFile, make_state_directory};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct InhibitWhat: u32 {
        const SHUTDOWN = 1 << 0;
        const SLEEP = 1 << 1;
        const IDLE = 1 << 2;
        const HANDLE_POWER_KEY = 1 << 3;
        const HANDLE_SUSPEND_KEY = 1 << 4;
        const HANDLE_HIBERNATE_KEY = 1 << 5;
        const HANDLE_LID_SWITCH = 1 << 6;
        const HANDLE_REBOOT_KEY = 1 << 7;
    }
}

const INHIBIT_WHAT_TABLE: [(InhibitWhat, &str); 8] = [
    (InhibitWhat::SHUTDOWN, "shutdown"),
    (InhibitWhat::SLEEP, "sleep"),
    (InhibitWhat::IDLE, "idle"),
    (InhibitWhat::HANDLE_POWER_KEY, "handle-power-key"),
    (InhibitWhat::HANDLE_SUSPEND_KEY, "handle-suspend-key"),
    (InhibitWhat::HANDLE_HIBERNATE_KEY, "handle-hibernate-key"),
    (InhibitWhat::HANDLE_LID_SWITCH, "handle-lid-switch"),
    (InhibitWhat::HANDLE_REBOOT_KEY, "handle-reboot-key"),
];

impl InhibitWhat {
    fn names(self) -> impl Iterator<Item = &'static str> {
        INHIBIT_WHAT_TABLE
            .iter()
            .filter(move |(w, _)| self.contains(*w))
            .map(|(_, name)| *name)
    }
}

string_table! {
    /// The first ones are the stronger ones.
    pub enum InhibitMode {
        Block = "block",
        BlockWeak = "block-weak",
        Delay = "delay",
    }
}

pub struct Inhibitor {
    pub id: String,
    pub state_file: String,

    pub event_source: Option<SourceId>,

    pub started: bool,

    pub what: InhibitWhat,
    pub who: Option<String>,
    pub why: Option<String>,
    /// `None` until it was loaded or set.
    pub mode: Option<InhibitMode>,

    pub pid: PidRef,
    pub uid: u32,

    pub since: DualTimestamp,

    pub fifo_path: Option<String>,
    pub fifo_fd: Option<OwnedFd>,
}

pub fn inhibitor_new(m: &mut Manager, id: &str) -> Result<InhibitorId> {
    m.inhibitors.insert(Inhibitor {
        id: id.into(),
        state_file: format!("/run/systemd/inhibit/{id}"),
        event_source: None,
        started: false,
        what: InhibitWhat::empty(),
        who: None,
        why: None,
        mode: None,
        pid: PidRef::NULL,
        uid: UID_INVALID,
        since: DualTimestamp::NULL,
        fifo_path: None,
        fifo_fd: None,
    })
}

/// Neither the state file nor the FIFO are removed, both are meant for the next start of the daemon.
pub fn inhibitor_free(m: &mut Manager, i: InhibitorId) {
    if let Some(mut inhibitor) = m.inhibitors.remove(i) {
        m.daemon.event.drop_source(&mut inhibitor.event_source);
    }
}

fn inhibitor_save(i: &Inhibitor) -> Result {
    make_state_directory("/run/systemd/inhibit")?;

    let mut f = StateFile::new(&i.state_file)?;
    f.line(format_args!(
        "WHAT={}",
        inhibit_what_to_string(i.what).unwrap_or_default()
    ));
    f.line(format_args!(
        "MODE={}",
        i.mode.map_or("", InhibitMode::as_str)
    ));
    f.line(format_args!("UID={}", i.uid));
    if pidref_is_set(&i.pid) {
        f.line(format_args!("PID={}", i.pid.pid));
        let _ = pidref_acquire_pidfd_id(&i.pid);
        if i.pid.fd_id.get() != 0 {
            f.line(format_args!("PIDFDID={}", i.pid.fd_id.get()));
        }
    }
    // Escaped twice, for historical reasons.
    f.assignment("WHO=", Some(&cescape(i.who.as_deref().unwrap_or_default())));
    f.assignment("WHY=", Some(&cescape(i.why.as_deref().unwrap_or_default())));
    f.assignment("FIFO=", i.fifo_path.as_deref());
    f.finish()
}

fn bus_manager_send_inhibited_change(m: &mut Manager, i: InhibitorId) {
    let property = if m[i].mode == Some(InhibitMode::Delay) {
        "DelayInhibited"
    } else {
        "BlockInhibited"
    };
    manager_send_changed(m, &[property, "NCurrentInhibitors"]);
}

fn log_inhibitor(i: &Inhibitor, what: &str) {
    log_debug!(
        "Inhibitor {} ({}) pid={} uid={} mode={} {what}.",
        strna(i.who.as_deref()),
        strna(i.why.as_deref()),
        i.pid.pid,
        i.uid,
        i.mode.map_or("", InhibitMode::as_str)
    );
}

pub fn inhibitor_start(m: &mut Manager, i: InhibitorId) {
    if m[i].started {
        return;
    }
    m[i].since = DualTimestamp::now();
    log_inhibitor(&m[i], "started");
    m[i].started = true;

    let _ = inhibitor_save(&m[i]);
    bus_manager_send_inhibited_change(m, i);
}

pub fn inhibitor_stop(m: &mut Manager, i: InhibitorId) {
    if m[i].started {
        log_inhibitor(&m[i], "stopped");
    }
    inhibitor_remove_fifo(m, i);
    let _ = unlink(m[i].state_file.as_str());
    m[i].started = false;
    bus_manager_send_inhibited_change(m, i);
}

pub fn inhibitor_load(m: &mut Manager, i: InhibitorId) -> Result {
    let inhibitor = &mut m[i];
    let state_file = &inhibitor.state_file;
    let [what, uid, pid, pidfdid, who, why, mode, fifo_path] = parse_env_file(
        state_file,
        [
            "WHAT", "UID", "PID", "PIDFDID", "WHO", "WHY", "MODE", "FIFO",
        ],
    )
    .map_err(|e| log_error_errno!(e, "Failed to read {state_file}"))?;

    if let Ok(what) = what
        .as_deref()
        .map_or(Ok(InhibitWhat::empty()), inhibit_what_from_string)
    {
        inhibitor.what = what;
    }
    if let Some(mode) = mode
        .as_deref()
        .map_or(Some(InhibitMode::Block), InhibitMode::from_string)
    {
        inhibitor.mode = Some(mode);
    }
    if let Some(uid) = uid {
        match parse_uid(&uid) {
            Ok(uid) => inhibitor.uid = uid,
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse UID of inhibitor: {uid}");
            }
        }
    }

    inhibitor.pid = PidRef::NULL;
    if let Some(pid) = pid {
        match pidref_set_pidstr(&pid) {
            Ok(pidref) => inhibitor.pid = pidref,
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse PID of inhibitor, ignoring: {pid}");
            }
        }
        if pidref_is_set(&inhibitor.pid)
            && let Some(pidfdid) = pidfdid
        {
            match safe_atou64(&pidfdid) {
                Err(e) => {
                    log_warning_errno_field!(
                        e,
                        "Failed to parse leader pidfd ID, ignoring: {pidfdid}"
                    );
                }
                Ok(id) => {
                    let _ = pidref_acquire_pidfd_id(&inhibitor.pid);
                    if id != inhibitor.pid.fd_id.get() {
                        log_debug!("PID got recycled, ignoring.");
                        inhibitor.pid = PidRef::NULL;
                    }
                }
            }
        }
    }

    for (name, value, field) in [
        ("who", who, &mut inhibitor.who),
        ("why", why, &mut inhibitor.why),
    ] {
        if let Some(value) = value {
            let value = cunescape(&value, UnescapeFlags::empty())
                .map_err(|e| log_debug_errno!(e, "Failed to unescape \"{name}\" of inhibitor"))?;
            *field = Some(value);
        }
    }

    if fifo_path.is_some() {
        inhibitor.fifo_path = fifo_path;
        // The writing side is closed again right away. If nobody else has it the reading side finds out.
        inhibitor_create_fifo(m, i).map_err(|e| log_error_errno!(e, "Failed to reopen FIFO"))?;
    }
    Ok(())
}

/// Returns the writing side.
pub fn inhibitor_create_fifo(m: &mut Manager, i: InhibitorId) -> Result<OwnedFd> {
    let path = match &m[i].fifo_path {
        Some(path) => path.clone(),
        None => {
            mkdir_safe_label("/run/systemd/inhibit", 0o755, 0, 0, MkdirFlags::WARN_MODE)?;
            let path = format!("/run/systemd/inhibit/{}.ref", m[i].id);
            m[i].fifo_path = Some(path.clone());
            match mkfifo(path.as_str(), Mode::from_bits_truncate(0o600)) {
                Ok(()) | Err(Errno::EEXIST) => (),
                Err(e) => return Err(e),
            }
            path
        }
    };
    let flags = OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    if m[i].fifo_fd.is_none() {
        m[i].fifo_fd = Some(open(path.as_str(), OFlag::O_RDONLY | flags, Mode::empty())?);
    }
    if m[i].event_source.is_none()
        && let Some(fd) = &m[i].fifo_fd
    {
        // Only for the end of the last writer.
        let handler = Rc::new(move |m: &mut Manager, _, _| {
            inhibitor_stop(m, i);
            inhibitor_free(m, i);
            Ok(())
        });
        let fd = fd.as_raw_fd();
        let source = m.daemon.event.add_io(fd, 0, handler)?;
        m[i].event_source = Some(source);
        m.daemon.event.set_priority(source, PRIORITY_IDLE - 10)?;
        m.daemon.event.set_description(source, "inhibitor-ref");
    }
    open(path.as_str(), OFlag::O_WRONLY | flags, Mode::empty())
}

fn inhibitor_remove_fifo(m: &mut Manager, i: InhibitorId) {
    let mut source = m[i].event_source.take();
    m.daemon.event.drop_source(&mut source);
    m[i].fifo_fd = None;
    if let Some(path) = m[i].fifo_path.take() {
        let _ = unlink(path.as_str());
    }
}

pub fn inhibitor_is_orphan(i: &Inhibitor) -> bool {
    let Some(fd) = &i.fifo_fd else { return true };
    !i.started || i.fifo_path.is_none() || pipe_eof(fd.as_fd()) != Ok(false)
}

pub fn manager_inhibit_what(m: &Manager, mode: InhibitMode) -> InhibitWhat {
    m.inhibitors
        .iter()
        .filter(|(_, i)| i.started && i.mode == Some(mode))
        .map(|(_, i)| i.what)
        .collect()
}

fn pidref_is_active_session(m: &Manager, pid: &PidRef) -> bool {
    // Processes that belong to no session count wherever one is.
    manager_get_session_by_pidref(m, pid).is_ok_and(|s| s.is_none_or(|s| session_is_active(m, s)))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ManagerIsInhibitedFlags: u32 {
        /// Only look at delay inhibitors, instead of all others.
        const CHECK_DELAY = 1 << 0;
        /// Leave out those of sessions in the background.
        const IGNORE_INACTIVE = 1 << 1;
    }
}

pub struct Inhibited {
    pub since: DualTimestamp,
    /// The strongest one.
    pub offending: InhibitorId,
}

pub fn manager_is_inhibited(
    m: &Manager,
    w: InhibitWhat,
    flags: ManagerIsInhibitedFlags,
    uid_to_ignore: u32,
) -> Option<Inhibited> {
    let mut inhibited: Option<Inhibited> = None;
    for (id, i) in m.inhibitors.iter() {
        if !i.started
            || !i.what.intersects(w)
            || flags.contains(ManagerIsInhibitedFlags::CHECK_DELAY)
                != (i.mode == Some(InhibitMode::Delay))
            || flags.contains(ManagerIsInhibitedFlags::IGNORE_INACTIVE)
                && !pidref_is_active_session(m, &i.pid)
            || i.mode == Some(InhibitMode::BlockWeak)
                && uid_is_valid(uid_to_ignore)
                && uid_to_ignore == i.uid
        {
            continue;
        }
        match &mut inhibited {
            None => {
                inhibited = Some(Inhibited {
                    since: i.since,
                    offending: id,
                })
            }
            Some(other) => {
                if i.since.monotonic < other.since.monotonic {
                    other.since = i.since;
                }
                if i.mode < m[other.offending].mode {
                    other.offending = id;
                }
            }
        }
    }
    inhibited
}

/// `None` for nothing at all, which is not a valid value.
pub fn inhibit_what_to_string(w: InhibitWhat) -> Option<String> {
    (!w.is_empty()).then(|| w.names().collect::<Vec<_>>().join(":"))
}

pub fn inhibit_what_from_string(s: &str) -> Result<InhibitWhat> {
    let mut what = InhibitWhat::empty();
    let mut p = Some(s);
    while let Some(word) =
        extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        what |= INHIBIT_WHAT_TABLE
            .iter()
            .find(|(_, name)| *name == word)
            .ok_or(Errno::EINVAL)?
            .0;
    }
    Ok(what)
}

pub fn inhibitor_build_json(i: &Inhibitor) -> Result<Value> {
    let context = Builder::new()
        .string("Id", i.id.as_str())
        .strv_non_empty("What", i.what.names().map(json_underscorify))
        .string_non_empty("Who", i.who.as_deref())
        .string_non_empty("Why", i.why.as_deref())
        .enumeration("Mode", i.mode.map(InhibitMode::as_str))
        .unsigned("UID", i.uid);
    let runtime = Builder::new()
        .pidref_non_null("PID", &i.pid)?
        .dual_timestamp_non_null("Since", &i.since);
    Ok(Builder::new()
        .pair("context", context)
        .pair("runtime", runtime)
        .build())
}
