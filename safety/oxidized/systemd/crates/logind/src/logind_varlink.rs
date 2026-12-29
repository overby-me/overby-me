//! `src/login/logind-varlink.c`: the interfaces io.systemd.Login and io.systemd.Shutdown.

use std::os::fd::OwnedFd;

use sd_basic::cgroup_util::{cg_pidref_get_owner_uid, cg_pidref_get_session};
use sd_basic::log::LOG_WARNING;
use sd_basic::login_util::{SD_LOGIND_SKIP_INHIBITORS, session_id_valid};
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::terminal_util::{get_ctty, tty_is_console, tty_is_vc, vtnr_from_tty, vtnr_is_valid};
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_daemon_shared::AttachedServer;
use sd_varlink::interfaces::varlink_io_systemd_login::VL_INTERFACE_IO_SYSTEMD_LOGIN;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::interfaces::varlink_io_systemd_shutdown::VL_INTERFACE_IO_SYSTEMD_SHUTDOWN;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::{
    varlink_check_privileged_peer, varlink_get_peer_pidref, varlink_server_new,
};
use sd_varlink::{
    ERROR_EXPECTED_MORE, ERROR_PERMISSION_DENIED, MethodFlags, MethodFn, ServerFlags,
    dispatch_table,
};

use crate::log_bus_error;
use crate::logind::{Manager, SeatId, SessionId, UserId, VarlinkLink};
use crate::logind_action::{HandleAction, handle_action_lookup};
use crate::logind_core::manager_get_session_by_pidref;
use crate::logind_dbus::{
    SessionParameters, bus_manager_shutdown_or_sleep_now_or_later, manager_create_session,
};
use crate::logind_inhibit::inhibitor_build_json;
use crate::logind_seat::{
    seat_build_json, seat_has_vts, seat_is_auto, seat_is_self, seat_name_is_valid,
};
use crate::logind_session::{
    SessionClass, SessionType, session_add_to_gc_queue, session_build_json, session_is_auto,
    session_is_self, session_release, session_send_create_reply, session_start,
};
use crate::logind_shutdown::{Caller, log_shutdown_caller, manager_verify_shutdown_creds};
use crate::logind_user::user_build_json;
use crate::logind_wall::{manager_reset_scheduled_shutdown, manager_setup_wall_message_timer};

const ERROR_NO_SUCH_SESSION: &str = "io.systemd.Login.NoSuchSession";
const ERROR_NO_SUCH_USER: &str = "io.systemd.Login.NoSuchUser";
const ERROR_NO_SUCH_SEAT: &str = "io.systemd.Login.NoSuchSeat";

/// `consult_display` accepts the primary session of the user if the client is not in any.
fn manager_varlink_get_session_by_peer(
    m: &Manager,
    link: &VarlinkLink,
    consult_display: bool,
) -> Result<Option<SessionId>> {
    let (pidref, _) = varlink_get_peer_pidref(link)
        .map_err(|e| log_error_errno!(e, "Failed to acquire peer PID"))?;
    match cg_pidref_get_session(&pidref) {
        Ok(name) => return Ok(m.sessions.find(&name)),
        Err(e) if !consult_display => {
            log_debug_errno!(e, "Failed to acquire session of peer, giving up");
            return Ok(None);
        }
        Err(e) => drop(log_debug_errno!(
            e,
            "Failed to acquire session of peer, trying to find owner UID"
        )),
    }
    match cg_pidref_get_owner_uid(&pidref) {
        Ok(uid) => Ok(m.users.find(&uid).and_then(|user| m[user].display)),
        Err(e) => {
            log_debug_errno!(e, "Failed to acquire owning UID of peer, giving up");
            Ok(None)
        }
    }
}

fn lookup_session_by_name(m: &Manager, link: &VarlinkLink, name: &str) -> Result<SessionId> {
    if session_is_self(name) || session_is_auto(name) {
        return manager_varlink_get_session_by_peer(m, link, session_is_auto(name))?
            .ok_or(Errno::ESRCH);
    }
    if !session_id_valid(name) {
        return Err(Errno::EINVAL);
    }
    m.sessions.find(name).ok_or(Errno::ESRCH)
}

