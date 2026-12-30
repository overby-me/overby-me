//! Registering the session with logind.

use std::os::fd::AsFd;

use libc::c_int;
use nix::sys::stat::{SFlag, fstat, lstat};
use sd_basic::cgroup_util::{cg_cpu_weight_parse, cg_weight_parse};
use sd_basic::fd_util::fd_move_above_stdio;
use sd_basic::log::{LOG_ERR, LOG_WARNING};
use sd_basic::login_util::logind_running;
use sd_basic::pam_util::PAM_SESSION_ERR;
use sd_basic::parse_util::{parse_size, safe_atou64};
use sd_basic::path_util::path_is_absolute;
use sd_basic::percent_util::{parse_permyriad, uint32_scale_from_permyriad};
use sd_basic::pidref::pidref_set_self;
use sd_basic::string_util::yes_no;
use sd_basic::time::{USEC_PER_MINUTE, Usec, parse_sec};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result};
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::names::{BUS_ERROR_SESSION_BUSY, SD_BUS_ERROR_UNKNOWN_METHOD};
use sd_bus::{Bus, Message, ObjectPath, UnixFd, Variant};
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, bus_message_new_method_call};
use sd_userdb::UserRecord;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, VariantType};
use sd_varlink::{Varlink, dispatch_table, error_to_errno};

use crate::systemd::context::SessionContext;
use crate::systemd::{LOGIND_SOCKET, PamResult, Session, acquire_bus_connection};

const LOGIN_SLOW_BUS_CALL_TIMEOUT_USEC: Usec = 2 * USEC_PER_MINUTE;

/// Properties of the scope, as pairs of the name and the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    U32(&'static str, u32),
    U64(&'static str, u64),
}

/// The limits that other modules set for the session. `warn` gets what cannot be parsed.
pub fn session_limits(c: &SessionContext, warn: &dyn Fn(&str)) -> Vec<Limit> {
    let non_empty = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
    let mut limits = Vec::new();

    if let Some(limit) = non_empty(&c.memory_max) {
        if limit == "infinity" {
            limits.push(Limit::U64("MemoryMax", u64::MAX));
        } else if let Ok(r) = parse_permyriad(&limit) {
            limits.push(Limit::U32("MemoryMaxScale", uint32_scale_from_permyriad(r)));
        } else if let Ok(val) = parse_size(&limit, 1024) {
            limits.push(Limit::U64("MemoryMax", val));
        } else {
            warn(&format!(
                "Failed to parse systemd.memory_max, ignoring: {limit}"
            ));
        }
    }
    // "infinity" is the default for these two.
    if let Some(limit) = non_empty(&c.runtime_max_sec).filter(|l| l != "infinity") {
        match parse_sec(&limit) {
            Ok(val) => limits.push(Limit::U64("RuntimeMaxUSec", val)),
            Err(_) => warn(&format!(
                "Failed to parse systemd.runtime_max_sec: {limit}, ignoring."
            )),
        }
    }
    if let Some(limit) = non_empty(&c.tasks_max).filter(|l| l != "infinity") {
        match safe_atou64(&limit) {
            Ok(val) => limits.push(Limit::U64("TasksMax", val)),
            Err(_) => warn(&format!(
                "Failed to parse systemd.tasks_max, ignoring: {limit}"
            )),
        }
    }
    if let Some(limit) = non_empty(&c.cpu_weight) {
        match cg_cpu_weight_parse(&limit) {
            Ok(val) => limits.push(Limit::U64("CPUWeight", val)),
            Err(_) => warn(&format!(
                "Failed to parse systemd.cpu_weight, ignoring: {limit}"
            )),
        }
    }
    if let Some(limit) = non_empty(&c.io_weight) {
        match cg_weight_parse(&limit) {
            Ok(val) => limits.push(Limit::U64("IOWeight", val)),
            Err(_) => warn(&format!(
                "Failed to parse systemd.io_weight, ignoring: {limit}"
            )),
        }
    }
    limits
}

