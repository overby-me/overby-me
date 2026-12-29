//! `src/login/logind-dbus.c`: the object `/org/freedesktop/login1`, and calls to the service manager.

use std::io::Write;
use std::os::fd::BorrowedFd;
use std::rc::Rc;

use nix::sys::stat::{Mode, fchmod};
use nix::unistd::unlink;
use sd_basic::audit_util::audit_session_from_pid;
use sd_basic::calendarspec::{calendar_spec_next_usec, calendar_spec_to_string};
use sd_basic::cgroup_util::CGROUP_LIMIT_MAX;
use sd_basic::env_file::parse_env_file;
use sd_basic::escape::{UnescapeFlags, cescape, cunescape, xescape};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::fs_util::touch;
use sd_basic::log::{LOG_INFO, LOG_NOTICE};
use sd_basic::login_util::*;
use sd_basic::mkdir::{MkdirFlags, mkdir_p_label, mkdir_parents_label, mkdir_safe_label};
use sd_basic::os_util::path_is_os_tree;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{empty_or_root, path_is_normalized, path_startswith};
use sd_basic::pidref::{PidRef, pidref_is_self, pidref_set_pid, pidref_set_pidfd};
use sd_basic::reboot_util::{create_shutdown_run_nologin_or_warn, kexec_loaded};
use sd_basic::sd_messages::{SD_MESSAGE_SHUTDOWN, SD_MESSAGE_SHUTDOWN_CANCELED};
use sd_basic::serialize::deserialize_usec;
use sd_basic::sleep_config::{SleepSupport, sleep_supported_full};
use sd_basic::string_util::{StringSafeFlags, one_zero, string_has_cc, string_is_safe};
use sd_basic::terminal_util::{tty_is_console, tty_is_vc, vtnr_from_tty, vtnr_is_valid};
use sd_basic::time::{USEC_INFINITY, USEC_PER_MINUTE, Usec, format_timestamp, now, usec_add};
use sd_basic::tmpfile_util::fopen_temporary;
use sd_basic::unit_def::{unit_dbus_path_from_name, unit_name_from_dbus_path};
use sd_basic::user_util::{UID_INVALID, getpwuid_malloc, parse_uid, uid_is_valid, uid_to_name};
use sd_basic::wall::wall;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_info, log_notice, log_struct, log_warning, log_warning_errno,
};
use sd_bus::bus_creds::*;
use sd_bus::bus_objects::*;
use sd_bus::bus_polkit::{PolkitFlags, PolkitReply, bus_test_polkit};
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::bus_util::{
    bus_creds_get_pidref, bus_error_is_connection, bus_log_parse_error, bus_query_sender_pidref,
};
use sd_bus::names::*;
use sd_bus::{
    BusResult, DictEntry, EncodeArgs, Error, Message, ObjectPath, UnixFd, Variant, Vtable,
};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::{bus_append_scope_pidref, unit_load_state};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::{bus_verify_polkit_async, bus_verify_polkit_async_full};
use sd_device::{Device as SdDevice, DeviceAction, DeviceEnumerator, log_device_debug_errno};
use sd_event::Enabled;
use sd_userdb::UserDisposition;

use crate::logind::{InhibitorId, Manager, SeatId, SessionId, UserId};
use crate::logind_action::{
    HandleAction, HandleActionData, describe_uid_pid, handle_action_get_enabled_sleep_actions,
    handle_action_lookup, handle_action_sleep_select,
};
use crate::logind_core::*;
use crate::logind_dbus_boot::*;
use crate::logind_inhibit::*;
use crate::logind_seat::{
    seat_attach_session, seat_has_vts, seat_is_auto, seat_is_self, seat_name_is_valid,
};
use crate::logind_seat_dbus::{SEAT_OBJECT, bus_seat_method_terminate, seat_bus_path};
use crate::logind_session::*;
use crate::logind_session_dbus::*;
use crate::logind_shutdown::*;
use crate::logind_user::{UserGCMode, user_add_to_gc_queue, user_save, user_start};
use crate::logind_user_dbus::{
    USER_OBJECT, bus_user_method_kill, bus_user_method_terminate, user_bus_path, user_send_changed,
};
use crate::logind_utmp::manager_reconnect_utmp;
use crate::logind_wall::{
    logind_wall_tty_filter, manager_reset_scheduled_shutdown, manager_setup_wall_message_timer,
};
use crate::timer;

/// Traditionally it was 252 characters, there is no need for that anymore.
const WALL_MESSAGE_MAX: usize = 4096;

/// What a method or property is about.
#[derive(Clone, Copy, Debug)]
pub enum BusObject {
    Manager,
    Session(SessionId),
    Seat(SeatId),
    User(UserId),
}

macro_rules! object {
    ($name:ident, $variant:ident, $id:ty) => {
        pub fn $name(&self) -> $id {
            match self {
                Self::$variant(id) => *id,
                _ => unreachable!("only registered for such objects"),
            }
        }
    };
}

impl BusObject {
    object!(session, Session, SessionId);
    object!(seat, Seat, SeatId);
    object!(user, User, UserId);
}

pub type LoginVtable = Vtable<Manager, BusObject>;
pub type LoginVtableEntry = VtableEntry<Manager, BusObject>;
pub type LoginObject = BusObjectImplementation<Manager, BusObject>;

pub const CONST: u64 = SD_BUS_VTABLE_PROPERTY_CONST;
pub const EMITS_CHANGE: u64 = SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE;
pub const UNPRIVILEGED: u64 = SD_BUS_VTABLE_UNPRIVILEGED;

/// `property!("Name", "s", FLAGS, |m, object| value)`
#[macro_export]
macro_rules! property {
    ($name:literal, $signature:literal, $flags:expr, |$m:ident, $o:ident| $value:expr) => {
        $crate::logind_dbus::LoginVtable::property(
            $name,
            $signature,
            |$m, $o, reply| Ok(reply.append(&$value)?),
            $flags,
        )
    };
}

pub fn reply<T: EncodeArgs>(message: &Message, args: &T) -> BusResult {
    Ok(message.reply_method_return(args)?)
}

pub fn invalid_args<T>(message: impl Into<String>) -> BusResult<T> {
    Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message))
}

/// `consult_display` accepts the primary session of the user if the caller is not in any.
fn get_sender_session(
    m: &Manager,
    message: Option<&Message>,
    consult_display: bool,
) -> BusResult<SessionId> {
    let owner = if consult_display {
        SD_BUS_CREDS_OWNER_UID
    } else {
        0
    };
    let creds = message
        .ok_or(Errno::EINVAL)?
        .query_sender_creds(SD_BUS_CREDS_SESSION | SD_BUS_CREDS_AUGMENT | owner)?;

    let session = match creds.session() {
        Ok(name) => m.sessions.find(&name),
        Err(Errno::ENXIO) if consult_display => match creds.owner_uid() {
            Ok(uid) => m.users.find(&uid).and_then(|user| m[user].display),
            Err(Errno::ENXIO) => None,
            Err(e) => return Err(e.into()),
        },
        Err(Errno::ENXIO) => None,
        Err(e) => return Err(e.into()),
    };
    session.ok_or_else(|| {
        let message = if consult_display {
            "Caller does not belong to any known session and doesn't own any suitable session."
        } else {
            "Caller does not belong to any known session."
        };
        Error::new(BUS_ERROR_NO_SESSION_FOR_PID, message)
    })
}

/// `message` is needed for the names that stand for the caller's.
pub fn manager_get_session_from_creds(
    m: &Manager,
    message: Option<&Message>,
    name: &str,
) -> BusResult<SessionId> {
    if session_is_self(name) {
        return get_sender_session(m, message, false);
    }
    if session_is_auto(name) {
        return get_sender_session(m, message, true);
    }
    let session = m.sessions.find(name);
    session.ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_SESSION,
            format!("No session '{name}' known"),
        )
    })
}

fn get_sender_user(m: &Manager, message: Option<&Message>) -> BusResult<UserId> {
    // Whose session or unit it is, that need not be the user the caller runs as.
    let creds = message
        .ok_or(Errno::EINVAL)?
        .query_sender_creds(SD_BUS_CREDS_OWNER_UID | SD_BUS_CREDS_AUGMENT)?;
    let user = match creds.owner_uid() {
        Ok(uid) => m.users.find(&uid),
        Err(Errno::ENXIO) => None,
        Err(e) => return Err(e.into()),
    };
    user.ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_USER_FOR_PID,
            "Caller does not belong to any logged in or lingering user",
        )
    })
}

pub fn manager_get_user_from_creds(
    m: &Manager,
    message: Option<&Message>,
    uid: u32,
) -> BusResult<UserId> {
    if !uid_is_valid(uid) {
        return get_sender_user(m, message);
    }
    let user = m.users.find(&uid);
    user.ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_USER,
            format!("User ID {uid} is not logged in or lingering"),
        )
    })
}

pub fn manager_get_seat_from_creds(
    m: &Manager,
    message: Option<&Message>,
    name: &str,
) -> BusResult<SeatId> {
    if seat_is_self(name) || seat_is_auto(name) {
        let session = &m[manager_get_session_from_creds(m, message, name)?];
        return session.seat.ok_or_else(|| {
            Error::new(
                BUS_ERROR_NO_SUCH_SEAT,
                format!("Session '{}' has no seat.", session.id),
            )
        });
    }
    let seat = m.seats.find(name);
    seat.ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_SEAT, format!("No seat '{name}' known")))
}

fn test_polkit(message: &Message, action: &str) -> BusResult<&'static str> {
    Ok(match bus_test_polkit(message, action, &[], None)? {
        PolkitReply::Authorized { .. } => "yes",
        PolkitReply::Challenge => "challenge",
        _ => "no",
    })
}

pub fn return_test_polkit(message: &Message, action: &str) -> BusResult {
    reply(message, &(test_polkit(message, action)?,))
}

// Properties

fn inhibited(m: &Manager, mode: InhibitMode) -> String {
    inhibit_what_to_string(manager_inhibit_what(m, mode)).unwrap_or_default()
}

fn preparing(m: &Manager, what: InhibitWhat) -> bool {
    m.delayed_action
        .is_some_and(|a| a.inhibit_what.intersects(what))
}

fn property_get_preparing_shutdown_with_metadata(
    m: &mut Manager,
    _: &BusObject,
    reply: &mut Message,
) -> BusResult {
    let delayed = m
        .delayed_action
        .filter(|a| a.inhibit_what.intersects(InhibitWhat::SHUTDOWN));
    reply.with_container(SD_BUS_TYPE_ARRAY, "{sv}", |reply| {
        reply.append(&DictEntry("preparing", Variant(delayed.is_some())))?;
        match delayed {
            Some(a) => reply.append(&DictEntry("type", Variant(a.handle.as_str()))),
            None => Ok(()),
        }
    })?;
    Ok(())
}

fn scheduled_shutdown(m: &Manager) -> (&'static str, Usec) {
    let mut t = m.scheduled_shutdown_timeout;
    let Some(a) = m.delayed_action else {
        return (
            m.scheduled_shutdown_action.map_or("", HandleAction::as_str),
            t,
        );
    };
    if let Some(source) = m.inhibit_timeout_source {
        match m.daemon.event.time(source) {
            Ok(usec) => t = usec,
            Err(e) => drop(log_debug_errno!(
                e,
                "Failed to get time of inhibit timeout event source, ignoring"
            )),
        }
    }
    (a.handle.as_str(), t)
}