/// The session that fits both, or the client's own if neither is given. ESRCH if there is none, all other errors were
/// sent already where the client is to blame.
fn manager_varlink_get_session_by_name_or_pidref(
    m: &Manager,
    link: &VarlinkLink,
    name: Option<&str>,
    pidref: &PidRef,
) -> Result<SessionId> {
    let invalid = |e, field| match e {
        Errno::EINVAL => link.error_invalid_parameter_name(field).err().unwrap_or(e),
        e => e,
    };
    let by_name = name
        .map(|name| lookup_session_by_name(m, link, name).map_err(|e| invalid(e, "Id")))
        .transpose()?;
    let by_pid = if pidref_is_set(pidref) {
        let session = manager_get_session_by_pidref(m, pidref).map_err(|e| {
            log_debug_errno!(e, "Failed to look up session by PID {}", pidref.pid);
            invalid(e, "PID")
        })?;
        Some(session.ok_or(Errno::ESRCH)?)
    } else {
        None
    };
    if let (Some(a), Some(b)) = (by_name, by_pid)
        && a != b
    {
        log_debug!(
            "Search by session id '{}' and PID {} resulted in two different sessions",
            name.unwrap_or_default(),
            pidref.pid
        );
        return Err(Errno::ESRCH);
    }
    match by_name.or(by_pid) {
        Some(session) => Ok(session),
        None => manager_varlink_get_session_by_peer(m, link, true)?.ok_or(Errno::ESRCH),
    }
}

/// Answers the call that created the session, if it was one by Varlink.
pub fn session_send_create_reply_varlink(
    m: &mut Manager,
    s: SessionId,
    error: Option<&sd_bus::Error>,
) -> Result {
    let Some(link) = m[s].create_link.take() else {
        return Ok(());
    };
    if error.is_some() {
        return link.error("io.systemd.Login.UnitAllocationFailed", Value::NULL);
    }

    let session = &m[s];
    let user = &m[session.user.ok_or(Errno::ESTALE)?];
    let seat = session.seat.map(|seat| m[seat].id.as_str());
    log_debug!(
        "Sending Varlink reply about created session: id={} uid={} runtime_path={} seat={} vtnr={}",
        session.id,
        user.uid,
        user.runtime_path,
        seat.unwrap_or_default(),
        session.vtnr
    );
    link.reply(
        Builder::new()
            .string("Id", session.id.as_str())
            .string("RuntimePath", user.runtime_path.as_str())
            .unsigned("UID", user.uid)
            .pair_condition(seat.is_some(), "Seat", seat)
            .unsigned_non_zero("VTNr", session.vtnr)
            .enumeration("Class", session.class.as_str())
            .enumeration("Type", session.type_.as_str()),
    )
}

struct CreateSessionParameters {
    uid: u32,
    pid: PidRef,
    service: Option<String>,
    type_: Option<SessionType>,
    class: Option<SessionClass>,
    desktop: Option<String>,
    seat: Option<String>,
    vtnr: u32,
    tty: Option<String>,
    display: Option<String>,
    remote: Option<bool>,
    remote_user: Option<String>,
    remote_host: Option<String>,
    extra_device_access: Vec<String>,
}

