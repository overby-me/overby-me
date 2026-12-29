//! `src/login/logind-session.c`: sessions.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::lstat;
use nix::unistd::unlink;
use sd_basic::audit_util::{AUDIT_SESSION_INVALID, audit_session_from_pid, audit_session_is_valid};
use sd_basic::daemon_util::{notify_push_fd, notify_remove_fd_warn};
use sd_basic::devnum_util::{format_devnum, parse_devnum};
use sd_basic::env_file::parse_env_file;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::login_util::session_id_valid;
use sd_basic::parse_util::{parse_boolean, parse_pid, safe_atou, safe_atou64};
use sd_basic::path_util::{path_is_absolute, path_startswith};
use sd_basic::pidref::{
    PidRef, pidref_acquire_pidfd_id, pidref_equal, pidref_is_set, pidref_kill, pidref_set_pid,
};
use sd_basic::process_util::pidref_is_alive;
use sd_basic::sd_messages::{SD_MESSAGE_SESSION_START, SD_MESSAGE_SESSION_STOP};
use sd_basic::serialize::deserialize_usec;
use sd_basic::string_util::one_zero;
use sd_basic::strv::strv_split;
use sd_basic::terminal_util::{chvt, get_ctty, open_terminal, vt_release, vt_restore};
use sd_basic::time::{
    DualTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec, now, timespec_load, usec_add,
};
use sd_basic::user_util::{UID_INVALID, parse_uid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_info, log_struct,
    log_warning_errno, string_table,
};
use sd_bus::bus_util::bus_name_has_owner;
use sd_bus::names::SD_BUS_ERROR_NOT_SUPPORTED;
use sd_bus::{BusResult, Error, Message};
use sd_device::DeviceEnumerator;
use sd_event::{Enabled, PRIORITY_IMPORTANT, SourceId};
use sd_varlink::json::{self, Builder, Value};

use crate::log_bus_error;
use crate::logind::{BusTrack, Manager, SeatId, SessionId, UserId, VarlinkLink};
use crate::logind_core::manager_shall_kill;
use crate::logind_dbus::{
    ScopeParameters, manager_abandon_scope, manager_job_is_active, manager_kill_unit,
    manager_send_changed, manager_start_scope, manager_stop_unit, manager_unit_is_active,
};
use crate::logind_seat::{
    seat_attach_session, seat_claim_position, seat_complete_switch, seat_evict_position,
    seat_has_vts, seat_read_active_vt, seat_save, seat_set_active, trigger_change,
};
use crate::logind_seat_dbus::seat_send_changed;
use crate::logind_session_dbus::{
    session_send_changed, session_send_create_reply_bus, session_send_signal,
};
use crate::logind_session_device::{
    SessionDevice, session_device_free, session_device_new, session_device_pause_all,
    session_device_try_pause_all,
};
use crate::logind_user::{
    user_add_to_gc_queue, user_elect_display, user_save, user_start, user_start_service_manager,
    user_update_last_session_timer,
};
use crate::logind_user_dbus::user_send_changed;
use crate::logind_varlink::session_send_create_reply_varlink;
use crate::state_file::{StateFile, make_state_directory};

const RELEASE_USEC: Usec = 20 * USEC_PER_SEC;

string_table! {
    pub enum SessionState {
        /// Its scope is being created.
        Opening = "opening",
        /// Logged in, but in the background.
        Online = "online",
        /// Logged in and in the foreground.
        Active = "active",
        /// Logged out, but the scope is still there.
        Closing = "closing",
    }
}

string_table! {
    pub enum SessionType {
        Unspecified = "unspecified",
        Tty = "tty",
        X11 = "x11",
        Wayland = "wayland",
        Mir = "mir",
        Web = "web",
    }
}

string_table! {
    pub enum SessionClass {
        User = "user",
        /// Not ordered after systemd-user-sessions.service, i.e. for root.
        UserEarly = "user-early",
        /// Half set up and without a service manager, to become a full one later.
        UserIncomplete = "user-incomplete",
        /// Without a service manager.
        UserLight = "user-light",
        UserEarlyLight = "user-early-light",
        Greeter = "greeter",
        LockScreen = "lock-screen",
        /// Cron jobs and the like, which are not interactive.
        Background = "background",
        BackgroundLight = "background-light",
        /// The service manager itself.
        Manager = "manager",
        ManagerEarly = "manager-early",
        /// Not registered with us at all.
        None = "none",
    }
}

string_table! {
    pub enum KillWhom {
        Leader = "leader",
        All = "all",
    }
}

string_table! {
    pub enum TtyValidity {
        FromPam = "from-pam",
        FromUtmp = "from-utmp",
        /// Happens with SSH sessions that share a connection.
        UtmpInconsistent = "utmp-inconsistent",
    }
}

impl SessionType {
    pub fn is_graphical(self) -> bool {
        matches!(self, Self::X11 | Self::Wayland | Self::Mir)
    }
}

impl SessionClass {
    /// May run before systemd-user-sessions.service.
    pub fn is_early(self) -> bool {
        matches!(
            self,
            Self::UserEarly | Self::UserEarlyLight | Self::ManagerEarly
        )
    }

    /// All but the manager, which has a service.
    pub fn wants_scope(self) -> bool {
        !matches!(self, Self::Manager | Self::ManagerEarly | Self::None)
    }

    pub fn wants_service_manager(self) -> bool {
        matches!(
            self,
            Self::User | Self::UserEarly | Self::Greeter | Self::LockScreen | Self::Background
        )
    }

    /// Keeps the user around.
    pub fn pins_user(self) -> bool {
        !matches!(self, Self::Manager | Self::ManagerEarly | Self::None)
    }

    /// A user session that somebody works in.
    fn is_user_session(self) -> bool {
        matches!(
            self,
            Self::User | Self::UserEarly | Self::UserLight | Self::UserEarlyLight
        )
    }

    /// Has input, and is not what is shown while nobody is there.
    pub fn can_idle(self) -> bool {
        self.is_user_session() || self == Self::Greeter
    }

    pub fn can_lock(self) -> bool {
        self.is_user_session()
    }

    /// Can be the primary session of a user.
    pub fn can_display(self) -> bool {
        self.is_user_session() || self == Self::Greeter
    }

    pub fn can_stop_on_idle(self) -> bool {
        self.is_user_session()
    }

    pub fn can_take_device(self) -> bool {
        self.is_user_session() || matches!(self, Self::Greeter | Self::LockScreen)
    }

    pub fn can_change_type(self) -> bool {
        self.is_user_session() || matches!(self, Self::Greeter | Self::LockScreen)
    }

    /// Whether others have to ask before they shut down the system.
    pub fn is_inhibitor_like(self) -> bool {
        self.is_user_session()
    }
}

pub struct Session {
    pub id: String,