fn property_set_enable_wall_messages(m: &mut Manager, _: &BusObject, value: &Message) -> BusResult {
    m.wall_messages = value.read()?;
    Ok(())
}

fn property_set_wall_message(m: &mut Manager, _: &BusObject, value: &Message) -> BusResult {
    let s: &str = value.read()?;
    wall_message_validate(s)?;
    m.wall_message = Some(s.to_owned()).filter(|s| !s.is_empty());
    Ok(())
}

// Methods about objects

fn session_by_name(m: &Manager, message: &Message) -> BusResult<SessionId> {
    manager_get_session_from_creds(m, Some(message), message.read()?)
}

fn user_by_uid(m: &Manager, message: &Message) -> BusResult<UserId> {
    manager_get_user_from_creds(m, Some(message), message.read()?)
}

fn method_get_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = session_by_name(m, message)?;
    reply(message, &(ObjectPath::new(session_bus_path(&m[session])),))
}

fn read_pid(message: &Message) -> BusResult<libc::pid_t> {
    Ok(libc::pid_t::try_from(message.read::<u32>()?).map_err(|_out_of_range| Errno::EINVAL)?)
}

/// Programs that were started in a terminal emulator and the like belong to a user service, so there may not be one.
fn method_get_session_by_pid(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = match read_pid(message)? {
        0 => manager_get_session_from_creds(m, Some(message), "")?,
        pid => manager_get_session_by_pidref(m, &PidRef::from_pid(pid))?.ok_or_else(|| {
            Error::new(
                BUS_ERROR_NO_SESSION_FOR_PID,
                format!("PID {pid} does not belong to any known session"),
            )
        })?,
    };
    reply(message, &(ObjectPath::new(session_bus_path(&m[session])),))
}

fn method_get_user(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let user = user_by_uid(m, message)?;
    reply(message, &(ObjectPath::new(user_bus_path(&m[user])),))
}

fn method_get_user_by_pid(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let user = match read_pid(message)? {
        0 => manager_get_user_from_creds(m, Some(message), UID_INVALID)?,
        pid => manager_get_user_by_pid(m, pid)?.ok_or_else(|| {
            let message =
                format!("PID {pid} does not belong to any logged in user or lingering user");
            Error::new(BUS_ERROR_NO_USER_FOR_PID, message)
        })?,
    };
    reply(message, &(ObjectPath::new(user_bus_path(&m[user])),))
}

fn method_get_seat(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let seat = manager_get_seat_from_creds(m, Some(message), message.read()?)?;
    reply(message, &(ObjectPath::new(seat_bus_path(&m[seat])),))
}

fn method_list_sessions(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let mut r = message.new_method_return()?;
    r.with_container(SD_BUS_TYPE_ARRAY, "(susso)", |r| {
        m.sessions.iter().try_for_each(|(s, session)| {
            r.append(&(
                session.id.as_str(),
                m.session_uid(s),
                m.session_user_name(s),
                session.seat.map_or("", |seat| &m[seat].id),
                ObjectPath::new(session_bus_path(session)),
            ))
        })
    })?;
    Ok(r.send()?)
}

fn method_list_sessions_ex(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let mut r = message.new_method_return()?;
    r.with_container(SD_BUS_TYPE_ARRAY, "(sussussbto)", |r| {
        m.sessions.iter().try_for_each(|(s, session)| {
            let (idle, idle_ts) = session_get_idle_hint(m, s);
            r.append(&(
                session.id.as_str(),
                m.session_uid(s),
                m.session_user_name(s),
                session.seat.map_or("", |seat| &m[seat].id),
                session.leader.pid as u32,
                session.class.as_str(),
                &session.tty,
                idle,
                idle_ts.monotonic,
                ObjectPath::new(session_bus_path(session)),
            ))
        })
    })?;
    Ok(r.send()?)
}

fn method_list_users(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let mut r = message.new_method_return()?;
    r.with_container(SD_BUS_TYPE_ARRAY, "(uso)", |r| {
        m.users.iter().try_for_each(|(_, user)| {
            r.append(&(
                user.uid,
                user.user_name(),
                ObjectPath::new(user_bus_path(user)),
            ))
        })
    })?;
    Ok(r.send()?)
}

fn method_list_seats(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let mut r = message.new_method_return()?;
    r.with_container(SD_BUS_TYPE_ARRAY, "(so)", |r| {
        m.seats.iter().try_for_each(|(_, seat)| {
            r.append(&(seat.id.as_str(), ObjectPath::new(seat_bus_path(seat))))
        })
    })?;
    Ok(r.send()?)
}

fn method_list_inhibitors(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let mut r = message.new_method_return()?;
    r.with_container(SD_BUS_TYPE_ARRAY, "(ssssuu)", |r| {
        m.inhibitors.iter().try_for_each(|(_, i)| {
            r.append(&(
                inhibit_what_to_string(i.what).unwrap_or_default(),
                &i.who,
                &i.why,
                i.mode.map_or("", InhibitMode::as_str),
                i.uid,
                i.pid.pid as u32,
            ))
        })
    })?;
    Ok(r.send()?)
}

// Creating sessions

fn manager_choose_session_id(m: &mut Manager, leader: &PidRef) -> String {
    // The same ID as in the audit log, if possible.
    match audit_session_from_pid(leader) {
        Ok(audit_id) => {
            let id = audit_id.to_string();
            if m.sessions.find(&id).is_none() {
                return id;
            }
            log_warning!("Existing logind session ID {id} used by new audit session, ignoring.");
        }
        Err(Errno::ENODATA) => (),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to read audit session ID of process {}, ignoring",
                leader.pid
            );
        }
    }
    loop {
        m.session_counter += 1;
        let id = format!("c{}", m.session_counter);
        if m.sessions.find(&id).is_none() {
            return id;
        }
    }
}

/// What a client says about a session it wants to have created. Empty strings stand for nothing.
pub struct SessionParameters<'a> {
    pub uid: u32,
    pub leader: PidRef,
    pub service: Option<&'a str>,
    /// Depends on the terminal if not given.
    pub type_: Option<SessionType>,
    /// Depends on the type and the user if not given.
    pub class: Option<SessionClass>,
    pub desktop: Option<&'a str>,
    pub seat: Option<SeatId>,
    pub vtnr: u32,
    pub tty: Option<&'a str>,
    pub display: Option<&'a str>,
    pub remote: bool,
    pub remote_user: Option<&'a str>,
    pub remote_host: Option<&'a str>,
    pub extra_device_access: Vec<String>,
}

/// EBUSY if the client is in a session already, EADDRNOTAVAIL if the terminal is taken, and EUSERS if there are too many
/// sessions.
pub fn manager_create_session(m: &mut Manager, p: SessionParameters<'_>) -> Result<SessionId> {
    let non_empty = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_owned);
    let (tty, display) = (non_empty(p.tty), non_empty(p.display));

    let type_ = p.type_.unwrap_or(if display.is_some() {
        SessionType::X11
    } else if tty.is_some() {
        SessionType::Tty
    } else {
        SessionType::Unspecified
    });
    let mut class = p.class.unwrap_or(if type_ == SessionType::Unspecified {
        SessionClass::Background
    } else {
        SessionClass::User
    });

    let current = manager_get_session_by_pidref(m, &p.leader).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if process {} is already in a session",
            p.leader.pid
        )
    })?;
    if current.is_some() {
        log_debug!("Client is already in a session.");
        return Err(Errno::EBUSY);
    }

    // Some display managers start the session of the user on the terminal of the greeter, which ends only afterwards.
    // The other way round it is the same.
    let occupant = m
        .seat0
        .and_then(|seat0| m[seat0].positions.get(p.vtnr as usize).copied().flatten());
    if class != SessionClass::Greeter
        && p.vtnr > 0
        && occupant.is_some_and(|s| m[s].class != SessionClass::Greeter)
    {
        log_debug!("VT already occupied by a session.");
        return Err(Errno::EADDRNOTAVAIL);
    }

    if m.sessions.len() as u64 >= m.sessions_max {
        log_debug!(
            "Maximum number of sessions ({}) reached, refusing further sessions.",
            m.sessions_max
        );
        return Err(Errno::EUSERS);
    }

    let id = manager_choose_session_id(m, &p.leader);
    manager_reconnect_utmp(m);

    let user = manager_add_user_by_uid(m, p.uid)?;

    // System users get no service manager, unless the session is graphical. Root does on a terminal, and may log in even
    // if nobody else may.
    if p.class.is_none() {
        let ur = &m[user].user_record;
        let system = matches!(
            ur.disposition(),
            Some(UserDisposition::Intrinsic | UserDisposition::System | UserDisposition::Dynamic)
        );
        class = match class {
            SessionClass::User if system && ur.is_root() => SessionClass::UserEarly,
            SessionClass::User if system && !type_.is_graphical() => SessionClass::UserLight,
            SessionClass::Background if system => SessionClass::BackgroundLight,
            class => class,
        };
    }

    let session = manager_add_session(m, &id).inspect_err(|_| user_add_to_gc_queue(m, user))?;
    let r = (|| {
        session_set_user(m, session, user);
        session_set_leader(m, session, p.leader)?;

        let s = &mut m[session];
        s.type_ = type_;
        s.original_type = type_;
        s.remote = p.remote;
        s.vtnr = p.vtnr;
        s.class = class;
        s.tty_validity = tty.is_some().then_some(TtyValidity::FromPam);
        s.tty = tty;
        s.display = display;
        s.remote_user = non_empty(p.remote_user);
        s.remote_host = non_empty(p.remote_host);
        s.service = non_empty(p.service);
        s.desktop = non_empty(p.desktop);
        s.extra_device_access = p.extra_device_access;

        // A service manager that was started by hand stays, until a session comes and goes.
        if class.pins_user() {
            m[user].gc_mode = UserGCMode::ByPin;
        }
        p.seat
            .map_or(Ok(()), |seat| seat_attach_session(m, seat, session))
    })();
    if let Err(e) = r {
        session_add_to_gc_queue(m, session);
        user_add_to_gc_queue(m, user);
        return Err(e);
    }
    Ok(session)
}

/// The strings and numbers both variants of the method have.
struct CreateSession<'a> {
    uid: u32,
    service: &'a str,
    type_: &'a str,
    class: &'a str,
    desktop: &'a str,
    cseat: &'a str,
    vtnr: u32,
    tty: &'a str,
    display: &'a str,
    remote: bool,
    remote_user: &'a str,
    remote_host: &'a str,
}