fn vl_method_create_session(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<CreateSessionParameters>] = dispatch_table! { CreateSessionParameters;
        "UID",         _,                    json::dispatch_uid_gid,  uid,         json::MANDATORY;
        "PID",         _,                    json::dispatch_pidref,   pid,         json::STRICT;
        "Service",     VariantType::String,  json::dispatch_string,   service,     0;
        "Type",        VariantType::String,
            (|n: &_, v: &_, f, t: &mut _| json::dispatch_enum(n, v, f, t, SessionType::from_string)),
            type_, json::MANDATORY;
        "Class",       VariantType::String,
            (|n: &_, v: &_, f, t: &mut _| json::dispatch_enum(n, v, f, t, SessionClass::from_string)),
            class, json::MANDATORY;
        "Desktop",     VariantType::String,  json::dispatch_string,   desktop,     json::STRICT;
        "Seat",        VariantType::String,  json::dispatch_string,   seat,        0;
        "VTNr",        _,                    json::dispatch_uint32,   vtnr,        0;
        "TTY",         VariantType::String,  json::dispatch_string,   tty,         0;
        "Display",     VariantType::String,  json::dispatch_string,   display,     0;
        "Remote",      VariantType::Boolean, json::dispatch_tristate, remote,      0;
        "RemoteUser",  VariantType::String,  json::dispatch_string,   remote_user, 0;
        "RemoteHost",  VariantType::String,  json::dispatch_string,   remote_host, 0;
        "ExtraDeviceAccess", VariantType::Array, json::dispatch_strv, extra_device_access, 0;
    };
    let mut p = CreateSessionParameters {
        uid: UID_INVALID,
        pid: PidRef::NULL,
        service: None,
        type_: None,
        class: None,
        desktop: None,
        seat: None,
        vtnr: 0,
        tty: None,
        display: None,
        remote: None,
        remote_user: None,
        remote_host: None,
        extra_device_access: Vec::new(),
    };
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if p.class == Some(SessionClass::None) {
        return link.error_invalid_parameter_name("Class");
    }
    let mut seat = None;
    if let Some(name) = &p.seat {
        seat = m.seats.find(name);
        if seat.is_none() {
            return link.error(ERROR_NO_SUCH_SEAT, Value::NULL);
        }
    }

    if let Some(tty) = &p.tty {
        let is_vc = tty_is_vc(tty);
        if is_vc || tty_is_console(tty) {
            if seat.is_some() && seat != m.seat0 {
                return link.error_invalid_parameter_name("Seat");
            }
            seat = m.seat0;
            let v = if is_vc {
                match vtnr_from_tty(tty) {
                    Ok(v @ 1..) => v,
                    _ => return link.error_invalid_parameter_name("TTY"),
                }
            } else {
                0
            };
            if p.vtnr == 0 {
                p.vtnr = v;
            } else if p.vtnr != v {
                return link.error_invalid_parameter_name("VTNr");
            }
        }
    }
    if let Some(seat) = seat {
        let valid = if seat_has_vts(m, seat) {
            vtnr_is_valid(p.vtnr)
        } else {
            p.vtnr == 0
        };
        if !valid {
            return link.error_invalid_parameter_name("VTNr");
        }
    }

    varlink_check_privileged_peer(link)?;

    if !pidref_is_set(&p.pid) {
        (p.pid, _) = varlink_get_peer_pidref(link)
            .map_err(|e| log_debug_errno!(e, "Failed to get peer pidref"))?;
    }
    if p.pid.fd.is_none() {
        return link.error("io.systemd.Login.NoSessionPIDFD", Value::NULL);
    }

    let r = manager_create_session(
        m,
        SessionParameters {
            uid: p.uid,
            leader: p.pid,
            service: p.service.as_deref(),
            type_: p.type_,
            class: p.class,
            desktop: p.desktop.as_deref(),
            seat,
            vtnr: p.vtnr,
            tty: p.tty.as_deref(),
            display: p.display.as_deref(),
            remote: p
                .remote
                .unwrap_or(p.remote_user.is_some() || p.remote_host.is_some()),
            remote_user: p.remote_user.as_deref(),
            remote_host: p.remote_host.as_deref(),
            extra_device_access: p.extra_device_access,
        },
    );
    let session = match r {
        Ok(session) => session,
        Err(Errno::EBUSY) => {
            return link.error("io.systemd.Login.AlreadySessionMember", Value::NULL);
        }
        Err(Errno::EADDRNOTAVAIL) => {
            return link.error("io.systemd.Login.VirtualTerminalAlreadyTaken", Value::NULL);
        }
        Err(Errno::EUSERS) => return link.error("io.systemd.Login.TooManySessions", Value::NULL),
        Err(e) => return Err(e),
    };

    session_start(m, session, None)
        .map_err(|e| e.errno())
        .and_then(|()| {
            m[session].create_link = Some(link.clone());
            // Unless there are jobs to wait for this is the end of it already.
            session_send_create_reply(m, session, None)
        })
        .inspect_err(|_| session_add_to_gc_queue(m, session))
}

/// Without a filter there can be any number of replies, which the client has to agree to.
fn begin_list(link: &VarlinkLink, flags: MethodFlags) -> Result {
    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, Value::NULL);
    }
    link.set_sentinel(None)
}

#[derive(Default)]
struct ListSessionsParameters {
    id: Option<String>,
    pidref: PidRef,
}

fn vl_method_list_sessions(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<ListSessionsParameters>] = dispatch_table! { ListSessionsParameters;
        "Id",  VariantType::String, json::dispatch_string, id,     0;
        "PID", _,                   json::dispatch_pidref, pidref, 0;
    };
    let mut p = ListSessionsParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if p.id.is_some() || pidref_is_set(&p.pidref) {
        link.set_sentinel(Some(ERROR_NO_SUCH_SESSION))?;
        return match manager_varlink_get_session_by_name_or_pidref(
            m,
            link,
            p.id.as_deref(),
            &p.pidref,
        ) {
            Ok(session) => link.reply(session_build_json(m, session)?),
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(e),
        };
    }
    begin_list(link, flags)?;
    m.sessions
        .ids()
        .into_iter()
        .try_for_each(|session| link.reply(session_build_json(m, session)?))
}

