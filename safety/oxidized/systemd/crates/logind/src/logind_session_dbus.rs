//! `src/login/logind-session-dbus.c`: the objects `/org/freedesktop/login1/session/*`.

use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};

use nix::fcntl::OFlag;
use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::devnum_util::{device_major_valid, device_minor_valid};
use sd_basic::errno::strerror;
use sd_basic::fd_util::fd_vet_accmode;
use sd_basic::path_util::filename_is_valid;
use sd_basic::pidref::pidref_acquire_pidfd_id;
use sd_basic::signal_util::signal_valid;
use sd_basic::terminal_util::getttyname_malloc;
use sd_basic::{Errno, Result, log_debug};
use sd_bus::bus_creds::{
    SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_EUID, SD_BUS_CREDS_OWNER_UID, SD_BUS_CREDS_SESSION,
};
use sd_bus::bus_objects::*;
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::names::*;
use sd_bus::{BusResult, Error, Message, ObjectPath, UnixFd, Vtable};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;
use sd_device::Device as SdDevice;

use crate::logind::{Manager, SessionId};
use crate::logind_brightness::manager_write_brightness;
use crate::logind_dbus::{
    BusObject, CONST, EMITS_CHANGE, LoginObject, LoginVtable, LoginVtableEntry, UNPRIVILEGED,
    invalid_args, manager_get_session_from_creds, reply,
};
use crate::logind_polkit::check_polkit_chvt;
use crate::logind_seat_dbus::seat_bus_path;
use crate::logind_session::*;
use crate::logind_session_device::{
    session_device_complete_pause, session_device_free, session_device_new, session_device_save,
};
use crate::logind_user_dbus::user_bus_path;
use crate::property;

/// The owner of the session may do this without anybody being asked.
fn verify_polkit(
    m: &mut Manager,
    s: SessionId,
    message: &Message,
    action: &str,
) -> BusResult<bool> {
    let good_user = m.session_uid(s);
    Ok(bus_verify_polkit_async_full(
        m,
        message,
        action,
        &[],
        Some(good_user),
        PolkitFlags::empty(),
    )?
    .is_some())
}

pub fn bus_session_method_terminate(m: &mut Manager, s: SessionId, message: &Message) -> BusResult {
    if !verify_polkit(m, s, message, "org.freedesktop.login1.manage")? {
        return Ok(());
    }
    session_stop(m, s, true)?;
    reply(message, &())
}

pub fn bus_session_method_activate(m: &mut Manager, s: SessionId, message: &Message) -> BusResult {
    if !check_polkit_chvt(m, message)? {
        return Ok(());
    }
    session_activate(m, s)?;
    reply(message, &())
}

fn no_lock_screen(e: Errno) -> Error {
    match e {
        Errno::ENOTTY => Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Session does not support lock screen.",
        ),
        e => e.into(),
    }
}

/// For everything that has "Lock" in its name, and what is called "Unlock".
pub fn bus_session_method_lock(m: &mut Manager, s: SessionId, message: &Message) -> BusResult {
    if !verify_polkit(m, s, message, "org.freedesktop.login1.lock-sessions")? {
        return Ok(());
    }
    let lock = message
        .member()
        .is_some_and(|member| member.contains("Lock"));
    session_send_lock(m, s, lock).map_err(no_lock_screen)?;
    reply(message, &())
}

/// Root may as well, but nobody can become allowed to.
fn check_owner(m: &Manager, s: SessionId, message: &Message, denied: &str) -> BusResult<u32> {
    let uid = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;
    if uid != 0 && uid != m.session_uid(s) {
        return Err(Error::new(SD_BUS_ERROR_ACCESS_DENIED, denied));
    }
    Ok(uid)
}

fn method_set_idle_hint(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let b: bool = message.read()?;
    check_owner(
        m,
        o.session(),
        message,
        "Only owner of session may set idle hint",
    )?;
    session_set_idle_hint(m, o.session(), b).map_err(|e| match e {
        Errno::ENOTTY => Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Idle hint control is not supported on non-graphical and non-user sessions.",
        ),
        e => e.into(),
    })?;
    reply(message, &())
}