fn manager_create_session_by_bus(
    m: &mut Manager,
    message: &Message,
    leader: BusResult<PidRef>,
    mut c: CreateSession<'_>,
) -> BusResult {
    let leader = leader?;
    if leader.pid == 1 || pidref_is_self(&leader) {
        return invalid_args("Invalid leader PID");
    }
    if leader.fd.is_none() {
        return Err(Error::from_errno(
            Errno::EUNATCH,
            "Leader PIDFD not available",
        ));
    }

    let type_ = match c.type_ {
        "" => None,
        s => match SessionType::from_string(s) {
            None => return invalid_args(format!("Invalid session type {s}")),
            t => t,
        },
    };
    let class = match c.class {
        "" => None,
        s => match SessionClass::from_string(s) {
            None => return invalid_args(format!("Invalid session class {s}")),
            Some(SessionClass::None) => return invalid_args(format!("Refusing session class {s}")),
            c => c,
        },
    };
    if !c.desktop.is_empty() && !string_is_safe(c.desktop, StringSafeFlags::ALLOW_GLOBS) {
        return invalid_args(format!("Invalid desktop string {}", c.desktop));
    }
    let mut seat = match c.cseat {
        "" => None,
        s => match m.seats.find(s) {
            None => {
                return Err(Error::new(
                    BUS_ERROR_NO_SUCH_SEAT,
                    format!("No seat '{s}' known"),
                ));
            }
            seat => seat,
        },
    };

    if tty_is_vc(c.tty) {
        match seat {
            Some(s) if seat != m.seat0 => {
                let id = &m[s].id;
                return invalid_args(format!(
                    "TTY {} is virtual console but seat {id} is not seat0",
                    c.tty
                ));
            }
            _ => seat = m.seat0,
        }
        let Ok(v @ 1..) = vtnr_from_tty(c.tty) else {
            return invalid_args(format!(
                "Cannot determine VT number from virtual console TTY {}",
                c.tty
            ));
        };
        if c.vtnr == 0 {
            c.vtnr = v;
        } else if c.vtnr != v {
            return invalid_args("Specified TTY and VT number do not match");
        }
    } else if tty_is_console(c.tty) {
        if seat.is_some() && seat != m.seat0 {
            return invalid_args("Console TTY specified but seat is not seat0");
        }
        seat = m.seat0;
        if c.vtnr != 0 {
            return invalid_args("Console TTY specified but VT number is not 0");
        }
    }

    if let Some(seat) = seat {
        if seat_has_vts(m, seat) {
            if !vtnr_is_valid(c.vtnr) {
                return invalid_args("VT number out of range");
            }
        } else if c.vtnr != 0 {
            return invalid_args("Seat has no VTs but VT number not 0");
        }
    }

    let session = manager_create_session(
        m,
        SessionParameters {
            uid: c.uid,
            leader,
            service: Some(c.service),
            type_,
            class,
            desktop: Some(c.desktop),
            seat,
            vtnr: c.vtnr,
            tty: Some(c.tty),
            display: Some(c.display),
            remote: c.remote,
            remote_user: Some(c.remote_user),
            remote_host: Some(c.remote_host),
            extra_device_access: Vec::new(),
        },
    )
    .map_err(|e| match e {
        Errno::EBUSY => Error::new(
            BUS_ERROR_SESSION_BUSY,
            "Already running in a session or user slice",
        ),
        Errno::EADDRNOTAVAIL => Error::new(
            BUS_ERROR_SESSION_BUSY,
            "Virtual terminal already occupied by a session",
        ),
        Errno::EUSERS => Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            format!(
                "Maximum number of sessions ({}) reached, refusing further sessions.",
                m.sessions_max
            ),
        ),
        e => e.into(),
    })?;

    let r = (|| -> BusResult {
        message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sv)"))?;
        session_start(m, session, Some(message))?;
        message.exit_container()?;
        m[session].create_message = Some(message.clone());

        // This answers right away only if there is nothing to wait for. Otherwise the end of the last job does.
        Ok(session_send_create_reply(m, session, None)?)
    })();
    if r.is_err() {
        session_add_to_gc_queue(m, session);
    }
    r
}

fn method_create_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    type Rest<'a> = (&'a str, u32, &'a str, &'a str, bool, &'a str, &'a str);
    let (uid, leader_pid, service, type_, class, desktop) =
        message.read_args::<(u32, u32, &str, &str, &str, &str)>()?;
    let (cseat, vtnr, tty, display, remote, remote_user, remote_host) =
        message.read_args::<Rest<'_>>()?;

    if !uid_is_valid(uid) {
        return invalid_args("Invalid UID");
    }
    let leader = match leader_pid as libc::pid_t {
        0 => bus_query_sender_pidref(message),
        ..0 => return invalid_args("Leader PID is not valid"),
        pid => pidref_set_pid(pid).map_err(Into::into),
    };
    let c = CreateSession {
        uid,
        service,
        type_,
        class,
        desktop,
        cseat,
        vtnr,
        tty,
        display,
        remote,
        remote_user,
        remote_host,
    };
    manager_create_session_by_bus(m, message, leader, c)
}

fn method_create_session_pidfd(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    type Rest<'a> = (&'a str, u32, &'a str, &'a str, bool, &'a str, &'a str, u64);
    let (uid, leader_fd, service, type_, class, desktop) =
        message.read_args::<(u32, BorrowedFd<'_>, &str, &str, &str, &str)>()?;
    let (cseat, vtnr, tty, display, remote, remote_user, remote_host, flags) =
        message.read_args::<Rest<'_>>()?;

    if !uid_is_valid(uid) {
        return invalid_args("Invalid UID");
    }
    if flags != 0 {
        return invalid_args("Flags must be zero.");
    }
    let c = CreateSession {
        uid,
        service,
        type_,
        class,
        desktop,
        cseat,
        vtnr,
        tty,
        display,
        remote,
        remote_user,
        remote_host,
    };
    manager_create_session_by_bus(
        m,
        message,
        pidref_set_pidfd(leader_fd).map_err(Into::into),
        c,
    )
}

fn method_release_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = session_by_name(m, message)?;
    if get_sender_session(m, Some(message), false)? != session {
        let message = "Refused to release session, since it doesn't match the one of the client";
        return Err(Error::new(SD_BUS_ERROR_ACCESS_DENIED, message));
    }
    session_release(m, session)?;
    reply(message, &())
}

fn method_activate_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = session_by_name(m, message)?;
    bus_session_method_activate(m, session, message)
}

fn method_activate_session_on_seat(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let (session_name, seat_name): (&str, &str) = message.read_args()?;
    let session = manager_get_session_from_creds(m, Some(message), session_name)?;
    let seat = manager_get_seat_from_creds(m, Some(message), seat_name)?;
    if m[session].seat != Some(seat) {
        let message = format!("Session {session_name} not on seat {seat_name}");
        return Err(Error::new(BUS_ERROR_SESSION_NOT_ON_SEAT, message));
    }
    bus_session_method_activate(m, session, message)
}

fn method_lock_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = session_by_name(m, message)?;
    bus_session_method_lock(m, session, message)
}

fn method_lock_sessions(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    if !bus_verify_polkit_async(m, message, "org.freedesktop.login1.lock-sessions", &[])? {
        return Ok(());
    }
    session_send_lock_all(m, message.member() == Some("LockSessions"))?;
    reply(message, &())
}

fn method_kill_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = session_by_name(m, message)?;
    bus_session_method_kill(m, session, message)
}

fn method_kill_user(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let user = user_by_uid(m, message)?;
    bus_user_method_kill(m, user, message)
}

fn method_terminate_session(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let session = session_by_name(m, message)?;
    bus_session_method_terminate(m, session, message)
}

fn method_terminate_user(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let user = user_by_uid(m, message)?;
    bus_user_method_terminate(m, user, message)
}

fn method_terminate_seat(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let seat = manager_get_seat_from_creds(m, Some(message), message.read()?)?;
    bus_seat_method_terminate(m, seat, message)
}

/// For the methods from before there was a flag in the header of messages, which have it as an argument.
fn verify_polkit_interactive(
    m: &mut Manager,
    message: &Message,
    action: &str,
    interactive: bool,
) -> BusResult<bool> {
    let flags = if interactive {
        PolkitFlags::ALLOW_INTERACTIVE
    } else {
        PolkitFlags::empty()
    };
    Ok(bus_verify_polkit_async_full(m, message, action, &[], None, flags)?.is_some())
}

fn method_set_user_linger(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let (mut uid, enable, interactive): (u32, bool, bool) = message.read_args()?;

    let mask = SD_BUS_CREDS_EUID | SD_BUS_CREDS_OWNER_UID | SD_BUS_CREDS_AUGMENT;
    let creds = message.query_sender_creds(mask)?;
    if !uid_is_valid(uid) {
        uid = creds.owner_uid()?;
    }
    // The owner is found out in a way that is racy, which is not good enough to grant anything.
    let auth_uid = creds.euid()?;
    let pw = getpwuid_malloc(uid)?;

    let action = if uid == auth_uid {
        "org.freedesktop.login1.set-self-linger"
    } else {
        "org.freedesktop.login1.set-user-linger"
    };
    if !verify_polkit_interactive(m, message, action, interactive)? {
        return Ok(());
    }

    let _ = mkdir_p_label("/var/lib/systemd", 0o755);
    mkdir_safe_label(
        "/var/lib/systemd/linger",
        0o755,
        0,
        0,
        MkdirFlags::WARN_MODE,
    )?;
    let path = format!("/var/lib/systemd/linger/{}", cescape(&pw.name));

    if enable {
        touch(&path)?;
        if let Ok(u) = manager_add_user_by_uid(m, uid) {
            user_send_changed(m, u, &["Linger"]);
            user_start(m, u).inspect_err(|_| user_add_to_gc_queue(m, u))?;
        }
    } else {
        match unlink(path.as_str()) {
            Ok(()) | Err(Errno::ENOENT) => (),
            Err(e) => return Err(e.into()),
        }
        if let Some(u) = m.users.find(&uid) {
            // Unless a session keeps the user here that is the end.
            m[u].gc_mode = UserGCMode::ByPin;
            user_add_to_gc_queue(m, u);
            user_send_changed(m, u, &["Linger"]);
        }
    }
    reply(message, &())
}

// Devices of seats

fn trigger_device(parent: Option<&SdDevice>) {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    if let Some(parent) = parent {
        e.add_match_parent(parent);
    }
    for d in e.devices() {
        if let Err(e) = d.trigger(DeviceAction::Change) {
            log_device_debug_errno!(&d, e, "Failed to trigger device, ignoring");
        }
    }
}

fn attach_device(seat: &str, sysfs: &str) -> BusResult {
    let d = SdDevice::new_from_syspath(sysfs).map_err(|e| {
        Error::from_errno(
            e,
            format!(
                "Failed to open device '{sysfs}': {}",
                sd_basic::errno::strerror(e)
            ),
        )
    })?;
    let enodev = |message| Error::from_errno(Errno::ENODEV, message);
    if !d.has_current_tag("seat") {
        return Err(enodev(format!("Device '{sysfs}' lacks 'seat' udev tag.")));
    }
    let id_for_seat = d.property_value("ID_FOR_SEAT").map_err(|_missing| {
        enodev(format!(
            "Device '{sysfs}' lacks 'ID_FOR_SEAT' udev property."
        ))
    })?;

    write_string_file(
        &format!("/etc/udev/rules.d/72-seat-{id_for_seat}.rules"),
        &format!("TAG==\"seat\", ENV{{ID_FOR_SEAT}}==\"{id_for_seat}\", ENV{{ID_SEAT}}=\"{seat}\""),
        WriteStringFileFlags::CREATE
            | WriteStringFileFlags::ATOMIC
            | WriteStringFileFlags::MKDIR_0755
            | WriteStringFileFlags::LABEL,
    )?;
    trigger_device(Some(&d));
    Ok(())
}