/// ESRCH if there is no user that fits both.
fn manager_varlink_get_user_by_uid_or_pidref(
    m: &Manager,
    uid: u32,
    pidref: &PidRef,
) -> Result<UserId> {
    let find = |uid: u32| m.users.find(&uid).ok_or(Errno::ESRCH);
    let by_uid = uid_is_valid(uid).then(|| find(uid)).transpose()?;

    let by_pid = if pidref_is_set(pidref) {
        let uid = cg_pidref_get_owner_uid(pidref).map_err(|e| match e {
            // It is in no slice of a user, or has just ended.
            Errno::ENXIO | Errno::ENOENT => Errno::ESRCH,
            e => log_debug_errno!(e, "Failed to acquire owning UID of PID {}", pidref.pid),
        })?;
        Some(find(uid)?)
    } else {
        None
    };
    if let (Some(a), Some(b)) = (by_uid, by_pid)
        && a != b
    {
        log_debug!(
            "Search by UID {uid} and PID {} resulted in two different users",
            pidref.pid
        );
        return Err(Errno::ESRCH);
    }
    by_uid.or(by_pid).ok_or(Errno::ESRCH)
}

struct ListUsersParameters {
    uid: u32,
    pidref: PidRef,
}

fn vl_method_list_users(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<ListUsersParameters>] = dispatch_table! { ListUsersParameters;
        "UID", _, json::dispatch_uid_gid, uid,    0;
        "PID", _, json::dispatch_pidref,  pidref, 0;
    };
    let mut p = ListUsersParameters {
        uid: UID_INVALID,
        pidref: PidRef::NULL,
    };
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if uid_is_valid(p.uid) || pidref_is_set(&p.pidref) {
        link.set_sentinel(Some(ERROR_NO_SUCH_USER))?;
        return match manager_varlink_get_user_by_uid_or_pidref(m, p.uid, &p.pidref) {
            Ok(user) => link.reply(user_build_json(m, user)),
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(e),
        };
    }
    begin_list(link, flags)?;
    m.users
        .ids()
        .into_iter()
        .try_for_each(|user| link.reply(user_build_json(m, user)))
}

/// "self" and "auto" stand for the seat of such a session. EINVAL for a name that is none, ESRCH if there is no such
/// seat.
fn manager_varlink_get_seat_by_name(m: &Manager, link: &VarlinkLink, name: &str) -> Result<SeatId> {
    if seat_is_self(name) || seat_is_auto(name) {
        let session = manager_varlink_get_session_by_peer(m, link, seat_is_auto(name))?;
        return session.and_then(|s| m[s].seat).ok_or(Errno::ESRCH);
    }
    if !seat_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    m.seats.find(name).ok_or(Errno::ESRCH)
}

/// The "Id" of methods that take nothing else.
fn dispatch_id(link: &VarlinkLink, parameters: &Value) -> Result<Option<String>> {
    #[derive(Default)]
    struct Parameters {
        id: Option<String>,
    }
    static DISPATCH_TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "Id", VariantType::String, json::dispatch_string, id, 0;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;
    Ok(p.id)
}

fn vl_method_list_seats(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    let id = dispatch_id(link, parameters)?;

    if let Some(id) = id {
        link.set_sentinel(Some(ERROR_NO_SUCH_SEAT))?;
        return match manager_varlink_get_seat_by_name(m, link, &id) {
            Ok(seat) => link.reply(seat_build_json(m, seat)),
            Err(Errno::EINVAL) => link.error_invalid_parameter_name("Id"),
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(e),
        };
    }
    begin_list(link, flags)?;
    m.seats
        .ids()
        .into_iter()
        .try_for_each(|seat| link.reply(seat_build_json(m, seat)))
}

fn vl_method_list_inhibitors(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    link.set_sentinel(None)?;
    m.inhibitors
        .iter()
        .try_for_each(|(_, i)| link.reply(inhibitor_build_json(i)?))
}

fn vl_method_release_session(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let id = dispatch_id(link, parameters)?;

    let no_pid = PidRef::NULL;
    let session =
        match manager_varlink_get_session_by_name_or_pidref(m, link, id.as_deref(), &no_pid) {
            Ok(session) => session,
            Err(Errno::ESRCH) => return link.error(ERROR_NO_SUCH_SESSION, Value::NULL),
            Err(e) => return Err(e),
        };
    match manager_varlink_get_session_by_peer(m, link, false)? {
        None => return link.error(ERROR_NO_SUCH_SESSION, Value::NULL),
        Some(peer_session) if peer_session != session => {
            return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
        }
        Some(_) => (),
    }
    session_release(m, session)?;
    link.reply(Value::NULL)
}