fn method_set_locked_hint(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let b: bool = message.read()?;
    check_owner(
        m,
        o.session(),
        message,
        "Only owner of session may set locked hint",
    )?;
    session_set_locked_hint(m, o.session(), b).map_err(no_lock_screen)?;
    reply(message, &())
}

pub fn bus_session_method_kill(m: &mut Manager, s: SessionId, message: &Message) -> BusResult {
    let (swhom, signo): (&str, i32) = message.read_args()?;
    let whom = match swhom {
        "" => KillWhom::All,
        swhom => match KillWhom::from_string(swhom) {
            Some(whom) => whom,
            None => return invalid_args(format!("Invalid kill parameter '{swhom}'")),
        },
    };
    if !signal_valid(signo) {
        return invalid_args(format!("Invalid signal {signo}"));
    }
    if !verify_polkit(m, s, message, "org.freedesktop.login1.manage")? {
        return Ok(());
    }
    session_kill(m, s, whom, signo)?;
    reply(message, &())
}

fn method_take_control(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    const DENIED: &str = "Only owner of session may take control";
    let force: bool = message.read()?;
    let uid = check_owner(m, o.session(), message, DENIED)?;
    if force && uid != 0 {
        return Err(Error::new(SD_BUS_ERROR_ACCESS_DENIED, DENIED));
    }
    session_set_controller(
        m,
        o.session(),
        message.sender().ok_or(Errno::EINVAL)?,
        force,
        true,
    )?;
    reply(message, &())
}

fn check_controller(m: &Manager, s: SessionId, message: &Message, denied: &str) -> BusResult {
    if session_is_controller(m, s, message.sender()) {
        return Ok(());
    }
    Err(Error::new(BUS_ERROR_NOT_IN_CONTROL, denied))
}

const NOT_IN_CONTROL: &str = "You are not in control of this session";

fn method_release_control(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    check_controller(m, o.session(), message, NOT_IN_CONTROL)?;
    session_drop_controller(m, o.session());
    reply(message, &())
}

fn method_set_type(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let s = o.session();
    let t: &str = message.read()?;
    let Some(type_) = SessionType::from_string(t) else {
        return invalid_args(format!("Invalid session type '{t}'"));
    };
    if !m[s].class.can_change_type() {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Session class doesn't support changing type.",
        ));
    }
    check_controller(
        m,
        s,
        message,
        "You must be in control of this session to set type",
    )?;
    session_set_type(m, s, type_);
    reply(message, &())
}

/// Only makes a full session of one that was incomplete.
fn method_set_class(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let s = o.session();
    let c: &str = message.read()?;
    let Some(class) = SessionClass::from_string(c) else {
        return invalid_args(format!("Invalid session class '{c}'"));
    };
    if class != SessionClass::User {
        return invalid_args("Class may only be set to 'user'");
    }
    if m[s].class == SessionClass::User {
        return reply(message, &());
    }
    if m[s].class != SessionClass::UserIncomplete {
        return invalid_args("Only sessions with class 'user-incomplete' may change class");
    }
    if m[s].upgrade_message.is_some() {
        return invalid_args("Set session class operation already in progress");
    }
    check_owner(m, s, message, "Only owner of session may change its class")?;

    session_set_class(m, s, class);
    m[s].upgrade_message = Some(message.clone());
    Ok(session_send_upgrade_reply(m, s, None)?)
}

fn method_set_display(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let s = o.session();
    let display: &str = message.read()?;
    check_controller(
        m,
        s,
        message,
        "You must be in control of this session to set display",
    )?;
    if !m[s].type_.is_graphical() {
        let message = "Setting display is only supported for graphical sessions";
        return Err(Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message));
    }
    session_set_display(m, s, display);
    reply(message, &())
}