fn flush_devices() {
    const RULES: &str = "/etc/udev/rules.d";
    match std::fs::read_dir(RULES) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => drop(log_warning_errno!(
            sd_basic::errno::errno_of(&e),
            "Failed to open {RULES}"
        )),
        Ok(d) => {
            for de in d.flatten() {
                let name = de.file_name();
                let name = name.to_string_lossy();
                if !de.file_type().is_ok_and(|t| t.is_file())
                    || !name.starts_with("72-seat-")
                    || !name.ends_with(".rules")
                {
                    continue;
                }
                if let Err(e) = std::fs::remove_file(de.path()) {
                    log_warning_errno!(sd_basic::errno::errno_of(&e), "Failed to unlink {name}");
                }
            }
        }
    }
    trigger_device(None);
}

fn method_attach_device(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let (seat, sysfs, interactive): (&str, &str, bool) = message.read_args()?;
    if !path_is_normalized(sysfs) {
        return invalid_args(format!("Path {sysfs} is not normalized"));
    }
    if path_startswith(sysfs, "/sys").is_none() {
        return invalid_args(format!("Path {sysfs} is not in /sys"));
    }

    let seat = if seat_is_self(seat) || seat_is_auto(seat) {
        m[manager_get_seat_from_creds(m, Some(message), seat)?]
            .id
            .clone()
    } else if seat_name_is_valid(seat) {
        // It is the device that makes it one, so it need not exist yet.
        seat.to_owned()
    } else {
        return invalid_args(format!("Seat name {seat} is not valid"));
    };

    if !verify_polkit_interactive(
        m,
        message,
        "org.freedesktop.login1.attach-device",
        interactive,
    )? {
        return Ok(());
    }
    attach_device(&seat, sysfs)?;
    reply(message, &())
}

fn method_flush_devices(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    if !verify_polkit_interactive(
        m,
        message,
        "org.freedesktop.login1.flush-devices",
        message.read()?,
    )? {
        return Ok(());
    }
    flush_devices();
    reply(message, &())
}

// Shutdown and sleep

fn bus_manager_log_shutdown(m: &Manager, a: &HandleActionData) {
    let message = a.message.unwrap_or("System is shutting down");
    let id = a.message_id.unwrap_or(SD_MESSAGE_SHUTDOWN);
    let wall_message = m
        .wall_message
        .as_ref()
        .map(|w| format!(" ({w})"))
        .unwrap_or_default();
    match a.log_verb {
        Some(verb) => {
            log_struct!(LOG_NOTICE, ["MESSAGE_ID" => id, "SHUTDOWN" => verb], "{message}{wall_message}.");
        }
        None => log_struct!(LOG_NOTICE, ["MESSAGE_ID" => id], "{message}{wall_message}."),
    }
}

/// The lid counts for nothing until then. It is a while after each start and resume, since displays take their time to
/// show up.
pub fn manager_set_lid_switch_ignore(m: &mut Manager, until: Usec) -> Result {
    if until <= now(libc::CLOCK_MONOTONIC) {
        return Ok(());
    }
    if let Some(source) = m.lid_switch_ignore_event_source {
        if until <= m.daemon.event.time(source)? {
            return Ok(());
        }
        return m.daemon.event.set_time(source, until);
    }
    let handler = Rc::new(|m: &mut Manager, _, _| {
        let mut source = m.lid_switch_ignore_event_source.take();
        m.daemon.event.drop_source(&mut source);
        Ok(())
    });
    m.lid_switch_ignore_event_source = Some(m.daemon.event.add_time(
        libc::CLOCK_MONOTONIC,
        until,
        0,
        handler,
    )?);
    Ok(())
}

fn send_prepare_for(m: &Manager, a: &HandleActionData, active: bool) {
    if a.inhibit_what.is_empty() {
        return;
    }
    let shutdown = a.inhibit_what == InhibitWhat::SHUTDOWN;
    let Ok(bus) = m.bus() else { return };
    let (path, interface) = ("/org/freedesktop/login1", "org.freedesktop.login1.Manager");

    // The new signal comes first, for those who wait for it to know from the old one that there is none.
    if shutdown {
        let metadata = [DictEntry("type", Variant(a.handle.as_str()))];
        if let Err(e) = bus.emit_signal(
            path,
            interface,
            "PrepareForShutdownWithMetadata",
            &(active, metadata),
        ) {
            log_debug_errno!(e, "Failed to emit PrepareForShutdownWithMetadata()");
        }
    }
    let member = if shutdown {
        "PrepareForShutdown"
    } else {
        "PrepareForSleep"
    };
    if let Err(e) = bus.emit_signal(path, interface, member, &(active,)) {
        log_debug_errno!(e, "Failed to emit PrepareForShutdown()");
    }
}