fn create_session_message(
    s: &Session,
    bus: &Bus,
    c: &SessionContext,
    ur: &UserRecord,
    avoid_pidfd: bool,
) -> Result<Message> {
    fn text(s: &Option<String>) -> &str {
        s.as_deref().unwrap_or_default()
    }

    let mut m = if avoid_pidfd {
        let mut m = bus_message_new_method_call(bus, &BUS_LOGIN_MGR, "CreateSession")?;
        m.append_args(&(ur.uid, 0u32))?;
        m
    } else {
        let pidfd = pidref_set_self()?.fd.ok_or(Errno::ENOSYS)?;
        let mut m = bus_message_new_method_call(bus, &BUS_LOGIN_MGR, "CreateSessionWithPIDFD")?;
        m.append_args(&(ur.uid, UnixFd(pidfd)))?;
        m
    };
    m.append_args(&(
        text(&c.service),
        text(&c.type_),
        text(&c.class),
        text(&c.desktop),
        text(&c.seat),
        c.vtnr,
    ))?;
    m.append_args(&(
        text(&c.tty),
        text(&c.display),
        c.remote,
        text(&c.remote_user),
        text(&c.remote_host),
    ))?;
    if !avoid_pidfd {
        m.append_args(&(0u64,))?;
    }
    m.with_container(SD_BUS_TYPE_ARRAY, "(sv)", |m| -> Result {
        for limit in session_limits(c, &|message| s.pam.syslog(LOG_WARNING, message)) {
            match limit {
                Limit::U32(name, value) => m.append(&(name, Variant(value)))?,
                Limit::U64(name, value) => m.append(&(name, Variant(value)))?,
            }
        }
        Ok(())
    })?;
    Ok(m)
}

/// PID 1 has no Varlink interface to set the properties of the scope with.
fn can_use_varlink(c: &SessionContext) -> bool {
    [
        &c.memory_max,
        &c.runtime_max_sec,
        &c.tasks_max,
        &c.cpu_weight,
        &c.io_weight,
    ]
    .iter()
    .all(|l| l.is_none())
}

/// What logind made.
struct Reply {
    id: Option<String>,
    object_path: Option<String>,
    runtime_path: Option<String>,
    uid: u32,
    seat: Option<String>,
    vtnr: u32,
}

const REPLY_DISPATCH_TABLE: &[DispatchField<Reply>] = dispatch_table! { Reply;
    "Id", VariantType::String, json::dispatch_string, id, json::MANDATORY;
    "RuntimePath", VariantType::String, json::dispatch_path, runtime_path, json::MANDATORY;
    "UID", _, json::dispatch_uid_gid, uid, json::MANDATORY;
    "Seat", VariantType::String, json::dispatch_string, seat, 0;
    "VTNr", _, json::dispatch_uint32, vtnr, 0;
};

/// What came of an attempt to register.
enum Registered {
    Session(Reply),
    /// We are in a session already, and that is fine.
    Already,
    /// logind is not there on that way.
    Unavailable,
}