fn method_set_tty(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let fd: BorrowedFd<'_> = message.read()?;
    check_controller(
        m,
        o.session(),
        message,
        "You must be in control of this session to set tty",
    )?;
    fd_vet_accmode(fd, OFlag::O_RDWR).map_err(|e| {
        if e == Errno::EPROTOTYPE {
            Errno::EACCES
        } else {
            e
        }
    })?;
    let q = getttyname_malloc(fd)?;
    session_set_tty(m, o.session(), &q);
    reply(message, &())
}

fn read_device(message: &Message) -> BusResult<libc::dev_t> {
    let (major, minor): (u32, u32) = message.read_args()?;
    if !device_major_valid(major) || !device_minor_valid(minor) {
        return invalid_args("Device major/minor is not valid.");
    }
    Ok(libc::makedev(major, minor))
}

/// The device as the controller gave it, if it took it before.
fn read_taken_device(m: &Manager, s: SessionId, message: &Message) -> BusResult<libc::dev_t> {
    let dev = read_device(message)?;
    check_controller(m, s, message, NOT_IN_CONTROL)?;
    if !m[s].devices.contains_key(&dev) {
        return Err(Error::new(BUS_ERROR_DEVICE_NOT_TAKEN, "Device not taken"));
    }
    Ok(dev)
}

fn method_take_device(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let s = o.session();
    let dev = read_device(message)?;
    if !m[s].class.can_take_device() {
        let message = "Session class doesn't support taking device control.";
        return Err(Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message));
    }
    check_controller(m, s, message, NOT_IN_CONTROL)?;
    // Nobody counts how often a device was taken, for releasing it once to be enough.
    if m[s].devices.contains_key(&dev) {
        return Err(Error::new(
            BUS_ERROR_DEVICE_IS_TAKEN,
            "Device already taken",
        ));
    }

    session_device_new(m, s, dev, true)?;
    let r = session_device_save(m, s, dev).and_then(|()| {
        let sd = m[s].devices.get(&dev).ok_or(Errno::ENODEV)?;
        let fd = sd.fd.as_ref().ok_or(Errno::EBADF)?;
        message.reply_method_return(&(fd.as_fd(), !sd.active))
    });
    if let Err(e) = r {
        session_device_free(m, s, dev);
        return Err(e.into());
    }
    let _ = session_save(m, s);
    Ok(())
}

fn method_release_device(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let dev = read_taken_device(m, o.session(), message)?;
    session_device_free(m, o.session(), dev);
    let _ = session_save(m, o.session());
    reply(message, &())
}

fn method_pause_device_complete(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let dev = read_taken_device(m, o.session(), message)?;
    session_device_complete_pause(m, o.session(), dev);
    reply(message, &())
}

fn method_set_brightness(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let s = o.session();
    let (subsystem, name, brightness): (&str, &str, u32) = message.read_args()?;
    if !matches!(subsystem, "backlight" | "leds") {
        let message = format!(
            "Subsystem type {subsystem} not supported, must be one of 'backlight' or 'leds'."
        );
        return Err(Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message));
    }
    if !filename_is_valid(name) {
        return invalid_args(format!("Not a valid device name {name}, refusing."));
    }

    let not_yours = |message: String| Err(Error::new(BUS_ERROR_NOT_YOUR_DEVICE, message));
    let Some(seat) = m[s].seat else {
        return not_yours("Your session has no seat, refusing.".into());
    };
    if m[seat].active != Some(s) {
        return not_yours("Session is not in foreground, refusing.".into());
    }
    check_owner(
        m,
        s,
        message,
        "Only owner of session may change brightness.",
    )?;

    let failed = |e: Errno, what: &str| {
        Error::from_errno(
            e,
            format!("Failed to {what} {subsystem}:{name}: {}", strerror(e)),
        )
    };
    let d = SdDevice::new_from_subsystem_sysname(subsystem, name)
        .map_err(|e| failed(e, "open device"))?;
    if d.seat().map_err(|e| failed(e, "get seat of"))? != m[seat].id {
        let id = &m[seat].id;
        return not_yours(format!(
            "Device {subsystem}:{name} does not belong to your seat {id}, refusing."
        ));
    }
    Ok(manager_write_brightness(m, &d, brightness, message)?)
}

