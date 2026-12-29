//! `src/login/logind-user.c`: users that are logged in, or stay around.

use std::rc::Rc;

use nix::unistd::{AccessFlags, access, unlink};
use sd_basic::clean_ipc::clean_ipc_by_uid;
use sd_basic::conf_parser::ParseContext;
use sd_basic::efi_loader::efi_measured_os;
use sd_basic::env_file::parse_env_file;
use sd_basic::escape::cescape;
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::memory_util::page_size;
use sd_basic::parse_util::{parse_boolean, parse_size};
use sd_basic::percent_util::parse_permyriad;
use sd_basic::serialize::deserialize_usec;
use sd_basic::special::SPECIAL_USER_SLICE;
use sd_basic::string_util::yes_no;
use sd_basic::time::{
    DualTimestamp, USEC_INFINITY, USEC_PER_MSEC, format_timespan, now, timestamp_is_set, usec_add,
};
use sd_basic::uid_classification::uid_is_system;
use sd_basic::unit_name::{slice_build_subslice, unit_name_build};
use sd_basic::user_util::uid_is_valid;
use sd_basic::{
    Errno, Result, conf_log, conf_log_errno, log_debug, log_debug_errno_field, log_error_errno,
    log_info, log_warning_errno, string_table,
};
use sd_bus::Variant;
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::names::BUS_ERROR_UNIT_MASKED;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_daemon_shared::bus_event::bus_call_async_floating;
use sd_event::SourceId;
use sd_userdb::UserRecord;
use sd_varlink::json::{self, Builder, Value};

use crate::log_bus_error;
use crate::logind::{Manager, SessionId, UserId};
use crate::logind_core::IdleHint;
use crate::logind_dbus::{
    manager_job_is_active, manager_kill_unit, manager_start_unit, manager_stop_unit,
    manager_unit_is_active,
};
use crate::logind_session::{
    KillWhom, Session, SessionClass, SessionState, SessionType, session_finalize, session_free,
    session_get_idle_hint, session_get_state, session_is_active, session_stop,
};
use crate::logind_user_dbus::user_send_signal;
use crate::state_file::{StateFile, make_state_directory};

string_table! {
    pub enum UserState {
        /// Not logged in at all.
        Offline = "offline",
        Opening = "opening",
        /// Not logged in, but the administrator has units of the user run anyway.
        Lingering = "lingering",
        Online = "online",
        /// Has a session in the foreground.
        Active = "active",
        /// Logged out, but there are processes left.
        Closing = "closing",
    }
}

string_table! {
    pub enum UserGCMode {
        /// Any session keeps the user around.
        ByAny = "any",
        /// Only one whose class says so.
        ByPin = "pin",
    }
}

pub struct User {
    pub uid: u32,
    pub user_record: Rc<UserRecord>,

    pub state_file: String,
    pub runtime_path: String,

    /// user-UID.slice
    pub slice: String,

    /// user-runtime-dir@UID.service
    pub runtime_dir_unit: String,
    pub runtime_dir_job: Option<String>,

    /// user@UID.service
    pub service_manager_started: bool,
    pub service_manager_unit: String,
    pub service_manager_job: Option<String>,

    /// systemd-pcrlogin@UID.service, which measures the user at the first login. It is never stopped, because it must
    /// run once per boot only.
    pub measure_unit: String,
    pub measure_job: Option<String>,

    /// The primary session.
    pub display: Option<SessionId>,

    pub timestamp: DualTimestamp,
    /// When the last session went away.
    pub last_session_timestamp: u64,

    /// Runs since then.
    pub timer_event_source: Option<SourceId>,

    pub gc_mode: UserGCMode,
    pub in_gc_queue: bool,

    /// Whether the user is being started, was started, or is being stopped again.
    pub started: bool,
    /// Whether the user is being stopped or was stopped.
    pub stopping: bool,

    /// The latest one comes first.
    pub sessions: Vec<SessionId>,
}