    pub position: u32,
    pub type_: SessionType,
    /// What the type goes back to when nobody controls the session anymore.
    pub original_type: SessionType,
    pub class: SessionClass,

    pub state_file: String,

    pub user: Option<UserId>,

    pub timestamp: DualTimestamp,

    pub display: Option<String>,
    pub tty: Option<String>,
    pub tty_validity: Option<TtyValidity>,

    pub remote: bool,
    pub remote_user: Option<String>,
    pub remote_host: Option<String>,
    pub service: Option<String>,
    pub desktop: Option<String>,
    pub extra_device_access: Vec<String>,

    pub scope: Option<String>,
    pub scope_job: Option<String>,

    pub seat: Option<SeatId>,
    pub vtnr: u32,
    pub vtfd: Option<OwnedFd>,

    pub leader: PidRef,
    /// The service manager has a copy of the pidfd.
    pub leader_fd_saved: bool,
    /// What the state file says, to compare the pidfd with that we get back.
    pub deserialized_pid: libc::pid_t,
    pub audit_id: u32,

    pub leader_pidfd_event_source: Option<SourceId>,

    pub in_gc_queue: bool,
    pub started: bool,
    pub stopping: bool,

    pub was_active: bool,

    pub locked_hint: bool,

    pub idle_hint: bool,
    pub idle_hint_timestamp: DualTimestamp,

    /// The call that created the session, as long as it was not answered.
    pub create_message: Option<Message>,
    /// The same for the one that makes a full session of an incomplete one.
    pub upgrade_message: Option<Message>,
    pub create_link: Option<VarlinkLink>,

    /// Runs since a client released the session.
    pub timer_event_source: Option<SourceId>,

    pub controller: Option<String>,
    pub devices: IndexMap<libc::dev_t, SessionDevice>,
    pub track: Option<BusTrack>,

    pub stop_on_idle_event_source: Option<SourceId>,
}

pub fn session_new(m: &mut Manager, id: &str) -> Result<SessionId> {
    if !session_id_valid(id) {
        return Err(Errno::EINVAL);
    }
    m.sessions.insert(Session {
        id: id.into(),
        position: 0,
        type_: SessionType::Unspecified,
        original_type: SessionType::Unspecified,
        class: SessionClass::User,
        state_file: format!("/run/systemd/sessions/{id}"),
        user: None,
        timestamp: DualTimestamp::NULL,
        display: None,
        tty: None,
        tty_validity: None,
        remote: false,
        remote_user: None,
        remote_host: None,
        service: None,
        desktop: None,
        extra_device_access: Vec::new(),
        scope: None,
        scope_job: None,
        seat: None,
        vtnr: 0,
        vtfd: None,
        leader: PidRef::NULL,
        leader_fd_saved: false,
        deserialized_pid: 0,
        audit_id: AUDIT_SESSION_INVALID,
        leader_pidfd_event_source: None,
        in_gc_queue: false,
        started: false,
        stopping: false,
        was_active: false,
        locked_hint: false,
        idle_hint: false,
        idle_hint_timestamp: DualTimestamp::NULL,
        create_message: None,
        upgrade_message: None,
        create_link: None,
        timer_event_source: None,
        controller: None,
        devices: IndexMap::new(),
        track: None,
        stop_on_idle_event_source: None,
    })
}

impl Manager {
    pub fn session_uid(&self, s: SessionId) -> u32 {
        self[s].user.map_or(UID_INVALID, |u| self[u].uid)
    }

    pub fn session_user_name(&self, s: SessionId) -> &str {
        self[s].user.map_or("", |u| self[u].user_name())
    }

    fn drop_session_source(
        &mut self,
        s: SessionId,
        source: fn(&mut Session) -> &mut Option<SourceId>,
    ) {
        let mut id = source(&mut self[s]).take();
        self.daemon.event.drop_source(&mut id);
    }
}

fn session_dispatch_leader_pidfd(m: &mut Manager, s: SessionId) -> Result {
    m.drop_session_source(s, |s| &mut s.leader_pidfd_event_source);
    let _ = session_stop(m, s, false);
    session_add_to_gc_queue(m, s);
    Ok(())
}

fn session_watch_pidfd(m: &mut Manager, s: SessionId) -> Result {
    let fd = m[s].leader.fd.as_ref().ok_or(Errno::EBADF)?.as_raw_fd();
    let handler = Rc::new(move |m: &mut Manager, _, _| session_dispatch_leader_pidfd(m, s));
    let source = m.daemon.event.add_io(fd, libc::EPOLLIN as u32, handler)?;
    m[s].leader_pidfd_event_source = Some(source);
    m.daemon.event.set_priority(source, PRIORITY_IMPORTANT)?;
    m.daemon.event.set_description(source, "session-pidfd");
    Ok(())
}

fn leader_fd_name(id: &str) -> String {
    format!("session-{id}-leader-fd")
}

fn session_reset_leader(m: &mut Manager, s: SessionId, keep_fdstore: bool) {
    if !keep_fdstore {
        // Also if there is no leader, since the service manager can still have the descriptor of an earlier one.
        let _ = notify_remove_fd_warn(&leader_fd_name(&m[s].id));
        m[s].leader_fd_saved = false;
    }
    if !pidref_is_set(&m[s].leader) {
        return;
    }
    m.drop_session_source(s, |s| &mut s.leader_pidfd_event_source);

    let leader = m[s].leader.take();
    if let Some(l) = m.sessions_by_leader.get_mut(&leader.pid) {
        l.retain(|i| *i != s);
        if l.is_empty() {
            m.sessions_by_leader.remove(&leader.pid);
        }
    }
}

/// The state file stays, it is meant for the next start of the daemon.
pub fn session_free(m: &mut Manager, s: SessionId) {
    m.drop_session_source(s, |s| &mut s.stop_on_idle_event_source);
    m.session_gc_queue.retain(|i| *i != s);
    m.drop_session_source(s, |s| &mut s.timer_event_source);

    session_drop_controller(m, s);
    session_free_devices(m, s);

    if let Some(user) = m[s].user {
        m[user].sessions.retain(|i| *i != s);
        if m[user].display == Some(s) {
            m[user].display = None;
        }
        user_update_last_session_timer(m, user);
    }

    if let Some(seat) = m[s].seat {
        if m[seat].active == Some(s) {
            m[seat].active = None;
        }
        if m[seat].pending_switch == Some(s) {
            m[seat].pending_switch = None;
        }
        seat_evict_position(m, seat, s);
        m[seat].sessions.retain(|i| *i != s);
    }

    if let Some(scope) = m[s].scope.take() {
        m.session_units.shift_remove(&scope);
    }

    session_reset_leader(m, s, true);
    m.sessions.remove(s);
}