fn session_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let Some(p) = c.path.strip_prefix("/org/freedesktop/login1/session/") else {
        return Ok(None);
    };
    match manager_get_session_from_creds(m, c.message, &bus_label_unescape(p)) {
        Ok(session) => Ok(Some(BusObject::Session(session))),
        Err(e) if e.errno() == Errno::ENXIO => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn session_bus_path(s: &Session) -> String {
    format!(
        "/org/freedesktop/login1/session/{}",
        bus_label_escape(&s.id)
    )
}

fn session_node_enumerator(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    let mut l: Vec<String> = m
        .sessions
        .iter()
        .map(|(_, session)| session_bus_path(session))
        .collect();

    let mask = SD_BUS_CREDS_SESSION | SD_BUS_CREDS_OWNER_UID | SD_BUS_CREDS_AUGMENT;
    if let Some(message) = c.message
        && let Ok(creds) = message.query_sender_creds(mask)
    {
        let has_self = creds
            .session()
            .is_ok_and(|name| m.sessions.find(&name).is_some());
        if has_self {
            l.push("/org/freedesktop/login1/session/self".into());
        }
        let user = creds.owner_uid().ok().and_then(|uid| m.users.find(&uid));
        if has_self || user.is_some_and(|user| m[user].display.is_some()) {
            l.push("/org/freedesktop/login1/session/auto".into());
        }
    }
    Ok(l)
}

pub fn session_send_signal(m: &Manager, s: SessionId, new_session: bool) -> Result {
    let session = &m[s];
    m.bus()?.emit_signal(
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        if new_session {
            "SessionNew"
        } else {
            "SessionRemoved"
        },
        &(
            session.id.as_str(),
            ObjectPath::new(session_bus_path(session)),
        ),
    )
}

pub fn session_send_changed(m: &mut Manager, s: SessionId, properties: &[&str]) {
    if let Ok(bus) = m.bus()
        && m[s].started
    {
        let path = session_bus_path(&m[s]);
        bus_emit_properties_changed(m, &bus, &path, "org.freedesktop.login1.Session", properties);
    }
}

/// ENOTTY if there is nothing to lock.
pub fn session_send_lock(m: &Manager, s: SessionId, lock: bool) -> Result {
    let session = &m[s];
    if !session.class.can_lock() {
        return Err(Errno::ENOTTY);
    }
    let member = if lock { "Lock" } else { "Unlock" };
    m.bus()?.emit_signal(
        &session_bus_path(session),
        "org.freedesktop.login1.Session",
        member,
        &(),
    )
}

/// All of them get the signal, and the first error is returned.
pub fn session_send_lock_all(m: &Manager, lock: bool) -> Result {
    let mut ret = Ok(());
    for (s, _) in m
        .sessions
        .iter()
        .filter(|(_, session)| session.class.can_lock())
    {
        ret = ret.and(session_send_lock(m, s, lock));
    }
    ret
}

/// Answers the call that created the session, if it was one on the bus.
pub fn session_send_create_reply_bus(
    m: &mut Manager,
    s: SessionId,
    error: Option<&Error>,
) -> Result {
    let Some(c) = m[s].create_message.take() else {
        return Ok(());
    };
    if let Some(e) = error {
        return c.reply_method_error(e);
    }

    // Before v258 the end of the session was found out by means of this descriptor. Now it is only there for clients to
    // get what they expect.
    // SAFETY: takes no pointers.
    let fd = Errno::result(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) })?;
    // SAFETY: the descriptor is new and owned by nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };

    let session = &m[s];
    let user = &m[session.user.ok_or(Errno::ESTALE)?];
    let p = session_bus_path(session);
    let seat = session.seat.map_or("", |seat| &m[seat].id);
    log_debug!(
        "Sending D-Bus reply about created session: \
         id={} object_path={p} uid={} runtime_path={} seat={seat} vtnr={}",
        session.id,
        user.uid,
        user.runtime_path,
        session.vtnr
    );
    c.reply_method_return(&(
        session.id.as_str(),
        ObjectPath::new(p),
        user.runtime_path.as_str(),
        UnixFd(fd),
        user.uid,
        seat,
        session.vtnr,
        false,
    ))
}