impl User {
    pub fn user_name(&self) -> &str {
        self.user_record.user_name.as_deref().unwrap_or_default()
    }

    fn units(&self) -> [&String; 4] {
        [
            &self.slice,
            &self.runtime_dir_unit,
            &self.service_manager_unit,
            &self.measure_unit,
        ]
    }
}

pub fn user_new(m: &mut Manager, ur: Rc<UserRecord>) -> Result<UserId> {
    let uid = ur.uid;
    if ur.user_name.is_none() || !uid_is_valid(uid) {
        return Err(Errno::EINVAL);
    }

    let lu = uid.to_string();
    let user = User {
        uid,
        user_record: ur,
        state_file: format!("/run/systemd/users/{lu}"),
        runtime_path: format!("/run/user/{lu}"),
        slice: slice_build_subslice(SPECIAL_USER_SLICE, &lu)?,
        runtime_dir_unit: unit_name_build("user-runtime-dir", Some(&lu), ".service")?,
        runtime_dir_job: None,
        service_manager_started: false,
        service_manager_unit: unit_name_build("user", Some(&lu), ".service")?,
        service_manager_job: None,
        measure_unit: unit_name_build("systemd-pcrlogin", Some(&lu), ".service")?,
        measure_job: None,
        display: None,
        timestamp: DualTimestamp::NULL,
        last_session_timestamp: USEC_INFINITY,
        timer_event_source: None,
        gc_mode: UserGCMode::ByAny,
        in_gc_queue: false,
        started: false,
        stopping: false,
        sessions: Vec::new(),
    };
    let units = user.units().map(Clone::clone);
    let u = m.users.insert(user)?;
    m.user_units.extend(units.into_iter().map(|unit| (unit, u)));
    Ok(u)
}

pub fn user_free(m: &mut Manager, u: UserId) {
    m.user_gc_queue.retain(|i| *i != u);
    while let Some(session) = m[u].sessions.first().copied() {
        session_free(m, session);
    }
    // Only now, because the end of the last session starts it.
    let mut timer = m[u].timer_event_source.take();
    m.daemon.event.drop_source(&mut timer);

    for unit in m[u].units().map(Clone::clone) {
        m.user_units.shift_remove(&unit);
    }
    m.users.remove(u);
}

/// Also for a user who is not "started" yet, whose state file pam_systemd needs already.
fn user_save_internal(m: &Manager, u: UserId) -> Result {
    let user = &m[u];
    make_state_directory("/run/systemd/users")?;

    let mut f = StateFile::new(&user.state_file)?;
    f.line(format_args!("NAME={}", user.user_name()));
    f.line(format_args!("STATE={}", user_get_state(m, u)));
    f.line(format_args!("STOPPING={}", yes_no(user.stopping)));
    f.line(format_args!("GC_MODE={}", user.gc_mode));

    // Nobody reads this one anymore.
    f.assignment("RUNTIME=", Some(&user.runtime_path));
    f.assignment("RUNTIME_DIR_JOB=", user.runtime_dir_job.as_deref());
    f.assignment("SERVICE_JOB=", user.service_manager_job.as_deref());
    f.assignment("MEASURE_JOB=", user.measure_job.as_deref());
    f.assignment("DISPLAY=", user.display.map(|s| m[s].id.as_str()));

    if user.timestamp.is_set() {
        f.line(format_args!("REALTIME={}", user.timestamp.realtime));
        f.line(format_args!("MONOTONIC={}", user.timestamp.monotonic));
    }
    if user.last_session_timestamp != USEC_INFINITY {
        f.line(format_args!(
            "LAST_SESSION_TIMESTAMP={}",
            user.last_session_timestamp
        ));
    }

    if !user.sessions.is_empty() {
        let is_active = |s: &&SessionId| session_is_active(m, **s);
        let is_online = |s: &&SessionId| session_get_state(m, **s) != SessionState::Closing;
        let id = |s: &SessionId| &m[*s].id;
        let seat = |s: &SessionId| m[*s].seat.map(|seat| &m[seat].id);

        f.words("SESSIONS=", user.sessions.iter().map(id));
        f.words("SEATS=", user.sessions.iter().filter_map(seat));
        f.words(
            "ACTIVE_SESSIONS=",
            user.sessions.iter().filter(is_active).map(id),
        );
        f.words(
            "ONLINE_SESSIONS=",
            user.sessions.iter().filter(is_online).map(id),
        );
        f.words(
            "ACTIVE_SEATS=",
            user.sessions.iter().filter(is_active).filter_map(seat),
        );
        f.words(
            "ONLINE_SEATS=",
            user.sessions.iter().filter(is_online).filter_map(seat),
        );
    }
    f.finish()
}