fn manager_do_shutdown_action(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    action: HandleAction,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        skip_inhibitors: Option<bool>,
    }
    static DISPATCH_TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "skipInhibitors", VariantType::Boolean, json::dispatch_tristate, skip_inhibitors, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;
    let flags = if p.skip_inhibitors == Some(true) {
        SD_LOGIND_SKIP_INHIBITORS
    } else {
        0
    };

    let a = handle_action_lookup(action).ok_or(Errno::EINVAL)?;
    if !manager_verify_shutdown_creds(m, Caller::Varlink(link), a, flags).map_err(|e| e.errno())? {
        return Ok(());
    }

    let caller = varlink_get_peer_pidref(link).map_or(PidRef::NULL, |(pidref, _)| pidref);
    log_shutdown_caller(&caller, action.as_str());

    if m.delayed_action.is_some() {
        return link.error("io.systemd.Shutdown.AlreadyInProgress", Value::NULL);
    }
    if let Err(e) = bus_manager_shutdown_or_sleep_now_or_later(m, a) {
        return link.error_errno(log_bus_error!(LOG_WARNING, e, "Failed to execute {action}"));
    }

    // In case this comes before the time of a scheduled one. Nobody has to log in anymore then.
    m.unlink_nologin = false;
    manager_reset_scheduled_shutdown(m);

    m.scheduled_shutdown_timeout = 0;
    m.scheduled_shutdown_action = Some(action);
    m.scheduled_shutdown_uid = link.peer_uid().unwrap_or(UID_INVALID);
    m.scheduled_shutdown_tty = link.peer_pid().and_then(get_ctty).ok().map(|(_, tty)| tty);
    let _ = manager_setup_wall_message_timer(m);

    link.reply(Value::NULL)
}

macro_rules! shutdown_method {
    ($action:ident) => {
        |m, link, parameters, _| {
            manager_do_shutdown_action(m, link, parameters, HandleAction::$action)
        }
    };
}

const METHODS: &[(&str, MethodFn<Manager, sd_daemon_shared::LinkState<()>>)] = &[
    ("io.systemd.Login.CreateSession", vl_method_create_session),
    ("io.systemd.Login.ReleaseSession", vl_method_release_session),
    ("io.systemd.Login.ListSessions", vl_method_list_sessions),
    ("io.systemd.Login.ListUsers", vl_method_list_users),
    ("io.systemd.Login.ListSeats", vl_method_list_seats),
    ("io.systemd.Login.ListInhibitors", vl_method_list_inhibitors),
    ("io.systemd.Shutdown.PowerOff", shutdown_method!(Poweroff)),
    ("io.systemd.Shutdown.Reboot", shutdown_method!(Reboot)),
    ("io.systemd.Shutdown.Halt", shutdown_method!(Halt)),
    ("io.systemd.Shutdown.KExec", shutdown_method!(Kexec)),
    (
        "io.systemd.Shutdown.SoftReboot",
        shutdown_method!(SoftReboot),
    ),
    ("io.systemd.service.Ping", varlink_method_ping),
    (
        "io.systemd.service.SetLogLevel",
        varlink_method_set_log_level,
    ),
    (
        "io.systemd.service.GetLogLevel",
        varlink_method_get_log_level,
    ),
    (
        "io.systemd.service.GetEnvironment",
        varlink_method_get_environment,
    ),
];

/// `fd` is the socket if the service manager passed one.
pub fn manager_varlink_init(m: &mut Manager, fd: Option<OwnedFd>) -> Result {
    const ADDRESS: &str = "/run/systemd/io.systemd.Login";
    if m.varlink_server.is_some() {
        return Ok(());
    }

    let s = varlink_server_new(
        ServerFlags::ACCOUNT_UID
            | ServerFlags::INHERIT_USERDATA
            | ServerFlags::ALLOW_FD_PASSING_OUTPUT,
    );
    s.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_LOGIN,
        &VL_INTERFACE_IO_SYSTEMD_SHUTDOWN,
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
    ])
    .map_err(|e| log_error_errno!(e, "Failed to add varlink interfaces"))?;
    s.bind_method_many(METHODS)
        .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;

    match fd {
        Some(fd) => s.listen_fd(fd),
        None => s.listen_address(ADDRESS, 0o666),
    }
    .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket '{ADDRESS}'"))?;

    let mut server = AttachedServer::new(s, 0, None);
    server
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    m.varlink_server = Some(server);
    Ok(())
}

pub fn manager_varlink_done(m: &mut Manager) {
    if let Some(server) = m.varlink_server.take() {
        server.free(m);
    }
}