fn session_free_devices(m: &mut Manager, s: SessionId) {
    while let Some(dev) = m[s].devices.keys().next().copied() {
        session_device_free(m, s, dev);
    }
}

pub fn session_set_user(m: &mut Manager, s: SessionId, u: UserId) {
    debug_assert!(m[s].user.is_none(), "a session has one user");
    m[s].user = Some(u);
    m[u].sessions.insert(0, s);
    user_update_last_session_timer(m, u);
}

/// Returns whether it is another one than before.
pub fn session_set_leader(m: &mut Manager, s: SessionId, pidref: PidRef) -> Result<bool> {
    debug_assert!(
        pidref_is_set(&pidref) && pidref.fd.is_some(),
        "the end of the leader is noticed by its pidfd"
    );
    if pidref_equal(&m[s].leader, &pidref) {
        return Ok(false);
    }
    session_reset_leader(m, s, false);

    m[s].leader = pidref;
    session_watch_pidfd(m, s).map_err(|e| {
        log_error_errno!(e, "Failed to watch leader pidfd for session '{}'", m[s].id)
    })?;

    let pid = m[s].leader.pid;
    let others = m.sessions_by_leader.get(&pid).map_or(&[][..], |l| l);
    if others
        .iter()
        .any(|o| pidref_equal(&m[*o].leader, &m[s].leader))
    {
        return Err(Errno::EEXIST);
    }
    m.sessions_by_leader.entry(pid).or_default().push(s);

    let session = &m[s];
    if let Some(fd) = &session.leader.fd {
        match notify_push_fd(fd.as_fd(), &leader_fd_name(&session.id)) {
            Ok(_) => m[s].leader_fd_saved = true,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to push leader pidfd for session '{}', ignoring",
                    session.id
                );
            }
        }
    }
    if let Ok(id) = audit_session_from_pid(&m[s].leader) {
        m[s].audit_id = id;
    }
    Ok(true)
}

/// Has udevd set the access of the devices anew that sessions get by `extra-device-access`.
fn trigger_xaccess(extra_devices: &[String]) -> Result {
    if extra_devices.is_empty() {
        return Ok(());
    }
    let tags: Vec<String> = extra_devices
        .iter()
        .map(|d| format!("xaccess-{d}"))
        .collect();
    let mut e = DeviceEnumerator::new();
    for tag in &tags {
        e.add_match_tag(tag);
    }
    for d in e.devices() {
        if !tags.iter().any(|t| d.has_current_tag(t)) {
            continue;
        }
        // Not everything that has the tag has a device node.
        match d.devname() {
            Ok(_) => trigger_change(&d),
            Err(Errno::ENOENT) => continue,
            Err(e) => return Err(e),
        };
    }
    Ok(())
}

pub fn session_save(m: &Manager, s: SessionId) -> Result {
    let session = &m[s];
    let user = &m[session.user.ok_or(Errno::ESTALE)?];
    if !session.started {
        return Ok(());
    }
    make_state_directory("/run/systemd/sessions")?;

    let mut f = StateFile::new(&session.state_file)?;
    f.line(format_args!("UID={}", user.uid));
    f.line(format_args!("ACTIVE={}", one_zero(session_is_active(m, s))));
    f.line(format_args!(
        "IS_DISPLAY={}",
        one_zero(user.display == Some(s))
    ));
    f.line(format_args!("STATE={}", session_get_state(m, s)));
    f.line(format_args!("REMOTE={}", one_zero(session.remote)));
    f.line(format_args!(
        "LEADER_FD_SAVED={}",
        one_zero(session.leader_fd_saved)
    ));

    f.assignment("USER=", Some(user.user_name()));
    f.line(format_args!("TYPE={}", session.type_));
    f.line(format_args!("ORIGINAL_TYPE={}", session.original_type));
    f.line(format_args!("CLASS={}", session.class));

    f.assignment("SCOPE=", session.scope.as_deref());
    f.assignment("SCOPE_JOB=", session.scope_job.as_deref());
    f.assignment("SEAT=", session.seat.map(|seat| m[seat].id.as_str()));
    f.assignment("TTY=", session.tty.as_deref());
    if let Some(v) = session.tty_validity {
        f.line(format_args!("TTY_VALIDITY={v}"));
    }
    f.assignment("DISPLAY=", session.display.as_deref());
    f.assignment("REMOTE_HOST=", session.remote_host.as_deref());
    f.assignment("REMOTE_USER=", session.remote_user.as_deref());
    f.assignment("SERVICE=", session.service.as_deref());
    f.assignment("DESKTOP=", session.desktop.as_deref());

    if let Some(seat) = session.seat {
        if !seat_has_vts(m, seat) {
            f.line(format_args!("POSITION={}", session.position));
        } else if session.vtnr > 0 {
            f.line(format_args!("VTNR={}", session.vtnr));
        }
    }

    if pidref_is_set(&session.leader) {
        f.line(format_args!("LEADER={}", session.leader.pid));
        let _ = pidref_acquire_pidfd_id(&session.leader);
        if session.leader.fd_id.get() != 0 {
            f.line(format_args!(
                "LEADER_PIDFDID={}",
                session.leader.fd_id.get()
            ));
        }
    }
    if audit_session_is_valid(session.audit_id) {
        f.line(format_args!("AUDIT={}", session.audit_id));
    }
    if session.timestamp.is_set() {
        f.line(format_args!("REALTIME={}", session.timestamp.realtime));
        f.line(format_args!("MONOTONIC={}", session.timestamp.monotonic));
    }

    if session.controller.is_some() {
        f.assignment("CONTROLLER=", session.controller.as_deref());
        if !session.devices.is_empty() {
            let devices: String = session
                .devices
                .keys()
                .map(|dev| format_devnum(*dev) + " ")
                .collect();
            f.line(format_args!("DEVICES={devices}"));
        }
    }
    if !session.extra_device_access.is_empty() {
        f.line(format_args!(
            "EXTRA_DEVICE_ACCESS={}",
            session.extra_device_access.join(" ")
        ));
    }
    f.finish()
}

fn session_load_devices(m: &mut Manager, s: SessionId, devices: Option<&str>) {
    let mut r = Ok(());
    let mut p = devices;
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => break,
            Err(e) => {
                r = r.and(Err(e));
                break;
            }
        };
        // The descriptors follow later, the service manager has them.
        r = r.and(parse_devnum(&word).and_then(|dev| session_device_new(m, s, dev, false)));
    }
    if let Err(e) = r {
        log_error_errno!(
            e,
            "Failed to load some session devices for session '{}'",
            m[s].id
        );
    }
}