pub fn user_save(m: &Manager, u: UserId) -> Result {
    if m[u].started {
        user_save_internal(m, u)
    } else {
        Ok(())
    }
}

pub fn user_load(m: &mut Manager, u: UserId) -> Result {
    let user = &mut m[u];
    let keys = [
        "RUNTIME_DIR_JOB",
        "SERVICE_JOB",
        "MEASURE_JOB",
        "STOPPING",
        "REALTIME",
        "MONOTONIC",
        "LAST_SESSION_TIMESTAMP",
        "GC_MODE",
    ];
    let [
        runtime_dir_job,
        service_manager_job,
        measure_job,
        stopping,
        realtime,
        monotonic,
        last_session,
        gc_mode,
    ] = match parse_env_file(&user.state_file, keys) {
        Ok(values) => values,
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to read {}", user.state_file)),
    };
    user.runtime_dir_job = runtime_dir_job;
    user.service_manager_job = service_manager_job;
    user.measure_job = measure_job;

    if let Some(stopping) = stopping {
        match parse_boolean(&stopping) {
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse 'STOPPING' boolean: {stopping}");
            }
            Ok(b) => {
                user.stopping = b;
                if b && user.runtime_dir_job.is_none() {
                    log_debug!(
                        "User '{}' is stopping, but no job is being tracked.",
                        user.user_name()
                    );
                }
            }
        }
    }

    for (field, value) in [
        (&mut user.timestamp.realtime, realtime),
        (&mut user.timestamp.monotonic, monotonic),
        (&mut user.last_session_timestamp, last_session),
    ] {
        if let Some(usec) = value.and_then(|v| deserialize_usec(&v).ok()) {
            *field = usec;
        }
    }
    user.gc_mode = gc_mode
        .as_deref()
        .and_then(UserGCMode::from_string)
        .unwrap_or(UserGCMode::ByPin);
    Ok(())
}

/// Quieter if the administrator does not want the unit.
fn masked_level(e: &sd_bus::Error, level: i32) -> i32 {
    if e.has_name(BUS_ERROR_UNIT_MASKED) {
        LOG_DEBUG
    } else {
        level
    }
}

fn user_start_runtime_dir(m: &mut Manager, u: UserId) {
    m[u].runtime_dir_job = None;
    let unit = &m[u].runtime_dir_unit;
    match manager_start_unit(m, unit) {
        Ok(job) => m[u].runtime_dir_job = Some(job),
        Err(e) => {
            log_bus_error!(
                masked_level(&e, LOG_ERR),
                e,
                "Failed to start user service '{unit}'"
            );
        }
    }
}

/// Never keeps anybody from logging in.
fn user_start_measure(m: &mut Manager, u: UserId) {
    // The unit has a condition for that, too. But most systems do not need the job in the first place.
    if efi_measured_os(LOG_DEBUG) != Ok(true) {
        return;
    }
    m[u].measure_job = None;
    let unit = &m[u].measure_unit;
    match manager_start_unit(m, unit) {
        Ok(job) => m[u].measure_job = Some(job),
        Err(e) => {
            let level = masked_level(&e, LOG_WARNING);
            log_bus_error!(
                level,
                e,
                "Failed to start user measurement service '{unit}', ignoring"
            );
        }
    }
}