fn read_job(reply: &Message) -> BusResult<String> {
    Ok(reply.read::<ObjectPath<'_>>()?.as_str().to_owned())
}

fn execute_shutdown_or_sleep(m: &mut Manager, a: &'static HandleActionData) -> BusResult {
    debug_assert!(m.action_job.is_none(), "one operation at a time");
    if a.inhibit_what == InhibitWhat::SHUTDOWN {
        bus_manager_log_shutdown(m, a);
    }

    let r = m
        .bus()
        .map_err(Error::from)
        .and_then(|bus| {
            bus_call_method(
                &bus,
                &BUS_SYSTEMD_MGR,
                "StartUnit",
                &(a.target, "replace-irreversibly"),
            )
        })
        .and_then(|reply| read_job(&reply));
    match r {
        Ok(job) => m.action_job = Some(job),
        Err(e) => {
            // Locks may be taken again.
            send_prepare_for(m, a, false);
            return Err(e);
        }
    }

    // Until the job is done no other operation is accepted, and then this says what it was.
    m.delayed_action = Some(a);

    let until = usec_add(now(libc::CLOCK_MONOTONIC), m.holdoff_timeout_usec);
    let _ = manager_set_lid_switch_ignore(m, until);
    Ok(())
}

/// Returns whether there was something to do.
pub fn manager_dispatch_delayed(m: &mut Manager, timeout: bool) -> bool {
    let Some(a) = m.delayed_action.filter(|_| m.action_job.is_none()) else {
        return false;
    };

    if let Some(i) = manager_is_inhibited(
        m,
        a.inhibit_what,
        ManagerIsInhibitedFlags::CHECK_DELAY,
        UID_INVALID,
    ) {
        if !timeout {
            return false;
        }
        let offending = &m[i.offending];
        log_notice!(
            "Delay lock is active ({}) but inhibitor timeout is reached.",
            describe_uid_pid(offending.uid, &offending.pid)
        );
    }

    if let Err(e) = execute_shutdown_or_sleep(m, a) {
        log_warning!(
            "Error during inhibitor-delayed operation (already returned success to client): {}",
            e.bus_error_message()
        );
        m.delayed_action = None;
    }
    true
}

fn delay_shutdown_or_sleep(m: &mut Manager, a: &'static HandleActionData) -> Result {
    let until = usec_add(
        m.daemon.event.now(libc::CLOCK_MONOTONIC),
        m.inhibit_delay_max,
    );
    let handler = Rc::new(|m: &mut Manager, _, _| {
        manager_dispatch_delayed(m, true);
        Ok(())
    });
    timer::reset_time(
        m,
        |m| &mut m.inhibit_timeout_source,
        libc::CLOCK_MONOTONIC,
        until,
        handler,
        "inhibit-timeout",
    )
    .map_err(|e| log_error_errno!(e, "Failed to reset timer event source for inhibit timeout"))?;
    m.delayed_action = Some(a);
    Ok(())
}

pub fn cancel_delayed_action(m: &mut Manager) {
    if let Some(source) = m.inhibit_timeout_source {
        let _ = m.daemon.event.set_enabled(source, Enabled::Off);
    }
    // If there is a job already it goes on, and its end needs to know what it was.
    if m.action_job.is_none() {
        m.delayed_action = None;
    }
}

pub fn bus_manager_shutdown_or_sleep_now_or_later(
    m: &mut Manager,
    a: &'static HandleActionData,
) -> BusResult {
    let load_state = unit_load_state(&m.bus()?, a.target)?;
    if load_state != "loaded" {
        log_notice!("Unit {} is {load_state}, refusing operation.", a.target);
        return Err(Errno::EACCES.into());
    }

    send_prepare_for(m, a, true);

    let delayed = m.inhibit_delay_max > 0
        && !a.inhibit_what.is_empty()
        && manager_is_inhibited(
            m,
            a.inhibit_what,
            ManagerIsInhibitedFlags::CHECK_DELAY,
            UID_INVALID,
        )
        .is_some();
    if delayed {
        Ok(delay_shutdown_or_sleep(m, a)?)
    } else {
        execute_shutdown_or_sleep(m, a)
    }
}

fn sender_uid_and_tty(message: &Message) -> Option<(Result<u32>, Option<String>)> {
    let mask = SD_BUS_CREDS_AUGMENT | SD_BUS_CREDS_TTY | SD_BUS_CREDS_UID;
    let creds = message.query_sender_creds(mask).ok()?;
    Some((creds.uid(), creds.tty().ok().map(str::to_owned)))
}

fn setup_wall_message_timer(m: &mut Manager, message: &Message) -> Result {
    if let Some((uid, tty)) = sender_uid_and_tty(message) {
        if let Ok(uid) = uid {
            m.scheduled_shutdown_uid = uid;
        }
        m.scheduled_shutdown_tty = tty;
    }
    manager_setup_wall_message_timer(m)
}

/// Why the system cannot sleep that way.
fn sleep_not_supported(a: &HandleActionData, support: SleepSupport) -> Error {
    let verb = a.sleep_operation.map_or("", |o| o.as_str());
    let message = match support {
        SleepSupport::Supported => String::new(),
        SleepSupport::Disabled => format!("Sleep verb '{verb}' is disabled by config"),
        SleepSupport::NotConfigured
        | SleepSupport::StateOrModeNotSupported
        | SleepSupport::AlarmNotSupported => {
            format!(
                "Sleep verb '{verb}' is not configured or configuration is not supported by kernel"
            )
        }
        SleepSupport::ResumeNotSupported => {
            "Not running on EFI and resume= is not set, or noresume is set. \
                                             No available method to resume from hibernation"
                .into()
        }
        SleepSupport::ResumeDeviceMissing => {
            "Specified resume device is missing or is not an active swap device".into()
        }
        SleepSupport::ResumeMisconfigured => {
            "Invalid resume config: resume= is not populated yet resume_offset= is".into()
        }
        SleepSupport::NotEnoughSwapSpace => {
            "Not enough suitable swap space for hibernation available on \
                                             compatible block devices and file systems"
                .into()
        }
    };
    Error::new(BUS_ERROR_SLEEP_VERB_NOT_SUPPORTED, message)
}

fn method_do_shutdown_or_sleep(
    m: &mut Manager,
    message: &Message,
    action: HandleAction,
    with_flags: bool,
) -> BusResult {
    let flags = if with_flags {
        let flags: u64 = message.read()?;
        if flags & !SD_LOGIND_SHUTDOWN_AND_SLEEP_FLAGS_PUBLIC != 0 {
            return invalid_args("Invalid flags parameter");
        }
        let both = SD_LOGIND_REBOOT_VIA_KEXEC | SD_LOGIND_SOFT_REBOOT;
        if flags & both == both {
            return invalid_args(
                "Both reboot via kexec and soft reboot selected, which is not supported",
            );
        }
        if action != HandleAction::Reboot {
            if flags & SD_LOGIND_REBOOT_VIA_KEXEC != 0 {
                return invalid_args(
                    "Reboot via kexec option is only applicable with reboot operations",
                );
            }
            if flags & (SD_LOGIND_SOFT_REBOOT | SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP) != 0 {
                return invalid_args(
                    "Soft reboot option is only applicable with reboot operations",
                );
            }
        }
        flags
    } else if message.read::<bool>()? {
        SD_LOGIND_INTERACTIVE
    } else {
        0
    };

    let soft_reboot = flags & SD_LOGIND_SOFT_REBOOT != 0
        || flags & SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP != 0
            && path_is_os_tree("/run/nextroot") == Ok(true);
    let wanted = if soft_reboot {
        HandleAction::SoftReboot
    } else if flags & SD_LOGIND_REBOOT_VIA_KEXEC != 0 && kexec_loaded() {
        HandleAction::Kexec
    } else if action == HandleAction::Sleep {
        handle_action_sleep_select(m).ok_or_else(|| {
            Error::new(
                BUS_ERROR_SLEEP_VERB_NOT_SUPPORTED,
                "None of the configured sleep operations are supported",
            )
        })?
    } else {
        action
    };
    let a = handle_action_lookup(wanted).ok_or(Errno::EINVAL)?;
    if action != HandleAction::Sleep
        && let Some(operation) = a.sleep_operation
    {
        let support = sleep_supported_full(operation)?;
        if support != SleepSupport::Supported {
            return Err(sleep_not_supported(a, support));
        }
    }

    if !manager_verify_shutdown_creds(m, Caller::Bus(message), a, flags)? {
        return Ok(());
    }

    let caller = bus_query_sender_pidref(message).unwrap_or(PidRef::NULL);
    log_shutdown_caller(&caller, a.handle.as_str());

    if let Some(delayed) = m.delayed_action {
        let message = format!(
            "Action {} already in progress, refusing requested {} operation.",
            delayed.handle, a.handle
        );
        return Err(Error::new(BUS_ERROR_OPERATION_IN_PROGRESS, message));
    }

    bus_manager_shutdown_or_sleep_now_or_later(m, a)?;

    // In case this comes before the time of a scheduled one. Nobody has to log in anymore then.
    m.unlink_nologin = false;
    manager_reset_scheduled_shutdown(m);

    m.scheduled_shutdown_timeout = 0;
    m.scheduled_shutdown_action = Some(action);
    let _ = setup_wall_message_timer(m, message);

    reply(message, &())
}

macro_rules! shutdown_methods {
    ($($method:ident $can_method:ident $action:ident;)*) => {$(
        fn $method(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
            // "Sleep" is new enough to only exist with flags.
            let with_flags = HandleAction::$action == HandleAction::Sleep
                || message.member().is_some_and(|member| member.ends_with("WithFlags"));
            method_do_shutdown_or_sleep(m, message, HandleAction::$action, with_flags)
        }
        fn $can_method(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
            method_can_shutdown_or_sleep(m, message, HandleAction::$action)
        }
    )*};
}

shutdown_methods! {
    method_poweroff method_can_poweroff Poweroff;
    method_reboot method_can_reboot Reboot;
    method_halt method_can_halt Halt;
    method_suspend method_can_suspend Suspend;
    method_hibernate method_can_hibernate Hibernate;
    method_hybrid_sleep method_can_hybrid_sleep HybridSleep;
    method_suspend_then_hibernate method_can_suspend_then_hibernate SuspendThenHibernate;
    method_sleep method_can_sleep Sleep;
}

fn update_schedule_file(m: &Manager) -> Result {
    mkdir_parents_label(SHUTDOWN_SCHEDULE_FILE, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create shutdown subdirectory"))?;
    let (mut f, temp_path) = fopen_temporary(SHUTDOWN_SCHEDULE_FILE)
        .map_err(|e| log_error_errno!(e, "Failed to save information about scheduled shutdowns"))?;
    let _ = fchmod(&f, Mode::from_bits_truncate(0o644));

    let mut text = String::new();
    if m.scheduled_shutdown_timeout != USEC_INFINITY {
        text += &format!("USEC={}\n", m.scheduled_shutdown_timeout);
    }
    text += &format!("WARN_WALL={}\n", one_zero(m.wall_messages));
    text += &format!(
        "MODE={}\n",
        m.scheduled_shutdown_action.map_or("", HandleAction::as_str)
    );
    text += &format!("UID={}\n", m.scheduled_shutdown_uid);
    if let Some(tty) = &m.scheduled_shutdown_tty {
        text += &format!("TTY={tty}\n");
    }
    if let Some(wall_message) = m.wall_message.as_deref().filter(|w| !w.is_empty()) {
        text += &format!("WALL_MESSAGE={}\n", xescape(wall_message, " "));
    }

    let r = f
        .write_all(text.as_bytes())
        .and_then(|()| std::fs::rename(&temp_path, SHUTDOWN_SCHEDULE_FILE));
    r.map_err(|e| {
        let _ = unlink(SHUTDOWN_SCHEDULE_FILE);
        let _ = unlink(temp_path.as_str());
        let e = sd_basic::errno::errno_of(&e);
        log_error_errno!(e, "Failed to write information about scheduled shutdowns")
    })
}

fn manager_scheduled_shutdown_handler(m: &mut Manager) -> Result {
    let a = m
        .scheduled_shutdown_action
        .and_then(handle_action_lookup)
        .ok_or(Errno::EINVAL)?;

    let r = if m.delayed_action.is_some() {
        log_error!(
            "Scheduled shutdown to {} failed: shutdown or sleep operation already in progress.",
            a.target
        );
        Err(Errno::EALREADY)
    } else if m.shutdown_dry_run {
        // Without waiting for those who delay it, else other operations would be refused for some seconds after the
        // last message to everybody.
        bus_manager_log_shutdown(m, a);
        log_info!("Running in dry run, suppressing action.");
        manager_reset_scheduled_shutdown(m);
        return Ok(());
    } else {
        bus_manager_shutdown_or_sleep_now_or_later(m, a)
            .map_err(|e| log_error_errno!(e.errno(), "Scheduled shutdown to {} failed", a.target))
    };
    if r.is_err() {
        manager_reset_scheduled_shutdown(m);
    }
    r
}

fn manager_setup_shutdown_timers(m: &mut Manager) -> Result {
    let timeout = m.scheduled_shutdown_timeout;
    let shutdown = Rc::new(|m: &mut Manager, _, _| manager_scheduled_shutdown_handler(m));
    let nologin = Rc::new(|m: &mut Manager, _, _| {
        log_info!("Creating /run/nologin, blocking further logins...");
        m.unlink_nologin = create_shutdown_run_nologin_or_warn().is_ok();
        Ok(())
    });
    timer::reset_time(
        m,
        |m| &mut m.scheduled_shutdown_timeout_source,
        libc::CLOCK_REALTIME,
        timeout,
        shutdown,
        "scheduled-shutdown-timeout",
    )
    .and_then(|()| {
        // Nobody has to log in for the last five minutes.
        let nologin_timeout = timeout.saturating_sub(5 * USEC_PER_MINUTE);
        timer::reset_time(
            m,
            |m| &mut m.nologin_timeout_source,
            libc::CLOCK_REALTIME,
            nologin_timeout,
            nologin,
            "nologin-timeout",
        )
    })
    .inspect_err(|_| {
        for mut source in [
            m.scheduled_shutdown_timeout_source.take(),
            m.nologin_timeout_source.take(),
        ] {
            m.daemon.event.drop_source(&mut source);
        }
    })
}

pub fn manager_load_scheduled_shutdown(m: &mut Manager) {
    let r = parse_env_file(
        SHUTDOWN_SCHEDULE_FILE,
        ["USEC", "WARN_WALL", "MODE", "WALL_MESSAGE", "UID", "TTY"],
    );

    // This deletes the file.
    manager_reset_scheduled_shutdown(m);

    let [usec, warn_wall, mode, wall_message, uid, tty] = match r {
        Ok(values) => values,
        Err(Errno::ENOENT) => return,
        Err(e) => {
            log_debug_errno!(e, "Failed to parse {SHUTDOWN_SCHEDULE_FILE}");
            return;
        }
    };
    let Some(handle) = mode.as_deref().and_then(HandleAction::from_string) else {
        log_debug!(
            "Failed to parse scheduled shutdown type: {}",
            mode.unwrap_or_default()
        );
        return;
    };
    let Some(usec) = usec else {
        log_debug!("USEC is required");
        return;
    };
    let Ok(usec) = deserialize_usec(&usec) else {
        return;
    };
    m.scheduled_shutdown_timeout = usec;
    m.scheduled_shutdown_action = Some(handle);

    if let Some(warn_wall) = warn_wall {
        match parse_boolean(&warn_wall) {
            Ok(b) => m.wall_messages = b,
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse enabling wall messages");
            }
        }
    }
    if let Some(wall_message) = wall_message {
        match cunescape(&wall_message, UnescapeFlags::empty()) {
            Ok(unescaped) => m.wall_message = Some(unescaped),
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse wall message: {wall_message}");
            }
        }
    }
    if let Some(uid) = uid {
        match parse_uid(&uid) {
            Ok(uid) => m.scheduled_shutdown_uid = uid,
            Err(e) => {
                log_debug_errno_field!(e, "Failed to parse wall uid: {uid}");
            }
        }
    }
    m.scheduled_shutdown_tty = tty;

    if manager_setup_shutdown_timers(m).is_err() {
        manager_reset_scheduled_shutdown(m);
        return;
    }
    let _ = manager_setup_wall_message_timer(m);
    let _ = update_schedule_file(m);
}

fn method_schedule_shutdown(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let (type_, mut elapse): (&str, Usec) = message.read_args()?;
    let (type_, dry_run) = type_
        .strip_prefix("dry-")
        .map_or((type_, false), |t| (t, true));

    let Some(handle) = HandleAction::from_string(type_).filter(|h| h.is_shutdown()) else {
        return invalid_args(format!("Unsupported shutdown type: {type_}"));
    };
    let a = handle_action_lookup(handle).ok_or(Errno::EINVAL)?;
    if !manager_verify_shutdown_creds(m, Caller::Bus(message), a, 0)? {
        return Ok(());
    }

    if elapse == USEC_INFINITY {
        let now = now(libc::CLOCK_REALTIME);
        elapse = match &m.maintenance_time {
            Some(spec) => match calendar_spec_next_usec(spec, now) {
                Ok(elapse) => elapse,
                Err(Errno::ENOENT) => {
                    return Err(Error::new(
                        BUS_ERROR_DESIGNATED_MAINTENANCE_TIME_NOT_SCHEDULED,
                        "No upcoming maintenance window scheduled",
                    ));
                }
                Err(e) => {
                    let message = format!(
                        "Failed to determine next maintenance window: {}",
                        sd_basic::errno::strerror(e)
                    );
                    return Err(Error::from_errno(e, message));
                }
            },
            // What the good old shutdown command has as its default.
            None => usec_add(now, USEC_PER_MINUTE),
        };
        if m.maintenance_time.is_some() {
            log_info!(
                "Scheduled {type_} at maintenance window {}",
                format_timestamp(elapse).unwrap_or_default()
            );
        }
    }

    m.scheduled_shutdown_action = Some(handle);
    m.shutdown_dry_run = dry_run;
    m.scheduled_shutdown_timeout = elapse;

    manager_setup_shutdown_timers(m)?;
    if let Err(e) = setup_wall_message_timer(m, message).and_then(|()| update_schedule_file(m)) {
        manager_reset_scheduled_shutdown(m);
        return Err(e.into());
    }
    manager_send_changed(m, &["ScheduledShutdown"]);
    reply(message, &())
}