fn create_session_varlink(
    s: &Session,
    c: &SessionContext,
    ur: &UserRecord,
) -> PamResult<Registered> {
    let mut vl = match Varlink::connect_address(LOGIND_SOCKET) {
        Ok(vl) => vl,
        Err(e) => {
            s.debug_errno(
                e,
                "Failed to connect to logind via Varlink, falling back to D-Bus: %m",
            );
            return Ok(Registered::Unavailable);
        }
    };
    let error = |what: &'static str| move |e| s.error_errno(e, what);
    vl.set_allow_fd_passing_output(true).map_err(error(
        "Failed to enable output fd passing on Varlink socket: %m",
    ))?;
    vl.set_relative_timeout(LOGIN_SLOW_BUS_CALL_TIMEOUT_USEC);
    let pidref =
        pidref_set_self().map_err(error("Failed to acquire PID reference on ourselves: %m"))?;

    let parameters = Builder::new()
        .unsigned("UID", ur.uid)
        .pidref_non_null("PID", &pidref)
        .map_err(error(
            "Failed to issue io.systemd.Login.CreateSession varlink call: %m",
        ))?
        .string_non_empty("Service", c.service.as_deref())
        .enumeration("Type", c.type_.as_deref())
        .enumeration("Class", c.class.as_deref())
        .string_non_empty("Desktop", c.desktop.as_deref())
        .string_non_empty("Seat", c.seat.as_deref())
        .unsigned_non_zero("VTNr", c.vtnr)
        .string_non_empty("TTY", c.tty.as_deref())
        .string_non_empty("Display", c.display.as_deref())
        .boolean("Remote", c.remote)
        .string_non_empty("RemoteUser", c.remote_user.as_deref())
        .string_non_empty("RemoteHost", c.remote_host.as_deref())
        .strv_non_empty("ExtraDeviceAccess", &c.extra_device_access);
    let reply = vl
        .call_full("io.systemd.Login.CreateSession", parameters)
        .map_err(error(
            "Failed to issue io.systemd.Login.CreateSession varlink call: %m",
        ))?;
    if let Some(error_id) = &reply.error_id {
        if error_id == "io.systemd.Login.AlreadySessionMember" {
            s.debug(&format!("Not creating session: {error_id}"));
            return Ok(Registered::Already);
        }
        return Err(s.error_errno(
            error_to_errno(error_id, &reply.parameters),
            &format!("Varlink call io.systemd.Login.CreateSession failed: {error_id}"),
        ));
    }

    let mut p = Reply {
        id: None,
        object_path: None,
        runtime_path: None,
        uid: UID_INVALID,
        seat: None,
        vtnr: 0,
    };
    json::dispatch(
        &reply.parameters,
        REPLY_DISPATCH_TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .map_err(|e| s.error_errno(e.errno, "Failed to parse CreateSession() reply: %m"))?;
    Ok(Registered::Session(p))
}

fn create_session_dbus(s: &Session, c: &SessionContext, ur: &UserRecord) -> PamResult<Registered> {
    let bus = acquire_bus_connection(s)?;
    let create = |avoid_pidfd| {
        create_session_message(s, &bus, c, ur, avoid_pidfd)
            .map_err(|e| s.error_errno(e, "Failed to create bus message: %m"))
    };
    let mut r = bus.call(create(false)?, LOGIN_SLOW_BUS_CALL_TIMEOUT_USEC);
    if r.as_ref()
        .is_err_and(|e| e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD))
    {
        s.debug("CreateSessionWithPIDFD() API is not available, retrying with CreateSession().");
        r = bus.call(create(true)?, LOGIN_SLOW_BUS_CALL_TIMEOUT_USEC);
    }
    let reply = match r {
        Ok(reply) => reply,
        Err(e) if e.has_name(BUS_ERROR_SESSION_BUSY) => {
            s.debug(&format!("Not creating session: {}", e.bus_error_message()));
            return Ok(Registered::Already);
        }
        Err(e) => {
            s.pam.syslog(
                LOG_ERR,
                &format!("Failed to create session: {}", e.bus_error_message()),
            );
            return Err(PAM_SESSION_ERR);
        }
    };

    type Args<'a> = (
        String,
        ObjectPath<'a>,
        String,
        UnixFd,
        u32,
        String,
        u32,
        bool,
    );
    let (id, object_path, runtime_path, UnixFd(session_fd), uid, seat, vtnr, _): Args = reply
        .read_args()
        .map_err(|e| s.error_errno(e, "Failed to parse bus message: %m"))?;
    let object_path = object_path.to_string();

    // Before v258 it was a FIFO that tells logind about the end of the session, and logind may not be restarted.
    let is_fifo = fstat(session_fd.as_fd())
        .is_ok_and(|st| SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFIFO);
    if is_fifo {
        s.pam
            .set_data_fd_forever("systemd.session-fd", fd_move_above_stdio(session_fd))
            .map_err(|r| {
                s.pam
                    .syslog_pam_error(LOG_ERR, r, "Failed to install session fd: @PAMERR@")
            })?;
    }
    Ok(Registered::Session(Reply {
        id: Some(id),
        object_path: Some(object_path),
        runtime_path: Some(runtime_path),
        uid,
        seat: Some(seat),
        vtnr,
    }))
}