fn session_load_leader(m: &mut Manager, s: SessionId, pidfdid: u64) -> Result {
    let session = &m[s];
    if pidfdid == 0 && session.leader_fd_saved {
        // The PID alone could be anybody's by now. The service manager has the pidfd, which is dealt with later.
        return Ok(());
    }

    let id = &session.id;
    let pidref = pidref_set_pid(session.deserialized_pid).map_err(|e| match e {
        Errno::ESRCH => sd_basic::log_full_errno_field!(
            sd_basic::log::LOG_WARNING,
            e,
            "Leader of session '{id}' is gone while deserializing."
        ),
        _ => log_error_errno!(e, "Failed to deserialize leader PID for session '{id}'"),
    })?;
    if pidref.fd.is_none() {
        log_error!(
            "Failed to acquire pidfd for session leader '{}', refusing.",
            pidref.pid
        );
        return Err(Errno::ENOTRECOVERABLE);
    }
    if pidfdid > 0 {
        pidref_acquire_pidfd_id(&pidref).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to acquire pidfd id of deserialized leader '{}'",
                pidref.pid
            )
        })?;
        if pidref.fd_id.get() != pidfdid {
            sd_basic::log_warning!(
                "Deserialized pidfd id for process {} ({pidfdid}) doesn't match the current one ({}). \
                 PID recycled while deserializing?",
                pidref.pid,
                pidref.fd_id.get()
            );
            return Err(Errno::ESRCH);
        }
    }
    session_set_leader(m, s, pidref)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to set leader PID for session '{}'", m[s].id))
}

#[expect(
    clippy::too_many_lines,
    reason = "one field of the file after the other, as in the function of the same name in C"
)]
pub fn session_load(m: &mut Manager, s: SessionId) -> Result {
    let state_file = m[s].state_file.clone();
    let [
        remote,
        extra_device_access,
        scope,
        scope_job,
        fifo_path,
        seat,
        tty,
        tty_validity,
        display,
        remote_host,
        remote_user,
        service,
        desktop,
        vtnr,
        state,
        position,
        leader_pid,
        leader_fd_saved,
        leader_pidfdid,
        type_,
        original_type,
        class,
        uid,
        realtime,
        monotonic,
        controller,
        active,
        devices,
        is_display,
    ] = parse_env_file(
        &state_file,
        [
            "REMOTE",
            "EXTRA_DEVICE_ACCESS",
            "SCOPE",
            "SCOPE_JOB",
            "FIFO",
            "SEAT",
            "TTY",
            "TTY_VALIDITY",
            "DISPLAY",
            "REMOTE_HOST",
            "REMOTE_USER",
            "SERVICE",
            "DESKTOP",
            "VTNR",
            "STATE",
            "POSITION",
            "LEADER",
            "LEADER_FD_SAVED",
            "LEADER_PIDFDID",
            "TYPE",
            "ORIGINAL_TYPE",
            "CLASS",
            "UID",
            "REALTIME",
            "MONOTONIC",
            "CONTROLLER",
            "ACTIVE",
            "DEVICES",
            "IS_DISPLAY",
        ],
    )
    .map_err(|e| log_error_errno!(e, "Failed to read {state_file}"))?;

    let id = m[s].id.clone();
    {
        let session = &mut m[s];
        for (field, value) in [
            (&mut session.scope, scope),
            (&mut session.scope_job, scope_job),
            (&mut session.tty, tty),
            (&mut session.display, display),
            (&mut session.remote_host, remote_host),
            (&mut session.remote_user, remote_user),
            (&mut session.service, service),
            (&mut session.desktop, desktop),
        ] {
            if value.is_some() {
                *field = value;
            }
        }
    }

    if m[s].user.is_none() {
        let Some(uid) = uid else {
            log_error!("UID not specified for session {id}");
            return Err(Errno::ENOENT);
        };
        let u = parse_uid(&uid).inspect_err(|_| {
            log_error!("Failed to parse UID value {uid} for session {id}.");
        })?;
        let Some(user) = m.users.find(&u) else {
            log_error!("User of session {id} not known.");
            return Err(Errno::ENOENT);
        };
        session_set_user(m, s, user);
    }

    let boolean = |v: &Option<String>| v.as_deref().and_then(|v| parse_boolean(v).ok());
    if let Some(b) = boolean(&remote) {
        m[s].remote = b;
    }
    if let Some(l) = extra_device_access {
        m[s].extra_device_access = strv_split(&l, None);
    }
    if let Some(vtnr) = vtnr.as_deref().and_then(|v| safe_atou(v).ok()) {
        m[s].vtnr = vtnr;
    }

    if let Some(seat) = seat
        && m[s].seat.is_none()
    {
        let r = m
            .seats
            .find(&seat)
            .ok_or(Errno::ENOENT)
            .and_then(|o| seat_attach_session(m, o, s));
        if r.is_err() {
            log_error!("Cannot attach session {id} to seat {seat}");
        }
    }
    if !m[s].seat.is_some_and(|seat| seat_has_vts(m, seat)) {
        m[s].vtnr = 0;
    }
    if let Some(position) = position
        && let Some(seat) = m[s].seat
    {
        seat_claim_position(m, seat, s, safe_atou(&position).unwrap_or(0));
    }

    if let Some(v) = tty_validity {
        match TtyValidity::from_string(&v) {
            Some(v) => m[s].tty_validity = Some(v),
            None => log_debug!("Failed to parse TTY validity: {v}"),
        }
    }
    if let Some(t) = type_.as_deref().and_then(SessionType::from_string) {
        m[s].type_ = t;
    }
    match original_type {
        // Before v246 it was not saved.
        None => m[s].original_type = m[s].type_,
        Some(ot) => {
            if let Some(ot) = SessionType::from_string(&ot) {
                m[s].original_type = ot;
            }
        }
    }
    if let Some(c) = class.as_deref().and_then(SessionClass::from_string) {
        m[s].class = c;
    }
    if state.as_deref() == Some("closing") {
        m[s].stopping = true;
    }
    // How the end of a session was found out before v258.
    if let Some(fifo_path) = fifo_path {
        let _ = unlink(fifo_path.as_str());
    }
    if let Some(usec) = realtime.as_deref().and_then(|v| deserialize_usec(v).ok()) {
        m[s].timestamp.realtime = usec;
    }
    if let Some(usec) = monotonic.as_deref().and_then(|v| deserialize_usec(v).ok()) {
        m[s].timestamp.monotonic = usec;
    }
    if let Some(b) = boolean(&active) {
        m[s].was_active = b;
    }

    // This is with the session because users are loaded first, when there are no sessions yet.
    if let Some(is_display) = is_display {
        match parse_boolean(&is_display) {
            Err(e) => drop(log_warning_errno!(
                e,
                "Failed to parse IS_DISPLAY session property"
            )),
            Ok(false) => (),
            Ok(true) => {
                if let Some(user) = m[s].user {
                    m[user].display = Some(s);
                }
            }
        }
    }

    if let Some(controller) = controller {
        if m.bus()
            .is_ok_and(|bus| bus_name_has_owner(&bus, &controller) == Ok(true))
        {
            let _ = session_set_controller(m, s, &controller, false, false);
            session_load_devices(m, s, devices.as_deref());
        } else {
            session_restore_vt(m, s);
        }
    }

    if let Some(leader_pid) = leader_pid {
        m[s].deserialized_pid = parse_pid(&leader_pid)
            .map_err(|e| log_error_errno!(e, "Failed to parse LEADER={leader_pid}"))?;
        if let Some(v) = leader_fd_saved {
            m[s].leader_fd_saved = parse_boolean(&v)
                .map_err(|e| log_error_errno!(e, "Failed to parse LEADER_FD_SAVED={v}"))?;
        }
        let pidfdid = match leader_pidfdid {
            Some(v) => safe_atou64(&v)
                .map_err(|e| log_error_errno!(e, "Failed to parse LEADER_PIDFDID={v}"))?,
            None => 0,
        };
        session_load_leader(m, s, pidfdid)?;
    }
    Ok(())
}