fn method_cancel_scheduled_shutdown(
    m: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    let Some(action) = m
        .scheduled_shutdown_action
        .filter(|a| *a != HandleAction::Ignore)
    else {
        return reply(message, &(false,));
    };
    let Some(a) = handle_action_lookup(action).filter(|a| !a.polkit_action.is_empty()) else {
        return Err(Error::new(
            SD_BUS_ERROR_AUTH_FAILED,
            "Unsupported shutdown type",
        ));
    };
    if !bus_verify_polkit_async(m, message, a.polkit_action, &[])? {
        return Ok(());
    }

    if m.wall_messages {
        let (uid, tty) = sender_uid_and_tty(message).unwrap_or((Ok(0), None));
        let username = uid_to_name(uid.unwrap_or(0));
        log_struct!(
            LOG_INFO,
            ["ACTION" => a.handle, "MESSAGE_ID" => SD_MESSAGE_SHUTDOWN_CANCELED, "OPERATOR" => username],
            "System shutdown has been cancelled"
        );
        let mut filter = logind_wall_tty_filter(m);
        let _ = wall(
            "System shutdown has been cancelled",
            Some(&username),
            tty.as_deref(),
            Some(&mut filter),
        );
    }

    cancel_delayed_action(m);
    manager_reset_scheduled_shutdown(m);
    reply(message, &(true,))
}

fn method_can_shutdown_or_sleep(
    m: &mut Manager,
    message: &Message,
    action: HandleAction,
) -> BusResult {
    let na = |result: &str| reply(message, &(result,));

    let wanted = if action == HandleAction::Sleep {
        match handle_action_sleep_select(m) {
            Some(selected) => selected,
            None => return na("na"),
        }
    } else {
        action
    };
    let a = handle_action_lookup(wanted).ok_or(Errno::EINVAL)?;
    if action != HandleAction::Sleep
        && let Some(operation) = a.sleep_operation
    {
        match sleep_supported_full(operation)? {
            SleepSupport::Supported => (),
            SleepSupport::Disabled => return na("no"),
            _ => return na("na"),
        }
    }

    let uid = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;
    let multiple_sessions = manager_have_multiple_sessions(m, uid);
    let blocked =
        manager_is_inhibited(m, a.inhibit_what, ManagerIsInhibitedFlags::empty(), uid).is_some();

    // For "Sleep" that is part of the selection.
    if action != HandleAction::Sleep && unit_load_state(&m.bus()?, a.target)? != "loaded" {
        return na("no");
    }

    let mut result = test_polkit(message, a.polkit_action)?;
    if multiple_sessions {
        result = match (
            test_polkit(message, a.polkit_action_multiple_sessions)?,
            result,
        ) {
            ("yes", result) => result,
            ("challenge", "yes") => "challenge",
            ("challenge", result) => result,
            _ => "no",
        };
    }
    if blocked {
        result = match (
            test_polkit(message, a.polkit_action_ignore_inhibit)?,
            result,
        ) {
            ("challenge", "yes") => "inhibited",
            ("no", "yes") => "inhibitor-blocked",
            ("no", "challenge") => "challenge-inhibitor-blocked",
            // Where the operation is not possible at once the inhibitor makes no difference.
            (_, result) => result,
        };
    }
    reply(message, &(result,))
}

fn wall_message_validate(wall_message: &str) -> BusResult {
    if wall_message.len() > WALL_MESSAGE_MAX {
        return invalid_args(format!(
            "Wall message too long, maximum permitted length is {WALL_MESSAGE_MAX} characters."
        ));
    }
    if string_has_cc(wall_message, "\n\t") {
        return invalid_args("Wall message contains control characters, refusing.");
    }
    Ok(())
}

fn method_set_wall_message(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let (wall_message, enable_wall_messages): (&str, bool) = message.read_args()?;
    wall_message_validate(wall_message)?;

    // Nobody has to be asked if there is nothing to do.
    let wall_message = Some(wall_message).filter(|w| !w.is_empty());
    if m.wall_message.as_deref() != wall_message || m.wall_messages != enable_wall_messages {
        if !bus_verify_polkit_async(m, message, "org.freedesktop.login1.set-wall-message", &[])? {
            return Ok(());
        }
        m.wall_message = wall_message.map(Into::into);
        m.wall_messages = enable_wall_messages;
    }
    reply(message, &())
}

/// The name of the action for one kind of lock.
fn inhibit_polkit_action(w: InhibitWhat, mode: InhibitMode) -> &'static str {
    match (w, mode) {
        (InhibitWhat::SHUTDOWN, InhibitMode::Delay) => {
            "org.freedesktop.login1.inhibit-delay-shutdown"
        }
        (InhibitWhat::SHUTDOWN, _) => "org.freedesktop.login1.inhibit-block-shutdown",
        (InhibitWhat::SLEEP, InhibitMode::Delay) => "org.freedesktop.login1.inhibit-delay-sleep",
        (InhibitWhat::SLEEP, _) => "org.freedesktop.login1.inhibit-block-sleep",
        (InhibitWhat::IDLE, _) => "org.freedesktop.login1.inhibit-block-idle",
        (InhibitWhat::HANDLE_POWER_KEY, _) => "org.freedesktop.login1.inhibit-handle-power-key",
        (InhibitWhat::HANDLE_SUSPEND_KEY, _) => "org.freedesktop.login1.inhibit-handle-suspend-key",
        (InhibitWhat::HANDLE_REBOOT_KEY, _) => "org.freedesktop.login1.inhibit-handle-reboot-key",
        (InhibitWhat::HANDLE_HIBERNATE_KEY, _) => {
            "org.freedesktop.login1.inhibit-handle-hibernate-key"
        }
        _ => "org.freedesktop.login1.inhibit-handle-lid-switch",
    }
}

fn method_inhibit(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let (what, who, why, mode): (&str, &str, &str, &str) = message.read_args()?;
    let Some(w) = inhibit_what_from_string(what)
        .ok()
        .filter(|w| !w.is_empty())
    else {
        return invalid_args(format!("Invalid what specification {what}"));
    };
    let Some(mm) = InhibitMode::from_string(mode) else {
        return invalid_args(format!("Invalid mode specification {mode}"));
    };
    if mm == InhibitMode::Delay && !(w - (InhibitWhat::SHUTDOWN | InhibitWhat::SLEEP)).is_empty() {
        return invalid_args("Delay inhibitors only supported for shutdown and sleep");
    }
    // It is too late for that already.
    if m.delayed_action
        .is_some_and(|a| a.inhibit_what.intersects(w))
    {
        return Err(Error::new(
            BUS_ERROR_OPERATION_IN_PROGRESS,
            "The operation inhibition has been requested for is already running",
        ));
    }

    for v in w.iter() {
        match bus_verify_polkit_async(m, message, inhibit_polkit_action(v, mm), &[]) {
            Ok(true) => (),
            Ok(false) => return Ok(()),
            // There is an answer already, but to the question for one of the others.
            Err(e) if v != w && e.errno() == Errno::EBUSY => (),
            Err(e) => return Err(e),
        }
    }

    let creds =
        message.query_sender_creds(SD_BUS_CREDS_EUID | SD_BUS_CREDS_PID | SD_BUS_CREDS_PIDFD)?;
    let uid = creds.euid()?;
    let pidref = bus_creds_get_pidref(&creds)?;

    if m.inhibitors.len() as u64 >= m.inhibitors_max {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            format!(
                "Maximum number of inhibitors ({}) reached, refusing further inhibitors.",
                m.inhibitors_max
            ),
        ));
    }

    let id = loop {
        m.inhibit_counter += 1;
        let id = m.inhibit_counter.to_string();
        if m.inhibitors.find(&id).is_none() {
            break id;
        }
    };
    let i: InhibitorId = manager_add_inhibitor(m, &id)?;
    let inhibitor = &mut m[i];
    inhibitor.what = w;
    inhibitor.mode = Some(mm);
    inhibitor.pid = pidref;
    inhibitor.uid = uid;
    inhibitor.why = Some(why.into());
    inhibitor.who = Some(who.into());

    let fifo_fd = inhibitor_create_fifo(m, i).inspect_err(|_| inhibitor_free(m, i))?;
    inhibitor_start(m, i);
    reply(message, &(UnixFd(fifo_fd),))
}

const RESULT: &[Arg] = &[("s", "result")];
const OBJECT_PATH: &[Arg] = &[("o", "object_path")];
const INTERACTIVE: &[Arg] = &[("b", "interactive")];
const FLAGS: &[Arg] = &[("t", "flags")];
const SESSION_ID: &[Arg] = &[("s", "session_id")];
const SEAT_ID: &[Arg] = &[("s", "seat_id")];
const PID: &[Arg] = &[("u", "pid")];
const UID: &[Arg] = &[("u", "uid")];
const START: &[Arg] = &[("b", "start")];

const SESSION_CREATED: &[Arg] = &[
    ("s", "session_id"),
    ("o", "object_path"),
    ("s", "runtime_path"),
    ("h", "fifo_fd"),
    ("u", "uid"),
    ("s", "seat_id"),
    ("u", "vtnr"),
    ("b", "existing"),
];

macro_rules! action {
    ($name:literal, $field:ident) => {
        property!($name, "s", CONST, |m, _o| m.$field.as_str())
    };
}

const fn method(
    name: &'static str,
    args: &'static [Arg],
    result: &'static [Arg],
    handler: MethodHandler<Manager, BusObject>,
) -> LoginVtableEntry {
    LoginVtable::method(name, args, result, handler, UNPRIVILEGED)
}