/// A safety net for su and sudo, where the UID changes, but not the session and thus not whose directory it is.
fn validate_runtime_directory(s: &Session, path: &str, uid: u32) -> bool {
    let bad = |message: String| {
        s.pam.syslog(LOG_ERR, &message);
        false
    };
    let ok = if !path_is_absolute(path) {
        bad(format!(
            "Provided runtime directory '{path}' is not absolute."
        ))
    } else {
        match lstat(path) {
            Err(e) => {
                s.error_errno(
                    e,
                    &format!("Failed to stat() runtime directory '{path}': %m"),
                );
                false
            }
            Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFDIR => bad(format!(
                "Runtime directory '{path}' is not actually a directory."
            )),
            Ok(st) if st.st_uid != uid => bad(format!(
                "Runtime directory '{path}' is not owned by UID {uid}, as it should."
            )),
            Ok(_) => true,
        }
    };
    if !ok {
        s.pam.syslog(
            LOG_WARNING,
            "Not setting $XDG_RUNTIME_DIR, as the directory is not in order.",
        );
    }
    ok
}

/// Registers the session, puts what logind says into the environment and `c`, and returns the runtime directory if it
/// is to be used.
pub fn register_session(
    s: &Session,
    c: &mut SessionContext,
    ur: &UserRecord,
) -> std::result::Result<Option<String>, c_int> {
    if c.class.as_deref() == Some("none") {
        s.debug("Skipping logind registration for session class none.");
        return Ok(None);
    }
    if !logind_running() {
        s.debug("Skipping logind registration as logind is not running.");
        return Ok(None);
    }

    fn e(s: &Option<String>) -> &str {
        s.as_deref().unwrap_or_default()
    }
    fn na(s: &Option<String>) -> &str {
        s.as_deref().unwrap_or("n/a")
    }
    s.debug(&format!(
        "Asking logind to create session: uid={} pid={} service={} type={} class={} desktop={} seat={} vtnr={} tty={} \
         display={} remote={} remote_user={} remote_host={}",
        ur.uid,
        std::process::id(),
        e(&c.service),
        e(&c.type_),
        e(&c.class),
        e(&c.desktop),
        e(&c.seat),
        c.vtnr,
        e(&c.tty),
        e(&c.display),
        yes_no(c.remote),
        e(&c.remote_user),
        e(&c.remote_host)
    ));
    s.debug(&format!(
        "Session limits: memory_max={} tasks_max={} cpu_weight={} io_weight={} runtime_max_sec={}",
        na(&c.memory_max),
        na(&c.tasks_max),
        na(&c.cpu_weight),
        na(&c.io_weight),
        na(&c.runtime_max_sec)
    ));

    let mut registered = Registered::Unavailable;
    if can_use_varlink(c) {
        registered = create_session_varlink(s, c, ur)?;
    }
    if matches!(registered, Registered::Unavailable) {
        registered = create_session_dbus(s, c, ur)?;
    }
    let Registered::Session(reply) = registered else {
        return Ok(None);
    };

    let runtime_path = e(&reply.runtime_path);
    s.debug(&format!(
        "Reply from logind: id={} object_path={} runtime_path={runtime_path} seat={} vtnr={} original_uid={}",
        e(&reply.id),
        na(&reply.object_path),
        reply.seat.as_deref().unwrap_or("(null)"),
        reply.vtnr,
        reply.uid
    ));

    // Whoever adds one: manager_default_environment() of the service manager has the same list.
    s.update_environment("XDG_SESSION_ID", reply.id.as_deref())?;
    s.update_environment("XDG_SESSION_TYPE", c.type_.as_deref())?;
    s.update_environment("XDG_SESSION_CLASS", c.class.as_deref())?;
    s.update_environment("XDG_SESSION_DESKTOP", c.desktop.as_deref())?;
    s.update_environment(
        "XDG_SESSION_EXTRA_DEVICE_ACCESS",
        Some(&c.extra_device_access.join(":")),
    )?;
    s.update_environment("XDG_SEAT", reply.seat.as_deref())?;
    if reply.vtnr > 0 {
        s.update_environment("XDG_VTNR", Some(&reply.vtnr.to_string()))?;
    }

    // Programs of another user, with more privileges, must not clobber the directory.
    let runtime_dir = (reply.uid == ur.uid && validate_runtime_directory(s, runtime_path, ur.uid))
        .then(|| runtime_path.to_owned());
    c.vtnr = reply.vtnr;
    c.seat = reply.seat;
    Ok(runtime_dir)
}