pub fn session_activate(m: &mut Manager, s: SessionId) -> Result {
    let seat = m[s].seat.ok_or(Errno::EOPNOTSUPP)?;
    if m[seat].active == Some(s) {
        return Ok(());
    }

    // Where there are terminals the kernel does the switch, and tells us.
    if seat_has_vts(m, seat) {
        return match m[s].vtnr {
            0 => Err(Errno::EOPNOTSUPP),
            vtnr => chvt(vtnr as i32),
        };
    }

    // Elsewhere the controllers have to agree that their devices are paused, and the last one that does completes the
    // switch.
    m[seat].pending_switch = Some(s);
    if session_device_try_pause_all(m, s) == 0 {
        seat_complete_switch(m, seat);
    }
    Ok(())
}

fn session_start_scope(m: &mut Manager, s: SessionId, properties: Option<&Message>) -> BusResult {
    let session = &m[s];
    if !session.class.wants_scope() {
        return Ok(());
    }
    if session.scope.is_none() {
        let user = &m[session.user.ok_or(Errno::ESTALE)?];
        let scope = format!("session-{}.scope", session.id);
        let description = format!("Session {} of User {}", session.id, user.user_name());
        let wants = session
            .class
            .wants_service_manager()
            .then_some(user.service_manager_unit.as_str());
        // Root has to be able to log in whatever goes wrong during the boot, all others wait for the barrier.
        let barrier = (!session.class.is_early()).then_some("systemd-user-sessions.service");

        let r = manager_start_scope(
            m,
            &scope,
            &session.leader,
            true,
            &ScopeParameters {
                slice: Some(&user.slice),
                description: Some(&description),
                requires: &[&user.runtime_dir_unit],
                wants: wants.as_slice(),
                extra_after: &[Some("systemd-logind.service"), barrier]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
                requires_mounts_for: Some(user.user_record.home_directory()),
                more_properties: properties,
            },
        );
        match r {
            Ok(job) => m[s].scope_job = Some(job),
            Err(e) => {
                m[s].scope_job = None;
                log_bus_error!(LOG_ERR, e, "Failed to start session scope {scope}");
                return Err(e);
            }
        }
        m[s].scope = Some(scope);
    }
    if let Some(scope) = m[s].scope.clone() {
        m.session_units.entry(scope).or_insert(s);
    }
    Ok(())
}

fn session_dispatch_stop_on_idle(m: &mut Manager, s: SessionId, source: SourceId) -> Result {
    if m[s].stopping {
        return Ok(());
    }
    let (idle, ts) = session_get_idle_hint(m, s);
    if idle {
        log_info!(
            "Session \"{}\" of user \"{}\" is idle, stopping.",
            m[s].id,
            m.session_user_name(s)
        );
        return session_stop(m, s, true);
    }

    let since = if ts.is_set() {
        ts.monotonic
    } else {
        now(libc::CLOCK_MONOTONIC)
    };
    let next = usec_add(since, m.stop_idle_session_usec);
    m.daemon.event.set_time(source, next).map_err(|e| {
        log_error_errno!(e, "Failed to configure stop on idle session event source")
    })?;
    m.daemon
        .event
        .set_enabled(source, Enabled::OneShot)
        .map_err(|e| log_error_errno!(e, "Failed to enable stop on idle session event source"))
}