pub fn session_send_upgrade_reply(m: &mut Manager, s: SessionId, error: Option<&Error>) -> Result {
    if m[s].upgrade_message.is_none() || error.is_none() && session_job_pending(m, s) {
        return Ok(());
    }
    let Some(c) = m[s].upgrade_message.take() else {
        return Ok(());
    };
    if let Some(e) = error {
        return c.reply_method_error(e);
    }
    let _ = session_save(m, s);
    c.reply_method_return(&())
}

fn user_and_path(m: &Manager, s: SessionId) -> (u32, ObjectPath<'static>) {
    let path = m[s]
        .user
        .map_or_else(|| "/".into(), |u| user_bus_path(&m[u]));
    (m.session_uid(s), ObjectPath::new(path))
}

fn seat_and_path(m: &Manager, s: SessionId) -> (&str, ObjectPath<'static>) {
    match m[s].seat {
        Some(seat) => (&m[seat].id, ObjectPath::new(seat_bus_path(&m[seat]))),
        None => ("", ObjectPath::new("/")),
    }
}

fn leader_pidfd_id(s: &Session) -> u64 {
    let _ = pidref_acquire_pidfd_id(&s.leader);
    s.leader.fd_id.get()
}

const fn method(
    name: &'static str,
    args: &'static [Arg],
    result: &'static [Arg],
    handler: MethodHandler<Manager, BusObject>,
) -> LoginVtableEntry {
    LoginVtable::method(name, args, result, handler, UNPRIVILEGED)
}

const DEVICE: &[Arg] = &[("u", "major"), ("u", "minor")];