static MANAGER_VTABLE: LoginVtable = Vtable::new(
    0,
    &[
        LoginVtable::writable_property(
            "EnableWallMessages",
            "b",
            |m, _, reply| Ok(reply.append(&m.wall_messages)?),
            property_set_enable_wall_messages,
            0,
        ),
        LoginVtable::writable_property(
            "WallMessage",
            "s",
            |m, _, reply| Ok(reply.append(&m.wall_message)?),
            property_set_wall_message,
            0,
        ),
        property!("NAutoVTs", "u", CONST, |m, _o| m.n_autovts),
        property!("KillOnlyUsers", "as", CONST, |m, _o| m.kill_only_users),
        property!("KillExcludeUsers", "as", CONST, |m, _o| {
            m.kill_exclude_users
                .clone()
                .unwrap_or_else(|| vec!["root".into()])
        }),
        property!("KillUserProcesses", "b", CONST, |m, _o| m
            .kill_user_processes),
        property!("RebootParameter", "s", 0, |_m, _o| {
            sd_basic::reboot_util::read_reboot_parameter()?
        }),
        property!("RebootToFirmwareSetup", "b", 0, |_m, _o| {
            reboot_to_firmware_setup()
        }),
        property!("RebootToBootLoaderMenu", "t", 0, |_m, _o| {
            reboot_to_boot_loader_menu()
        }),
        property!("RebootToBootLoaderEntry", "s", 0, |m, _o| {
            reboot_to_boot_loader_entry(m)
        }),
        property!("BootLoaderEntries", "as", CONST, |m, _o| {
            boot_loader_entries(m)?
        }),
        property!("IdleHint", "b", EMITS_CHANGE, |m, _o| {
            manager_get_idle_hint(m).0
        }),
        property!("IdleSinceHint", "t", EMITS_CHANGE, |m, _o| {
            manager_get_idle_hint(m).1.realtime
        }),
        property!("IdleSinceHintMonotonic", "t", EMITS_CHANGE, |m, _o| {
            manager_get_idle_hint(m).1.monotonic
        }),
        property!("BlockInhibited", "s", EMITS_CHANGE, |m, _o| inhibited(
            m,
            InhibitMode::Block
        )),
        property!("BlockWeakInhibited", "s", EMITS_CHANGE, |m, _o| inhibited(
            m,
            InhibitMode::BlockWeak
        )),
        property!("DelayInhibited", "s", EMITS_CHANGE, |m, _o| inhibited(
            m,
            InhibitMode::Delay
        )),
        property!("InhibitDelayMaxUSec", "t", CONST, |m, _o| m
            .inhibit_delay_max),
        property!("UserStopDelayUSec", "t", CONST, |m, _o| m.user_stop_delay),
        property!("SleepOperation", "as", CONST, |m, _o| {
            handle_action_get_enabled_sleep_actions(m.handle_action_sleep_mask)
        }),
        action!("HandlePowerKey", handle_power_key),
        action!("HandlePowerKeyLongPress", handle_power_key_long_press),
        action!("HandleRebootKey", handle_reboot_key),
        action!("HandleRebootKeyLongPress", handle_reboot_key_long_press),
        action!("HandleSuspendKey", handle_suspend_key),
        action!("HandleSuspendKeyLongPress", handle_suspend_key_long_press),
        action!("HandleHibernateKey", handle_hibernate_key),
        action!(
            "HandleHibernateKeyLongPress",
            handle_hibernate_key_long_press
        ),
        action!("HandleLidSwitch", handle_lid_switch),
        property!("HandleLidSwitchExternalPower", "s", CONST, |m, _o| {
            m.handle_lid_switch_ep.map_or("", HandleAction::as_str)
        }),
        action!("HandleLidSwitchDocked", handle_lid_switch_docked),
        action!("HandleSecureAttentionKey", handle_secure_attention_key),
        property!("HoldoffTimeoutUSec", "t", CONST, |m, _o| m
            .holdoff_timeout_usec),
        action!("IdleAction", idle_action),
        property!("IdleActionUSec", "t", CONST, |m, _o| m.idle_action_usec),
        property!("PreparingForShutdown", "b", 0, |m, _o| preparing(
            m,
            InhibitWhat::SHUTDOWN
        )),
        LoginVtable::property(
            "PreparingForShutdownWithMetadata",
            "a{sv}",
            property_get_preparing_shutdown_with_metadata,
            0,
        ),
        property!("PreparingForSleep", "b", 0, |m, _o| preparing(
            m,
            InhibitWhat::SLEEP
        )),
        property!("ScheduledShutdown", "(st)", EMITS_CHANGE, |m, _o| {
            scheduled_shutdown(m)
        }),
        property!("DesignatedMaintenanceTime", "s", CONST, |m, _o| {
            m.maintenance_time.as_ref().map(calendar_spec_to_string)
        }),
        property!("Docked", "b", 0, |m, _o| {
            manager_is_docked_or_external_displays(m)
        }),
        property!("LidClosed", "b", EMITS_CHANGE, |m, _o| {
            manager_is_lid_closed(m)
        }),
        property!("OnExternalPower", "b", 0, |_m, _o| {
            manager_is_on_external_power()
        }),
        property!("RemoveIPC", "b", CONST, |m, _o| m.remove_ipc),
        property!("RuntimeDirectorySize", "t", CONST, |m, _o| m
            .runtime_dir_size),
        property!("RuntimeDirectoryInodesMax", "t", CONST, |m, _o| m
            .runtime_dir_inodes),
        property!("InhibitorsMax", "t", CONST, |m, _o| m.inhibitors_max),
        property!(
            "NCurrentInhibitors",
            "t",
            EMITS_CHANGE,
            |m, _o| m.inhibitors.len() as u64
        ),
        property!("SessionsMax", "t", CONST, |m, _o| m.sessions_max),
        property!("NCurrentSessions", "t", 0, |m, _o| m.sessions.len() as u64),
        property!(
            "UserTasksMax",
            "t",
            CONST | SD_BUS_VTABLE_HIDDEN,
            |_m, _o| CGROUP_LIMIT_MAX
        ),
        property!("StopIdleSessionUSec", "t", CONST, |m, _o| m
            .stop_idle_session_usec),
        method("GetSession", SESSION_ID, OBJECT_PATH, method_get_session),
        method(
            "GetSessionByPID",
            PID,
            OBJECT_PATH,
            method_get_session_by_pid,
        ),
        method("GetUser", UID, OBJECT_PATH, method_get_user),
        method("GetUserByPID", PID, OBJECT_PATH, method_get_user_by_pid),
        method("GetSeat", SEAT_ID, OBJECT_PATH, method_get_seat),
        method(
            "ListSessions",
            &[],
            &[("a(susso)", "sessions")],
            method_list_sessions,
        ),
        method(
            "ListSessionsEx",
            &[],
            &[("a(sussussbto)", "sessions")],
            method_list_sessions_ex,
        ),
        method("ListUsers", &[], &[("a(uso)", "users")], method_list_users),
        method("ListSeats", &[], &[("a(so)", "seats")], method_list_seats),
        method(
            "ListInhibitors",
            &[],
            &[("a(ssssuu)", "inhibitors")],
            method_list_inhibitors,
        ),
        LoginVtable::method(
            "CreateSession",
            &[
                ("u", "uid"),
                ("u", "pid"),
                ("s", "service"),
                ("s", "type"),
                ("s", "class"),
                ("s", "desktop"),
                ("s", "seat_id"),
                ("u", "vtnr"),
                ("s", "tty"),
                ("s", "display"),
                ("b", "remote"),
                ("s", "remote_user"),
                ("s", "remote_host"),
                ("a(sv)", "properties"),
            ],
            SESSION_CREATED,
            method_create_session,
            0,
        ),
        LoginVtable::method(
            "CreateSessionWithPIDFD",
            &[
                ("u", "uid"),
                ("h", "pidfd"),
                ("s", "service"),
                ("s", "type"),
                ("s", "class"),
                ("s", "desktop"),
                ("s", "seat_id"),
                ("u", "vtnr"),
                ("s", "tty"),
                ("s", "display"),
                ("b", "remote"),
                ("s", "remote_user"),
                ("s", "remote_host"),
                ("t", "flags"),
                ("a(sv)", "properties"),
            ],
            SESSION_CREATED,
            method_create_session_pidfd,
            0,
        ),
        method("ReleaseSession", SESSION_ID, &[], method_release_session),
        method("ActivateSession", SESSION_ID, &[], method_activate_session),
        method(
            "ActivateSessionOnSeat",
            &[("s", "session_id"), ("s", "seat_id")],
            &[],
            method_activate_session_on_seat,
        ),
        method("LockSession", SESSION_ID, &[], method_lock_session),
        method("UnlockSession", SESSION_ID, &[], method_lock_session),
        method("LockSessions", &[], &[], method_lock_sessions),
        method("UnlockSessions", &[], &[], method_lock_sessions),
        method(
            "KillSession",
            &[("s", "session_id"), ("s", "whom"), ("i", "signal_number")],
            &[],
            method_kill_session,
        ),
        method(
            "KillUser",
            &[("u", "uid"), ("i", "signal_number")],
            &[],
            method_kill_user,
        ),
        method(
            "TerminateSession",
            SESSION_ID,
            &[],
            method_terminate_session,
        ),
        method("TerminateUser", UID, &[], method_terminate_user),
        method("TerminateSeat", SEAT_ID, &[], method_terminate_seat),
        method(
            "SetUserLinger",
            &[("u", "uid"), ("b", "enable"), ("b", "interactive")],
            &[],
            method_set_user_linger,
        ),
        method(
            "AttachDevice",
            &[("s", "seat_id"), ("s", "sysfs_path"), ("b", "interactive")],
            &[],
            method_attach_device,
        ),
        method("FlushDevices", INTERACTIVE, &[], method_flush_devices),
        method("PowerOff", INTERACTIVE, &[], method_poweroff),
        method("PowerOffWithFlags", FLAGS, &[], method_poweroff),
        method("Reboot", INTERACTIVE, &[], method_reboot),
        method("RebootWithFlags", FLAGS, &[], method_reboot),
        method("Halt", INTERACTIVE, &[], method_halt),
        method("HaltWithFlags", FLAGS, &[], method_halt),
        method("Suspend", INTERACTIVE, &[], method_suspend),
        method("SuspendWithFlags", FLAGS, &[], method_suspend),
        method("Hibernate", INTERACTIVE, &[], method_hibernate),
        method("HibernateWithFlags", FLAGS, &[], method_hibernate),
        method("HybridSleep", INTERACTIVE, &[], method_hybrid_sleep),
        method("HybridSleepWithFlags", FLAGS, &[], method_hybrid_sleep),
        method(
            "SuspendThenHibernate",
            INTERACTIVE,
            &[],
            method_suspend_then_hibernate,
        ),
        method(
            "SuspendThenHibernateWithFlags",
            FLAGS,
            &[],
            method_suspend_then_hibernate,
        ),
        method("Sleep", FLAGS, &[], method_sleep),
        method("CanPowerOff", &[], RESULT, method_can_poweroff),
        method("CanReboot", &[], RESULT, method_can_reboot),
        method("CanHalt", &[], RESULT, method_can_halt),
        method("CanSuspend", &[], RESULT, method_can_suspend),
        method("CanHibernate", &[], RESULT, method_can_hibernate),
        method("CanHybridSleep", &[], RESULT, method_can_hybrid_sleep),
        method(
            "CanSuspendThenHibernate",
            &[],
            RESULT,
            method_can_suspend_then_hibernate,
        ),
        method("CanSleep", &[], RESULT, method_can_sleep),
        method(
            "ScheduleShutdown",
            &[("s", "type"), ("t", "usec")],
            &[],
            method_schedule_shutdown,
        ),
        method(
            "CancelScheduledShutdown",
            &[],
            &[("b", "cancelled")],
            method_cancel_scheduled_shutdown,
        ),
        method(
            "Inhibit",
            &[("s", "what"), ("s", "who"), ("s", "why"), ("s", "mode")],
            &[("h", "pipe_fd")],
            method_inhibit,
        ),
        method(
            "CanRebootParameter",
            &[],
            RESULT,
            method_can_reboot_parameter,
        ),
        method(
            "SetRebootParameter",
            &[("s", "parameter")],
            &[],
            method_set_reboot_parameter,
        ),
        method(
            "CanRebootToFirmwareSetup",
            &[],
            RESULT,
            method_can_reboot_to_firmware_setup,
        ),
        method(
            "SetRebootToFirmwareSetup",
            &[("b", "enable")],
            &[],
            method_set_reboot_to_firmware_setup,
        ),
        method(
            "CanRebootToBootLoaderMenu",
            &[],
            RESULT,
            method_can_reboot_to_boot_loader_menu,
        ),
        method(
            "SetRebootToBootLoaderMenu",
            &[("t", "timeout")],
            &[],
            method_set_reboot_to_boot_loader_menu,
        ),
        method(
            "CanRebootToBootLoaderEntry",
            &[],
            RESULT,
            method_can_reboot_to_boot_loader_entry,
        ),
        method(
            "SetRebootToBootLoaderEntry",
            &[("s", "boot_loader_entry")],
            &[],
            method_set_reboot_to_boot_loader_entry,
        ),
        method(
            "SetWallMessage",
            &[("s", "wall_message"), ("b", "enable")],
            &[],
            method_set_wall_message,
        ),
        LoginVtable::signal(
            "SecureAttentionKey",
            &[("s", "seat_id"), ("o", "object_path")],
            0,
        ),
        LoginVtable::signal(
            "SessionNew",
            &[("s", "session_id"), ("o", "object_path")],
            0,
        ),
        LoginVtable::signal(
            "SessionRemoved",
            &[("s", "session_id"), ("o", "object_path")],
            0,
        ),
        LoginVtable::signal("UserNew", &[("u", "uid"), ("o", "object_path")], 0),
        LoginVtable::signal("UserRemoved", &[("u", "uid"), ("o", "object_path")], 0),
        LoginVtable::signal("SeatNew", &[("s", "seat_id"), ("o", "object_path")], 0),
        LoginVtable::signal("SeatRemoved", &[("s", "seat_id"), ("o", "object_path")], 0),
        LoginVtable::signal("PrepareForShutdown", START, 0),
        LoginVtable::signal(
            "PrepareForShutdownWithMetadata",
            &[("b", "start"), ("a{sv}", "metadata")],
            0,
        ),
        LoginVtable::signal("PrepareForSleep", START, 0),
    ],
);