fn session_setup_stop_on_idle_timer(m: &mut Manager, s: SessionId) -> Result {
    let usec = m.stop_idle_session_usec;
    if usec == USEC_INFINITY || !m[s].class.can_stop_on_idle() {
        return Ok(());
    }
    let handler =
        Rc::new(move |m: &mut Manager, source, _| session_dispatch_stop_on_idle(m, s, source));
    let source = m
        .daemon
        .event
        .add_time_relative(libc::CLOCK_MONOTONIC, usec, 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add stop on idle session event source"))?;
    m[s].stop_on_idle_event_source = Some(source);
    Ok(())
}

fn session_log_level(session: &Session) -> i32 {
    if session.class == SessionClass::Background {
        LOG_DEBUG
    } else {
        LOG_INFO
    }
}

pub fn session_start(m: &mut Manager, s: SessionId, properties: Option<&Message>) -> BusResult {
    let user = m[s].user.ok_or(Errno::ESTALE)?;
    if m[s].stopping {
        return Err(Errno::EINVAL.into());
    }
    if m[s].started {
        return Ok(());
    }

    user_start(m, user)?;
    session_start_scope(m, s, properties)?;
    session_setup_stop_on_idle_timer(m, s)?;

    let (session, user_name) = (&m[s], m.session_user_name(s));
    log_struct!(
        session_log_level(session),
        [
            "MESSAGE_ID" => SD_MESSAGE_SESSION_START,
            "SESSION_ID" => session.id,
            "USER_ID" => user_name,
            "LEADER" => session.leader.pid,
            "CLASS" => session.class,
            "TYPE" => session.type_,
        ],
        "New session '{}' of user '{user_name}' with class '{}' and type '{}'.",
        session.id,
        session.class,
        session.type_
    );

    if !m[s].timestamp.is_set() {
        m[s].timestamp = DualTimestamp::now();
    }

    // Before the active terminal is looked at, since devices are only resumed for sessions that are started.
    m[s].started = true;

    let seat = m[s].seat;
    if let Some(seat) = seat {
        let _ = seat_read_active_vt(m, seat);
    }
    user_elect_display(m, user);

    let _ = session_save(m, s);
    let _ = user_save(m, user);
    if let Some(seat) = seat {
        let _ = seat_save(m, seat);
    }
    let _ = trigger_xaccess(&m[s].extra_device_access);

    let _ = session_send_signal(m, s, true);
    user_send_changed(m, user, &["Display"]);
    if let Some(seat) = seat
        && m[seat].active == Some(s)
    {
        seat_send_changed(m, seat, &["ActiveSession"]);
    }
    Ok(())
}

fn session_stop_scope(m: &mut Manager, s: SessionId, force: bool) -> Result {
    let Some(scope) = m[s].scope.clone() else {
        return Ok(());
    };
    let user = m[s].user.ok_or(Errno::ESTALE)?;

    // This tells the service manager that whatever is left was left over, it logs when it kills that.
    if let Err(e) = manager_abandon_scope(m, &scope) {
        log_bus_error!(LOG_WARNING, e, "Failed to abandon session scope, ignoring");
    }
    m[s].scope_job = None;

    let kill = m[user]
        .user_record
        .kill_processes
        .unwrap_or_else(|| manager_shall_kill(m, m[user].user_name()));
    if force || kill {
        match manager_stop_unit(m, &scope, if force { "replace" } else { "fail" }) {
            Ok(job) => m[s].scope_job = job,
            Err(e) if force => {
                return Err(log_bus_error!(LOG_ERR, e, "Failed to stop session scope"));
            }
            Err(e) => drop(log_bus_error!(
                LOG_WARNING,
                e,
                "Failed to stop session scope, ignoring"
            )),
        }
        return Ok(());
    }

    // The session may stay in this state for as long as it likes, so this is not the same as its removal.
    let session = &m[s];
    log_struct!(
        session_log_level(session),
        ["SESSION_ID" => session.id, "USER_ID" => m[user].user_name(), "LEADER" => session.leader.pid],
        "Session {} logged out. Waiting for processes to exit.",
        session.id
    );
    Ok(())
}

/// The begin of the end: with `force` because somebody asked for it, without because the leader or the scope is gone or
/// the session was released.
pub fn session_stop(m: &mut Manager, s: SessionId, force: bool) -> Result {
    let user = m[s].user.ok_or(Errno::ESTALE)?;
    if !m[s].started || m[s].stopping {
        return Ok(());
    }
    m.drop_session_source(s, |s| &mut s.timer_event_source);

    if let Some(seat) = m[s].seat {
        seat_evict_position(m, seat, s);
    }
    let r = session_stop_scope(m, s, force);
    m[s].stopping = true;

    user_elect_display(m, user);
    let _ = session_save(m, s);
    let _ = user_save(m, user);
    let _ = trigger_xaccess(&m[s].extra_device_access);
    r
}

pub fn session_finalize(m: &mut Manager, s: SessionId) -> Result {
    let user = m[s].user.ok_or(Errno::ESTALE)?;
    let session = &m[s];
    if session.started {
        log_struct!(
            session_log_level(session),
            [
                "MESSAGE_ID" => SD_MESSAGE_SESSION_STOP,
                "SESSION_ID" => session.id,
                "USER_ID" => m[user].user_name(),
                "LEADER" => session.leader.pid,
            ],
            "Removed session {}.",
            session.id
        );
    }
    m.drop_session_source(s, |s| &mut s.timer_event_source);

    let seat = m[s].seat;
    if let Some(seat) = seat {
        seat_evict_position(m, seat, s);
    }
    session_free_devices(m, s);

    let _ = unlink(m[s].state_file.as_str());
    session_add_to_gc_queue(m, s);
    user_add_to_gc_queue(m, user);

    if m[s].started {
        let _ = session_send_signal(m, s, false);
        m[s].started = false;
    }

    if let Some(seat) = seat {
        if m[seat].active == Some(s) {
            let _ = seat_set_active(m, seat, None);
        }
        let _ = seat_save(m, seat);
    }

    session_reset_leader(m, s, false);

    let _ = user_save(m, user);
    user_send_changed(m, user, &["Display"]);
    Ok(())
}

/// If the session does not end by itself within a while it is stopped.
pub fn session_release(m: &mut Manager, s: SessionId) -> Result {
    if !m[s].started || m[s].stopping || m[s].timer_event_source.is_some() {
        return Ok(());
    }
    let handler = Rc::new(move |m: &mut Manager, _, _| {
        let _ = session_stop(m, s, false);
        Ok(())
    });
    let source =
        m.daemon
            .event
            .add_time_relative(libc::CLOCK_MONOTONIC, RELEASE_USEC, 0, handler)?;
    m[s].timer_event_source = Some(source);
    Ok(())
}

pub fn session_is_active(m: &Manager, s: SessionId) -> bool {
    m[s].seat.is_none_or(|seat| m[seat].active == Some(s))
}

fn get_tty_atime(tty: &str) -> Result<Usec> {
    let st = if !path_is_absolute(tty) {
        lstat(format!("/dev/{tty}").as_str())?
    } else if path_startswith(tty, "/dev/").is_some() {
        lstat(tty)?
    } else {
        return Err(Errno::ENOENT);
    };
    Ok(timespec_load(&libc::timespec {
        tv_sec: st.st_atime,
        tv_nsec: st.st_atime_nsec,
    }))
}

pub fn session_get_idle_hint(m: &Manager, s: SessionId) -> (bool, DualTimestamp) {
    let session = &m[s];
    if !session.class.can_idle() {
        return (false, DualTimestamp::NULL);
    }
    // These say so themselves.
    if session.type_.is_graphical() {
        return (session.idle_hint, session.idle_hint_timestamp);
    }

    let mut atime = None;
    if session.type_ == SessionType::Tty {
        atime = session
            .tty
            .as_deref()
            .and_then(|tty| get_tty_atime(tty).ok());
        if atime.is_none() && pidref_is_set(&session.leader) {
            atime = get_ctty(session.leader.pid)
                .and_then(|(_, tty)| get_tty_atime(&tty))
                .ok();
        }
    }
    let Some(atime) = atime else {
        return (false, DualTimestamp::NULL);
    };

    let ts = DualTimestamp::from_realtime(atime);
    let limits = [
        (m.idle_action_usec, 0),
        (m.stop_idle_session_usec, USEC_INFINITY),
    ];
    let dtime = limits
        .into_iter()
        .filter(|(usec, unset)| usec != unset)
        .map(|(usec, _)| usec)
        .min();
    (
        dtime.is_some_and(|dtime| usec_add(atime, dtime) <= now(libc::CLOCK_REALTIME)),
        ts,
    )
}

/// Returns whether that is a change. ENOTTY if the session has nothing to say about it.
pub fn session_set_idle_hint(m: &mut Manager, s: SessionId, b: bool) -> Result<bool> {
    if !m[s].class.can_idle() || !m[s].type_.is_graphical() {
        return Err(Errno::ENOTTY);
    }
    if m[s].idle_hint == b {
        return Ok(false);
    }
    m[s].idle_hint = b;
    m[s].idle_hint_timestamp = DualTimestamp::now();

    let properties = &["IdleHint", "IdleSinceHint", "IdleSinceHintMonotonic"];
    session_send_changed(m, s, properties);
    if let Some(seat) = m[s].seat {
        seat_send_changed(m, seat, properties);
    }
    if let Some(user) = m[s].user {
        user_send_changed(m, user, properties);
    }
    manager_send_changed(m, properties);
    Ok(true)
}

pub fn session_set_locked_hint(m: &mut Manager, s: SessionId, b: bool) -> Result<bool> {
    if !m[s].class.can_lock() {
        return Err(Errno::ENOTTY);
    }
    if m[s].locked_hint == b {
        return Ok(false);
    }
    m[s].locked_hint = b;
    let _ = session_save(m, s);
    session_send_changed(m, s, &["LockedHint"]);
    Ok(true)
}

pub fn session_set_type(m: &mut Manager, s: SessionId, t: SessionType) {
    if m[s].type_ != t {
        m[s].type_ = t;
        let _ = session_save(m, s);
        session_send_changed(m, s, &["Type"]);
    }
}

pub fn session_set_class(m: &mut Manager, s: SessionId, c: SessionClass) {
    if m[s].class == c {
        return;
    }
    m[s].class = c;
    let _ = session_save(m, s);
    session_send_changed(m, s, &["Class"]);

    // Which can mean that the service manager of the user is needed now.
    if let Some(user) = m[s].user {
        let _ = user_start_service_manager(m, user);
    }
}

pub fn session_set_display(m: &mut Manager, s: SessionId, display: &str) {
    if m[s].display.as_deref() != Some(display) {
        m[s].display = Some(display.into());
        let _ = session_save(m, s);
        session_send_changed(m, s, &["Display"]);
    }
}

pub fn session_set_tty(m: &mut Manager, s: SessionId, tty: &str) {
    if m[s].tty.as_deref() != Some(tty) {
        m[s].tty = Some(tty.into());
        let _ = session_save(m, s);
        session_send_changed(m, s, &["TTY"]);
    }
}

pub fn session_may_gc(m: &Manager, s: SessionId, drop_not_started: bool) -> bool {
    let session = &m[s];
    if drop_not_started && !session.started || session.user.is_none() {
        return true;
    }

    match pidref_is_alive(&session.leader) {
        // There is no leader, probably since it ended before we got its pidfd back.
        Err(Errno::ESRCH) => return true,
        Err(e) => {
            log_debug_errno!(
                e,
                "Unable to determine if leader PID {} is still alive, assuming not",
                session.leader.pid
            );
        }
        Ok(true) => return false,
        Ok(false) => (),
    }

    if let Some(job) = &session.scope_job
        && manager_job_is_active(m, job).unwrap_or_else(|e| {
            log_bus_error!(
                LOG_DEBUG,
                e,
                "Failed to determine whether job '{job}' is pending, ignoring"
            );
            true
        })
    {
        return false;
    }
    if let Some(scope) = &session.scope
        && manager_unit_is_active(m, scope).unwrap_or_else(|e| {
            log_bus_error!(
                LOG_DEBUG,
                e,
                "Failed to determine whether unit '{scope}' is active, ignoring"
            );
            true
        })
    {
        return false;
    }
    true
}

pub fn session_add_to_gc_queue(m: &mut Manager, s: SessionId) {
    if !m[s].in_gc_queue {
        m.session_gc_queue.push(s);
        m[s].in_gc_queue = true;
    }
}

pub fn session_get_state(m: &Manager, s: SessionId) -> SessionState {
    let session = &m[s];
    if session.stopping || session.timer_event_source.is_some() {
        SessionState::Closing
    } else if session.scope_job.is_some() || !pidref_is_set(&session.leader) {
        SessionState::Opening
    } else if session_is_active(m, s) {
        SessionState::Active
    } else {
        SessionState::Online
    }
}

pub fn session_kill(m: &Manager, s: SessionId, whom: KillWhom, signo: i32) -> BusResult {
    let session = &m[s];
    match whom {
        KillWhom::All => {
            if !session.class.wants_scope() {
                let message = format!("Session '{}' has no associated scope", session.id);
                return Err(Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message));
            }
            let Some(scope) = &session.scope else {
                return Err(Error::from_errno(
                    Errno::ESRCH,
                    format!("Scope for session '{}' not active", session.id),
                ));
            };
            manager_kill_unit(m, scope, KillWhom::All, signo)
        }
        KillWhom::Leader => Ok(pidref_kill(&session.leader, signo)?),
    }
}