static SESSION_VTABLE: LoginVtable = Vtable::new(
    0,
    &[
        property!("Id", "s", CONST, |m, o| m[o.session()].id),
        property!("User", "(uo)", CONST, |m, o| user_and_path(m, o.session())),
        property!("Name", "s", CONST, |m, o| m.session_user_name(o.session())),
        property!("Timestamp", "t", CONST, |m, o| m[o.session()]
            .timestamp
            .realtime),
        property!("TimestampMonotonic", "t", CONST, |m, o| m[o.session()]
            .timestamp
            .monotonic),
        property!("VTNr", "u", CONST, |m, o| m[o.session()].vtnr),
        property!("Seat", "(so)", CONST, |m, o| seat_and_path(m, o.session())),
        property!("TTY", "s", EMITS_CHANGE, |m, o| m[o.session()].tty),
        property!("Display", "s", EMITS_CHANGE, |m, o| m[o.session()].display),
        property!("Remote", "b", CONST, |m, o| m[o.session()].remote),
        property!("RemoteHost", "s", CONST, |m, o| m[o.session()].remote_host),
        property!("RemoteUser", "s", CONST, |m, o| m[o.session()].remote_user),
        property!("ExtraDeviceAccess", "as", CONST, |m, o| m[o.session()]
            .extra_device_access),
        property!("Service", "s", CONST, |m, o| m[o.session()].service),
        property!("Desktop", "s", CONST, |m, o| m[o.session()].desktop),
        property!("Scope", "s", CONST, |m, o| m[o.session()].scope),
        property!("Leader", "u", CONST, |m, o| m[o.session()].leader.pid
            as u32),
        property!("LeaderPIDFDId", "t", CONST, |m, o| leader_pidfd_id(
            &m[o.session()]
        )),
        property!("Audit", "u", CONST, |m, o| m[o.session()].audit_id),
        property!("Type", "s", EMITS_CHANGE, |m, o| m[o.session()]
            .type_
            .as_str()),
        property!("Class", "s", EMITS_CHANGE, |m, o| m[o.session()]
            .class
            .as_str()),
        property!("Active", "b", EMITS_CHANGE, |m, o| session_is_active(
            m,
            o.session()
        )),
        property!("State", "s", EMITS_CHANGE, |m, o| session_get_state(
            m,
            o.session()
        )
        .as_str()),
        property!("IdleHint", "b", EMITS_CHANGE, |m, o| session_get_idle_hint(
            m,
            o.session()
        )
        .0),
        property!("IdleSinceHint", "t", EMITS_CHANGE, |m, o| {
            session_get_idle_hint(m, o.session()).1.realtime
        }),
        property!("IdleSinceHintMonotonic", "t", EMITS_CHANGE, |m, o| {
            session_get_idle_hint(m, o.session()).1.monotonic
        }),
        property!("CanIdle", "b", CONST, |m, o| m[o.session()]
            .class
            .can_idle()),
        property!("CanLock", "b", CONST, |m, o| m[o.session()]
            .class
            .can_lock()),
        property!("LockedHint", "b", EMITS_CHANGE, |m, o| m[o.session()]
            .locked_hint),
        method("Terminate", &[], &[], |m, o, message| {
            bus_session_method_terminate(m, o.session(), message)
        }),
        method("Activate", &[], &[], |m, o, message| {
            bus_session_method_activate(m, o.session(), message)
        }),
        method("Lock", &[], &[], |m, o, message| {
            bus_session_method_lock(m, o.session(), message)
        }),
        method("Unlock", &[], &[], |m, o, message| {
            bus_session_method_lock(m, o.session(), message)
        }),
        method("SetIdleHint", &[("b", "idle")], &[], method_set_idle_hint),
        method(
            "SetLockedHint",
            &[("b", "locked")],
            &[],
            method_set_locked_hint,
        ),
        method(
            "Kill",
            &[("s", "whom"), ("i", "signal_number")],
            &[],
            |m, o, message| bus_session_method_kill(m, o.session(), message),
        ),
        method("TakeControl", &[("b", "force")], &[], method_take_control),
        method("ReleaseControl", &[], &[], method_release_control),
        method("SetType", &[("s", "type")], &[], method_set_type),
        method("SetClass", &[("s", "class")], &[], method_set_class),
        method("SetDisplay", &[("s", "display")], &[], method_set_display),
        method("SetTTY", &[("h", "tty_fd")], &[], method_set_tty),
        method(
            "TakeDevice",
            DEVICE,
            &[("h", "fd"), ("b", "inactive")],
            method_take_device,
        ),
        method("ReleaseDevice", DEVICE, &[], method_release_device),
        method(
            "PauseDeviceComplete",
            DEVICE,
            &[],
            method_pause_device_complete,
        ),
        method(
            "SetBrightness",
            &[("s", "subsystem"), ("s", "name"), ("u", "brightness")],
            &[],
            method_set_brightness,
        ),
        LoginVtable::signal(
            "PauseDevice",
            &[("u", "major"), ("u", "minor"), ("s", "type")],
            0,
        ),
        LoginVtable::signal(
            "ResumeDevice",
            &[("u", "major"), ("u", "minor"), ("h", "fd")],
            0,
        ),
        LoginVtable::signal("Lock", &[], 0),
        LoginVtable::signal("Unlock", &[], 0),
    ],
);

pub const SESSION_OBJECT: LoginObject = LoginObject {
    fallback_vtables: &[(&SESSION_VTABLE, session_object_find)],
    node_enumerator: Some(session_node_enumerator),
    ..LoginObject::new(
        "/org/freedesktop/login1/session",
        "org.freedesktop.login1.Session",
    )
};