fn user_wants_service_manager(m: &Manager, u: UserId) -> bool {
    m[u].sessions
        .iter()
        .any(|s| m[*s].class.wants_service_manager())
        || user_check_linger_file(&m[u]) == Ok(true)
}

/// Unless no session needs it.
pub fn user_start_service_manager(m: &mut Manager, u: UserId) -> Result {
    if m[u].service_manager_started || !user_wants_service_manager(m, u) {
        return Ok(());
    }
    m[u].service_manager_job = None;

    let unit = &m[u].service_manager_unit;
    match manager_start_unit(m, unit) {
        Ok(job) => {
            m[u].service_manager_job = Some(job);
            m[u].service_manager_started = true;
            Ok(())
        }
        Err(e) if e.has_name(BUS_ERROR_UNIT_MASKED) => Ok(()),
        Err(e) => Err(log_bus_error!(
            LOG_ERR,
            e,
            "Failed to start user service '{unit}'"
        )),
    }
}

/// Gives the slice the limits the user record has.
fn user_update_slice(m: &mut Manager, u: UserId) -> Result {
    let user = &m[u];
    let ur = &user.user_record;
    let settings: Vec<(&str, u64)> = [
        ("TasksMax", ur.tasks_max),
        ("MemoryMax", ur.memory_max),
        ("MemoryHigh", ur.memory_high),
        ("CPUWeight", ur.cpu_weight),
        ("IOWeight", ur.io_weight),
    ]
    .into_iter()
    .filter(|(_, value)| *value != u64::MAX)
    .collect();
    if settings.is_empty() {
        return Ok(());
    }

    let bus = m.bus()?;
    let message = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, "SetUnitProperties")
        .and_then(|mut message| {
            message.append_args(&(user.slice.as_str(), true))?;
            message.with_container(SD_BUS_TYPE_ARRAY, "(sv)", |message| {
                settings
                    .iter()
                    .try_for_each(|(name, value)| message.append(&(*name, Variant(*value))))
            })?;
            Ok::<_, Errno>(message)
        })
        .map_err(sd_bus::bus_util::bus_log_create_error)?;

    let user_name = user.user_name().to_owned();
    let handler = Rc::new(
        move |_: &mut Manager, reply: &sd_bus::Message| match reply.error() {
            Some(e) => drop(log_bus_error!(
                LOG_WARNING,
                e,
                "Failed to update slice of {user_name}, ignoring"
            )),
            None => log_debug!("Successfully set slice parameters of {user_name}."),
        },
    );
    bus_call_async_floating(m, &bus, message, 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to change user slice properties"))
}

pub fn user_start(m: &mut Manager, u: UserId) -> Result {
    if m[u].service_manager_started {
        return Ok(());
    }

    if !m[u].started || m[u].stopping {
        // If the user was about to be removed there are jobs to stop the units, which the ones to start them replace. If
        // that fails the next user_stop() has to do something again.
        m[u].stopping = false;
        if !m[u].started {
            log_debug!("Tracking new user {}.", m[u].user_name());
        }

        // The PAM module reads $XDG_RUNTIME_DIR from it, already while the service manager of the user starts.
        let _ = user_save_internal(m, u);
        let _ = user_update_slice(m, u);
        // First, since the other units are ordered after it, which only counts for jobs that exist.
        user_start_measure(m, u);
        user_start_runtime_dir(m, u);
    }

    user_start_service_manager(m, u)?;

    if !m[u].started {
        if !m[u].timestamp.is_set() {
            m[u].timestamp = DualTimestamp::now();
        }
        let _ = user_send_signal(m, u, true);
        m[u].started = true;
    }
    let _ = user_save(m, u);
    Ok(())
}