/// Afterwards there is `vtfd`, a new one if `reopen` is set.
fn session_open_vt(m: &mut Manager, s: SessionId, reopen: bool) -> Result {
    let vtnr = m[s].vtnr;
    if vtnr < 1 {
        return Err(Errno::ENODEV);
    }
    if !reopen && m[s].vtfd.is_some() {
        return Ok(());
    }
    let path = format!("/dev/tty{vtnr}");
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = open_terminal(&path, flags)
        .map_err(|e| log_error_errno!(e, "Cannot open VT {path} of session {}", m[s].id))?;
    m[s].vtfd = Some(fd);
    Ok(())
}

#[repr(C)]
struct VtMode {
    mode: i8,
    waitv: i8,
    relsig: i16,
    acqsig: i16,
    frsig: i16,
}

const K_OFF: i32 = 4;
const KD_GRAPHICS: i32 = 1;
const VT_PROCESS: i8 = 1;

nix::ioctl_write_int_bad!(kdskbmode, 0x4b45);
nix::ioctl_write_int_bad!(kdsetmode, 0x4b3a);
nix::ioctl_write_ptr_bad!(vt_setmode, 0x5602, VtMode);

/// Mutes the terminal, for a session that draws on the screen itself.
fn session_prepare_vt(m: &mut Manager, s: SessionId) -> Result {
    let vtnr = m[s].vtnr;
    if vtnr < 1 {
        return Ok(());
    }
    session_open_vt(m, s, false)?;
    let uid = m.session_uid(s);
    let Some(vt) = &m[s].vtfd else { return Ok(()) };

    let fd = vt.as_raw_fd();
    let r = nix::unistd::fchown(vt, Some(uid.into()), None)
        .map_err(|e| log_error_errno!(e, "Cannot change owner of /dev/tty{vtnr}"))
        .and_then(|()| {
            // SAFETY: the argument is a number.
            unsafe { kdskbmode(fd, K_OFF) }
                .map_err(|e| log_error_errno!(e, "Cannot set K_OFF on /dev/tty{vtnr}"))
        })
        .and_then(|_| {
            // SAFETY: the argument is a number.
            unsafe { kdsetmode(fd, KD_GRAPHICS) }
                .map_err(|e| log_error_errno!(e, "Cannot set KD_GRAPHICS on /dev/tty{vtnr}"))
        })
        .and_then(|_| {
            // The kernel does not switch away from a terminal in graphics mode by itself, so we have it ask us, and
            // always agree.
            let mode = VtMode {
                mode: VT_PROCESS,
                waitv: 0,
                relsig: libc::SIGRTMIN() as i16,
                acqsig: libc::SIGRTMIN() as i16 + 1,
                frsig: 0,
            };
            // SAFETY: the kernel reads the structure.
            unsafe { vt_setmode(fd, &raw const mode) }
                .map_err(|e| log_error_errno!(e, "Cannot set VT_PROCESS on /dev/tty{vtnr}"))
        });
    if r.is_err() {
        session_restore_vt(m, s);
    }
    r.map(drop)
}