pub const MANAGER_OBJECT: LoginObject = LoginObject {
    vtables: &[&MANAGER_VTABLE],
    children: &[SEAT_OBJECT, SESSION_OBJECT, USER_OBJECT],
    ..LoginObject::new("/org/freedesktop/login1", "org.freedesktop.login1.Manager")
};

// Signals of the service manager

fn session_jobs_reply(m: &mut Manager, s: SessionId, jid: u32, unit: &str, result: Option<&str>) {
    if !m[s].started {
        return;
    }
    let error = result.filter(|r| *r != "done").map(|result| {
        Error::new(
            BUS_ERROR_JOB_FAILED,
            format!("Job {jid} for unit '{unit}' failed with '{result}'"),
        )
    });
    let _ = session_send_create_reply(m, s, error.as_ref());
    let _ = session_send_upgrade_reply(m, s, error.as_ref());
}

pub fn match_job_removed(m: &mut Manager, message: &Message) -> bool {
    let (id, path, unit, result) = match message.read_args::<(u32, ObjectPath<'_>, &str, &str)>() {
        Ok(args) => args,
        Err(e) => {
            bus_log_parse_error(e);
            return false;
        }
    };
    let path = path.as_str();

    if m.action_job.as_deref() == Some(path) {
        if let Some(a) = m.delayed_action {
            log_info!("Operation '{}' finished.", a.handle);
            // Locks may be taken again.
            send_prepare_for(m, a, false);
        }
        m.action_job = None;
        m.delayed_action = None;
        return false;
    }

    if let Some(session) = m.session_units.get(unit).copied() {
        if m[session].scope_job.as_deref() == Some(path) {
            m[session].scope_job = None;
            session_jobs_reply(m, session, id, unit, Some(result));
            let _ = session_save(m, session);
            if let Some(user) = m[session].user {
                let _ = user_save(m, user);
            }
        }
        session_add_to_gc_queue(m, session);
    }

    if let Some(user) = m.user_units.get(unit).copied() {
        // While the user is being stopped these are jobs to stop something, which nobody waits for.
        if !m[user].stopping {
            let u = &mut m[user];
            let jobs = [
                &mut u.runtime_dir_job,
                &mut u.service_manager_job,
                &mut u.measure_job,
            ];
            let job = jobs
                .into_iter()
                .find(|job| job.as_deref() == Some(path))
                .and_then(Option::take);
            if job.is_some() {
                for s in m[user].sessions.clone() {
                    // The session is there even if a service of the user failed.
                    session_jobs_reply(m, s, id, unit, None);
                }
                let _ = user_save(m, user);
            }
        }
        user_add_to_gc_queue(m, user);
    }
    false
}

/// Has us look whether the session or user a unit belongs to is still needed.
fn unit_changed(m: &mut Manager, unit: &str) {
    if let Some(session) = m.session_units.get(unit).copied() {
        session_add_to_gc_queue(m, session);
    }
    if let Some(user) = m.user_units.get(unit).copied() {
        user_add_to_gc_queue(m, user);
    }
}

pub fn match_unit_removed(m: &mut Manager, message: &Message) -> bool {
    match message.read_args::<(&str, ObjectPath<'_>)>() {
        Ok((unit, _)) => unit_changed(m, unit),
        Err(e) => drop(bus_log_parse_error(e)),
    }
    false
}

pub fn match_properties_changed(m: &mut Manager, message: &Message) -> bool {
    if let Some(Ok(unit)) = message.path().map(unit_name_from_dbus_path) {
        unit_changed(m, &unit);
    }
    false
}

pub fn match_reloading(m: &mut Manager, message: &Message) -> bool {
    match message.read::<bool>() {
        Ok(true) => (),
        Ok(false) => {
            log_debug!("System manager has been reloaded, rechecking sessions...");
            for session in m.sessions.ids() {
                session_add_to_gc_queue(m, session);
            }
        }
        Err(e) => drop(bus_log_parse_error(e)),
    }
    false
}

pub fn manager_send_changed(m: &mut Manager, properties: &[&str]) {
    if let Ok(bus) = m.bus() {
        bus_emit_properties_changed(
            m,
            &bus,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            properties,
        );
    }
}

// Calls to the service manager

#[derive(Clone, Copy, Default)]
pub struct ScopeParameters<'a> {
    pub slice: Option<&'a str>,
    pub description: Option<&'a str>,
    pub requires: &'a [&'a str],
    pub wants: &'a [&'a str],
    pub extra_after: &'a [&'a str],
    pub requires_mounts_for: Option<&'a str>,
    /// The properties that come next in this message.
    pub more_properties: Option<&'a Message>,
}

/// Returns the job.
pub fn manager_start_scope(
    manager: &Manager,
    scope: &str,
    pidref: &PidRef,
    allow_pidfd: bool,
    p: &ScopeParameters<'_>,
) -> BusResult<String> {
    let bus = manager.bus()?;
    let mut m = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")?;
    m.append_args(&(scope, "fail"))?;
    m.with_container(SD_BUS_TYPE_ARRAY, "(sv)", |m| -> Result {
        for (name, value) in [("Slice", p.slice), ("Description", p.description)] {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                m.append(&(name, Variant(value)))?;
            }
        }
        for (name, units) in [("Requires", p.requires), ("Wants", p.wants)] {
            for unit in units {
                m.append(&(name, Variant([*unit])))?;
                m.append(&("After", Variant([*unit])))?;
            }
        }
        for unit in p.extra_after {
            m.append(&("After", Variant([*unit])))?;
        }
        if let Some(path) = p.requires_mounts_for.filter(|p| !empty_or_root(Some(p))) {
            m.append(&("RequiresMountsFor", Variant([path])))?;
        }
        // Interactive shells ignore SIGTERM.
        m.append(&("SendSIGHUP", Variant(true)))?;
        bus_append_scope_pidref(m, pidref, allow_pidfd)?;
        // The kernel running out of memory is no reason to end the whole session.
        m.append(&("OOMPolicy", Variant("continue")))?;
        // It is the slice that has the limit.
        m.append(&("TasksMax", Variant(u64::MAX)))?;
        if let Some(more) = p.more_properties {
            m.copy(more, true)?;
        }
        Ok(())
    })?;
    m.append(&Vec::<(&str, Vec<(&str, Variant<&str>)>)>::new())?;

    match bus.call(m, 0) {
        Ok(reply) => read_job(&reply),
        // Old service managers do not know about pidfds.
        Err(e)
            if allow_pidfd
                && e.has_names(&[
                    SD_BUS_ERROR_UNKNOWN_PROPERTY,
                    SD_BUS_ERROR_PROPERTY_READ_ONLY,
                ]) =>
        {
            if let Some(more) = p.more_properties {
                more.rewind(false)?;
            }
            manager_start_scope(manager, scope, pidref, false, p)
        }
        Err(e) => Err(e),
    }
}

pub fn manager_start_unit(m: &Manager, unit: &str) -> BusResult<String> {
    read_job(&bus_call_method(
        &m.bus()?,
        &BUS_SYSTEMD_MGR,
        "StartUnit",
        &(unit, "replace"),
    )?)
}

/// `None` if there is no such unit anymore.
pub fn manager_stop_unit(m: &Manager, unit: &str, job_mode: &str) -> BusResult<Option<String>> {
    match bus_call_method(&m.bus()?, &BUS_SYSTEMD_MGR, "StopUnit", &(unit, job_mode)) {
        Ok(reply) => read_job(&reply).map(Some),
        Err(e) if e.has_names(&[BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_LOAD_FAILED]) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn manager_abandon_scope(m: &Manager, scope: &str) -> BusResult {
    let r = m.bus()?.call_method(
        Some("org.freedesktop.systemd1"),
        &unit_dbus_path_from_name(scope),
        Some("org.freedesktop.systemd1.Scope"),
        "Abandon",
        &(),
    );
    match r {
        Err(e)
            if !e.has_names(&[
                BUS_ERROR_NO_SUCH_UNIT,
                BUS_ERROR_LOAD_FAILED,
                BUS_ERROR_SCOPE_NOT_RUNNING,
            ]) =>
        {
            Err(e)
        }
        _ => Ok(()),
    }
}

pub fn manager_kill_unit(m: &Manager, unit: &str, whom: KillWhom, signo: i32) -> BusResult {
    let whom = if whom == KillWhom::Leader {
        "main"
    } else {
        "all"
    };
    bus_call_method(
        &m.bus()?,
        &BUS_SYSTEMD_MGR,
        "KillUnit",
        &(unit, whom, signo),
    )
    .map(drop)
}

/// If the service manager is not there for a moment, for example because it reexecutes, it is taken to be.
pub fn manager_unit_is_active(m: &Manager, unit: &str) -> BusResult<bool> {
    let r = m.bus()?.get_property(
        Some("org.freedesktop.systemd1"),
        &unit_dbus_path_from_name(unit),
        Some("org.freedesktop.systemd1.Unit"),
        "ActiveState",
    );
    match r {
        Ok(reply) => {
            let state: Variant<&str> = reply.read()?;
            Ok(!matches!(state.0, "inactive" | "failed"))
        }
        Err(e) if bus_error_is_connection(&e) => Ok(true),
        Err(e) if e.has_names(&[BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_LOAD_FAILED]) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn manager_job_is_active(m: &Manager, path: &str) -> BusResult<bool> {
    let r = m.bus()?.get_property(
        Some("org.freedesktop.systemd1"),
        path,
        Some("org.freedesktop.systemd1.Job"),
        "State",
    );
    match r {
        // Whatever the state is, jobs are gone when they are done.
        Ok(_) => Ok(true),
        Err(e) if bus_error_is_connection(&e) => Ok(true),
        Err(e) if e.has_name(SD_BUS_ERROR_UNKNOWN_OBJECT) => Ok(false),
        Err(e) => Err(e),
    }
}