/// Only stops the runtime directory, the service manager is bound to it.
fn user_stop_service(m: &mut Manager, u: UserId, force: bool) {
    let user = &mut m[u];
    // Else the next session would wait for the wrong one, if the stop is interrupted.
    user.service_manager_job = None;
    user.service_manager_started = false;
    user.runtime_dir_job = None;

    let unit = &m[u].runtime_dir_unit;
    match manager_stop_unit(m, unit, if force { "replace" } else { "fail" }) {
        Ok(job) => m[u].runtime_dir_job = job,
        Err(e) => {
            log_bus_error!(
                LOG_WARNING,
                e,
                "Failed to stop user service '{unit}', ignoring"
            );
        }
    }
}

/// The begin of the end: with `force` because somebody asked for it, without because no session is left. The user stays
/// in memory until user_finalize().
pub fn user_stop(m: &mut Manager, u: UserId, force: bool) -> Result {
    if !m[u].started {
        return Ok(());
    }
    let mut r = Ok(());
    if !m[u].stopping {
        for s in m[u].sessions.clone() {
            r = r.and(session_stop(m, s, force));
        }
        user_stop_service(m, u, force);
        m[u].stopping = true;
    }
    let _ = user_save(m, u);
    r
}

/// When all jobs are done.
pub fn user_finalize(m: &mut Manager, u: UserId) -> Result {
    if m[u].started {
        log_debug!("User {} exited.", m[u].user_name());
    }
    let mut r = Ok(());
    for s in m[u].sessions.clone() {
        r = r.and(session_finalize(m, s));
    }

    // Not for system users: their services do not have sessions, but cron jobs that run as the same user do, and those
    // would take away what the service needs.
    if m.remove_ipc && !uid_is_system(m[u].uid) {
        r = r.and(clean_ipc_by_uid(m[u].uid).map(drop));
    }

    let _ = unlink(m[u].state_file.as_str());
    user_add_to_gc_queue(m, u);

    if m[u].started {
        let _ = user_send_signal(m, u, false);
        m[u].started = false;
    }
    r
}

pub fn user_get_idle_hint(m: &Manager, u: UserId) -> (bool, DualTimestamp) {
    let mut hint = IdleHint::new(true, DualTimestamp::NULL, true);
    for s in &m[u].sessions {
        if m[*s].class.can_idle() {
            hint.add(session_get_idle_hint(m, *s));
        }
    }
    hint.get()
}