/// Repeats `f` with a new descriptor if the old one was hung up, which happens when the controlling process ends. The
/// old one stays open until then, for nobody else to get the terminal.
fn session_with_vt(m: &mut Manager, s: SessionId, f: impl Fn(&OwnedFd) -> Result) -> Result {
    let r = m[s].vtfd.as_ref().map_or(Ok(()), &f);
    if r == Err(Errno::EIO) && session_open_vt(m, s, true).is_ok() {
        return m[s].vtfd.as_ref().map_or(Ok(()), f);
    }
    r
}

fn session_restore_vt(m: &mut Manager, s: SessionId) {
    if m[s].vtfd.is_none() {
        return;
    }
    if let Err(e) = session_with_vt(m, s, |fd| vt_restore(fd.as_fd())) {
        log_warning_errno!(e, "Failed to restore VT, ignoring");
    }
    m[s].vtfd = None;
}

/// The kernel wants to switch to another terminal. The devices have to be paused before it does, since the session there
/// may be one that does not know about us and uses them right away.
pub fn session_leave_vt(m: &mut Manager, s: SessionId) {
    if m[s].vtfd.is_none() {
        return;
    }
    session_device_pause_all(m, s);
    if let Err(e) = session_with_vt(m, s, |fd| vt_release(fd.as_fd(), false)) {
        log_debug_errno!(e, "Cannot release VT of session {}", m[s].id);
    }
}

pub fn session_is_controller(m: &Manager, s: SessionId, sender: Option<&str>) -> bool {
    m[s].controller.as_deref() == sender
}

fn session_release_controller(m: &mut Manager, s: SessionId, notify: bool) {
    if m[s].controller.is_none() {
        return;
    }
    // Without a controller nobody is told, for one that is gone that would be pointless.
    if !notify {
        m[s].controller = None;
    }
    session_free_devices(m, s);
    m[s].controller = None;
    m[s].track = None;
}

pub fn session_set_controller(
    m: &mut Manager,
    s: SessionId,
    sender: &str,
    force: bool,
    prepare: bool,
) -> Result {
    if session_is_controller(m, s, Some(sender)) {
        return Ok(());
    }
    if m[s].controller.is_some() && !force {
        return Err(Errno::EBUSY);
    }

    m[s].track = None;
    let bus = m.bus()?;
    let handler = Rc::new(move |m: &mut Manager, _: &BusTrack| session_drop_controller(m, s));
    let track = BusTrack::new(m, &bus, Some(handler))?;
    m[s].track = Some(track.clone());
    track.add_name(m, sender)?;

    // Not when the daemon was restarted, the controller will have changed the mode of the terminal since.
    if prepare && let Err(e) = session_prepare_vt(m, s) {
        m[s].track = None;
        return Err(e);
    }

    session_release_controller(m, s, true);
    m[s].track = Some(track);
    m[s].controller = Some(sender.into());
    let _ = session_save(m, s);
    Ok(())
}

pub fn session_drop_controller(m: &mut Manager, s: SessionId) {
    if m[s].controller.is_none() {
        return;
    }
    m[s].track = None;
    session_set_type(m, s, m[s].original_type);
    session_release_controller(m, s, false);
    let _ = session_save(m, s);
    session_restore_vt(m, s);
}

/// Whether the start of the session, or of what it needs, is not done yet.
pub fn session_job_pending(m: &Manager, s: SessionId) -> bool {
    let session = &m[s];
    session.scope_job.is_some()
        || session.user.is_some_and(|u| {
            m[u].runtime_dir_job.is_some()
                || session.class.wants_service_manager() && m[u].service_manager_job.is_some()
        })
}

/// Errors are sent at once, anything else only when all jobs are done.
pub fn session_send_create_reply(m: &mut Manager, s: SessionId, error: Option<&Error>) -> Result {
    if error.is_none() && session_job_pending(m, s) {
        return Ok(());
    }
    let r = session_send_create_reply_bus(m, s, error);
    r.and(session_send_create_reply_varlink(m, s, error))
}

pub fn session_is_self(name: &str) -> bool {
    matches!(name, "" | "self")
}

pub fn session_is_auto(name: &str) -> bool {
    name == "auto"
}

pub fn session_build_json(m: &Manager, s: SessionId) -> Result<Value> {
    let session = &m[s];
    let (idle, idle_ts) = session_get_idle_hint(m, s);

    let context = Builder::new()
        .unsigned("UID", m.session_uid(s))
        .pidref_non_null("PID", &session.leader)?
        .enumeration("Type", session.type_.as_str())
        .enumeration("Class", session.class.as_str())
        .string_non_empty("Service", session.service.as_deref())
        .string_non_empty("Desktop", session.desktop.as_deref())
        .string_non_empty("Seat", session.seat.map(|seat| m[seat].id.as_str()))
        .unsigned_non_zero("VTNr", session.vtnr)
        .string_non_empty("TTY", session.tty.as_deref())
        .string_non_empty("Display", session.display.as_deref())
        .boolean("Remote", session.remote)
        .string_non_empty("RemoteHost", session.remote_host.as_deref())
        .string_non_empty("RemoteUser", session.remote_user.as_deref())
        .strv_non_empty("ExtraDeviceAccess", &session.extra_device_access);
    let runtime = Builder::new()
        .string("Id", session.id.as_str())
        .string_non_empty("Scope", session.scope.as_deref())
        .pair_condition(
            audit_session_is_valid(session.audit_id),
            "Audit",
            session.audit_id,
        )
        .dual_timestamp_non_null("Timestamp", &session.timestamp)
        .enumeration("State", session_get_state(m, s).as_str())
        .boolean("Active", session_is_active(m, s))
        .boolean("IdleHint", idle)
        .pair_condition(idle, "IdleSinceHint", json::dual_timestamp(&idle_ts))
        .boolean("LockedHint", session.locked_hint)
        .boolean("CanIdle", session.class.can_idle())
        .boolean("CanLock", session.class.can_lock());
    Ok(Builder::new()
        .pair("context", context)
        .pair("runtime", runtime)
        .build())
}