pub fn user_check_linger_file(user: &User) -> Result<bool> {
    let path = format!("/var/lib/systemd/linger/{}", cescape(user.user_name()));
    match access(path.as_str(), AccessFlags::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

fn user_unit_active(m: &Manager, u: UserId) -> bool {
    let user = &m[u];
    [
        &user.slice,
        &user.runtime_dir_unit,
        &user.service_manager_unit,
    ]
    .into_iter()
    .any(|i| {
        manager_unit_is_active(m, i).unwrap_or_else(|e| {
            log_bus_error!(
                LOG_DEBUG,
                e,
                "Failed to determine whether unit '{i}' is active, ignoring"
            );
            true
        })
    })
}

fn user_get_stop_delay(m: &Manager, u: UserId) -> u64 {
    let ur = &m[u].user_record;
    if ur.stop_delay_usec != u64::MAX {
        ur.stop_delay_usec
    } else if ur.removable() == Some(true) {
        // The home directory is on a medium that somebody may want to take with them.
        0
    } else {
        m.user_stop_delay
    }
}

fn user_pinned_by_sessions(m: &Manager, u: UserId) -> bool {
    match m[u].gc_mode {
        UserGCMode::ByAny => !m[u].sessions.is_empty(),
        UserGCMode::ByPin => m[u].sessions.iter().any(|s| m[*s].class.pins_user()),
    }
}

pub fn user_may_gc(m: &Manager, u: UserId, drop_not_started: bool) -> bool {
    let user = &m[u];
    if drop_not_started && !user.started {
        return true;
    }
    if user_pinned_by_sessions(m, u) {
        return false;
    }

    if user.last_session_timestamp != USEC_INFINITY {
        let user_stop_delay = user_get_stop_delay(m, u);
        if user_stop_delay == USEC_INFINITY {
            return false;
        }
        if user_stop_delay > 0
            && now(libc::CLOCK_MONOTONIC) < usec_add(user.last_session_timestamp, user_stop_delay)
        {
            return false;
        }
    }

    // A lingering user is of no use anymore if all of the units are gone. But when we have just started nobody has
    // started them yet, and after a soft reboot the state file of the user is still there.
    if user_check_linger_file(user) == Ok(true) && (!drop_not_started || user_unit_active(m, u)) {
        return false;
    }

    // The units may be up or not, only what is still being done matters.
    ![&user.runtime_dir_job, &user.service_manager_job]
        .into_iter()
        .flatten()
        .any(|j| {
            manager_job_is_active(m, j).unwrap_or_else(|e| {
                log_bus_error!(
                    LOG_DEBUG,
                    e,
                    "Failed to determine whether job '{j}' is pending, ignoring"
                );
                true
            })
        })
}

pub fn user_add_to_gc_queue(m: &mut Manager, u: UserId) {
    if !m[u].in_gc_queue {
        m.user_gc_queue.push(u);
        m[u].in_gc_queue = true;
    }
}

pub fn user_get_state(m: &Manager, u: UserId) -> UserState {
    let user = &m[u];
    if user.stopping {
        return UserState::Closing;
    }
    if !user.started || user.runtime_dir_job.is_some() {
        return UserState::Opening;
    }

    // If only sessions that pin the user count, having none means "closing". Otherwise the service manager counts as
    // well, but "lingering" takes precedence if that is all there is.
    let (mut has_pinning, mut all_closing) = (false, true);
    for i in &user.sessions {
        let pinned = m[*i].class.pins_user();
        if user.gc_mode == UserGCMode::ByPin && !pinned {
            continue;
        }
        has_pinning |= pinned;
        let state = session_get_state(m, *i);
        if state == SessionState::Active && pinned {
            return UserState::Active;
        }
        all_closing &= state == SessionState::Closing;
    }
    if !has_pinning && user_check_linger_file(user) == Ok(true) && user_unit_active(m, u) {
        return UserState::Lingering;
    }
    if all_closing {
        UserState::Closing
    } else {
        UserState::Online
    }
}

pub fn user_kill(m: &Manager, u: UserId, signo: i32) -> Result {
    manager_kill_unit(m, &m[u].slice, KillWhom::All, signo).map_err(|e| e.errno())
}

/// Lower is better.
fn display_rank(s: &Session) -> (bool, bool, bool, i32) {
    let type_rank = match s.type_ {
        SessionType::X11 | SessionType::Wayland | SessionType::Mir => -3,
        SessionType::Tty => -2,
        SessionType::Web => -1,
        SessionType::Unspecified => 0,
    };
    (
        s.stopping,
        s.class != SessionClass::User,
        s.class != SessionClass::UserEarly,
        type_rank,
    )
}

/// Chooses the primary session, or a better one than there is already.
pub fn user_elect_display(m: &mut Manager, u: UserId) {
    log_debug!("Electing new display for user {}", m[u].user_name());

    let mut display = m[u].display;
    for s in m[u].sessions.iter().copied() {
        let session = &m[s];
        if !session.class.can_display() || !session.started || session.stopping {
            log_debug!("Ignoring session {}", session.id);
            continue;
        }
        if display.is_none_or(|d| display_rank(session) < display_rank(&m[d])) {
            let previous = display.map_or("-", |d| &m[d].id);
            log_debug!(
                "Choosing session {} in preference to {previous}",
                session.id
            );
            display = Some(s);
        }
    }
    m[u].display = display;
}

pub fn user_update_last_session_timer(m: &mut Manager, u: UserId) {
    if user_pinned_by_sessions(m, u) {
        m[u].last_session_timestamp = USEC_INFINITY;
        let mut timer = m[u].timer_event_source.take();
        m.daemon.event.drop_source(&mut timer);
        return;
    }
    if m[u].last_session_timestamp != USEC_INFINITY {
        return;
    }
    let last = now(libc::CLOCK_MONOTONIC);
    m[u].last_session_timestamp = last;

    let user_stop_delay = user_get_stop_delay(m, u);
    if !timestamp_is_set(user_stop_delay) {
        return;
    }
    if m.is_exiting() {
        log_debug!("Not allocating user stop timeout, since we are already exiting.");
        return;
    }

    let handler = Rc::new(move |m: &mut Manager, _, _| {
        user_add_to_gc_queue(m, u);
        Ok(())
    });
    match m.daemon.event.add_time(
        libc::CLOCK_MONOTONIC,
        usec_add(last, user_stop_delay),
        0,
        handler,
    ) {
        Ok(source) => m[u].timer_event_source = Some(source),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to enqueue user stop event source, ignoring"
        )),
    }
    log_debug!(
        "Last session of user '{}' logged out, terminating user context in {}.",
        m[u].user_name(),
        format_timespan(user_stop_delay, USEC_PER_MSEC)
    );
}

pub fn user_build_json(m: &Manager, u: UserId) -> Value {
    let user = &m[u];
    let linger = user_check_linger_file(user).unwrap_or_else(|e| {
        log_warning_errno!(
            e,
            "Failed to check linger file for user '{}', assuming disabled",
            user.user_name()
        );
        false
    });
    let (idle, idle_ts) = user_get_idle_hint(m, u);

    let context = Builder::new()
        .unsigned("UID", user.uid)
        .unsigned("GID", user.user_record.gid)
        .string("Name", user.user_name())
        .boolean("Linger", linger)
        .string_non_empty("Service", user.service_manager_unit.as_str())
        .string_non_empty("Slice", user.slice.as_str())
        .string_non_empty("RuntimePath", user.runtime_path.as_str());
    let runtime = Builder::new()
        .string_non_empty("Display", user.display.map(|s| m[s].id.as_str()))
        .enumeration("State", user_get_state(m, u).as_str())
        .strv_non_empty("Sessions", user.sessions.iter().map(|s| &m[*s].id))
        .dual_timestamp_non_null("Timestamp", &user.timestamp)
        .boolean("IdleHint", idle)
        .pair_condition(idle, "IdleSinceHint", json::dual_timestamp(&idle_ts));
    Builder::new()
        .pair("context", context)
        .pair("runtime", runtime)
        .build()
}

pub fn config_parse_tmpfs_size(c: &ParseContext<'_>, sz: &mut u64) -> Result<bool> {
    // A share of the memory, or else a size.
    if let Ok(permyriad @ 1..) = parse_permyriad(c.rvalue) {
        *sz = physical_memory_scale(permyriad as u64, 10000);
        return Ok(true);
    }
    match parse_size(c.rvalue, 1024) {
        Ok(k @ 1..) => {
            *sz = k.next_multiple_of(page_size() as u64);
            Ok(true)
        }
        r => {
            let e = r.err().unwrap_or(Errno::ERANGE);
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse size value '{}', ignoring",
                c.rvalue
            );
            Ok(false)
        }
    }
}

pub fn config_parse_compat_user_tasks_max(c: &ParseContext<'_>, _: &mut Manager) -> Result<bool> {
    conf_log!(
        c,
        LOG_NOTICE,
        "Support for option {}= has been removed.",
        c.lvalue
    );
    log_info!(
        "Hint: try creating /etc/systemd/system/user-.slice.d/50-limits.conf with:\n        [Slice]\n        \
         TasksMax={}",
        c.rvalue
    );
    Ok(false)
}
