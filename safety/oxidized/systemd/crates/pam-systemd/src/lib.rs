//! pam_systemd.so: `src/login/pam_systemd.c`

sd_basic::dlopen_notes! {
    required: "libpam.so.0";
}

mod context;
mod environment;
mod osc;
mod register;

#[cfg(test)]
mod tests;

use std::ffi::CStr;
use std::panic::{AssertUnwindSafe, catch_unwind};

use libc::{c_char, c_int};
use sd_basic::Errno;
use sd_basic::capability_util::{all_capabilities, capability_from_name};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::fd_move_above_stdio;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::pam_util::{
    PAM_RHOST, PAM_RUSER, PAM_SERVICE, PAM_SERVICE_ERR, PAM_SESSION_ERR, PAM_SUCCESS, PAM_TTY,
    PAM_USER_UNKNOWN, PAM_XDISPLAY, PamHandle, PamModule, pam_log_setup,
};
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::path_util::filename_is_valid;
use sd_basic::user_util::uid_is_valid;
use sd_bus::{Bus, UnixFd};
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, bus_call_method};
use sd_userdb::{UserDBFlags, UserRecord, UserRecordLoadFlags, userdb_by_name};
use sd_varlink::json::{self, Builder, FormatFlags, ParseFlags};
use sd_varlink::{Varlink, error_to_errno};

use crate::context::{SessionContext, session_context_mangle};
use crate::environment::{apply_user_record_settings, import_shell_credentials, setup_environment};
use crate::osc::{close_osc_context, open_osc_context};
use crate::register::register_session;

/// `CAP_MASK_UNSET`
const CAP_MASK_UNSET: u64 = u64::MAX;

const LOGIND_SOCKET: &str = "/run/systemd/io.systemd.Login";

/// Errors are codes of PAM, and were logged already.
type PamResult<T = ()> = Result<T, c_int>;

/// The PAM transaction, and whether to log debug messages.
struct Session {
    pam: PamModule,
    debug: bool,
}

impl Session {
    /// `pam_debug_syslog()`
    fn debug(&self, message: &str) {
        if self.debug {
            self.pam.syslog(LOG_DEBUG, message);
        }
    }

    /// `pam_debug_syslog_errno()`
    fn debug_errno(&self, e: Errno, message: &str) {
        if self.debug {
            self.pam.syslog_errno(LOG_DEBUG, e, message);
        }
    }

    fn error_errno(&self, e: Errno, message: &str) -> c_int {
        self.pam.syslog_errno(LOG_ERR, e, message)
    }

    /// The variable of the session, or else that of the process. So a unit can configure a session with Environment=
    /// without the PAM service knowing about it. su and sudo load us as set-user-ID programs, hence secure_getenv().
    fn getenv_harder(&self, key: &str) -> Option<String> {
        self.pam
            .getenv(key)
            .filter(|v| !v.is_empty())
            .or_else(|| sd_basic::env_util::secure_getenv(key).filter(|v| !v.is_empty()))
    }

    fn getenv_harder_bool(&self, key: &str, fallback: bool) -> bool {
        let Some(v) = self.getenv_harder(key) else {
            return fallback;
        };
        parse_boolean(&v).unwrap_or_else(|_| {
            self.pam.syslog(
                LOG_WARNING,
                &format!(
                    "Failed to parse environment variable value '{v}' of '{key}', falling back to using '{fallback}'."
                ),
            );
            fallback
        })
    }

    fn getenv_harder_uint32(&self, key: &str, fallback: u32) -> u32 {
        let Some(v) = self.getenv_harder(key) else {
            return fallback;
        };
        safe_atou(&v).unwrap_or_else(|_| {
            self.pam.syslog(
                LOG_WARNING,
                &format!(
                    "Failed to parse environment variable value '{v}' of '{key}' as unsigned integer, falling back to \
                     using {fallback}."
                ),
            );
            fallback
        })
    }

    /// Sets a variable of the session, or unsets it if the value is empty.
    fn update_environment(&self, key: &str, value: Option<&str>) -> PamResult {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            // libpam logs an error by itself if the variable is not set.
            if self.pam.getenv(key).is_none() {
                return Ok(());
            }
            return match self.pam.putenv(key) {
                Ok(()) | Err(sd_basic::pam_util::PAM_BAD_ITEM) => Ok(()),
                Err(r) => {
                    let message = format!("Failed to unset {key} environment variable: @PAMERR@");
                    self.pam.syslog_pam_error(LOG_WARNING, r, &message);
                    Ok(())
                }
            };
        };
        self.putenv_assign(key, value)
    }

    fn putenv_assign(&self, key: &str, value: &str) -> PamResult {
        self.pam.putenv(&format!("{key}={value}")).map_err(|r| {
            self.pam.syslog_pam_error(
                LOG_ERR,
                r,
                &format!("Failed to set environment variable {key}: @PAMERR@"),
            )
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Parameters {
    class: Option<String>,
    type_: Option<String>,
    desktop: Option<String>,
    area: Option<String>,
    inhibit_what: Option<String>,
    inhibit_why: Option<String>,
    debug: bool,
    default_capability_bounding_set: Option<u64>,
    default_capability_ambient_set: Option<u64>,
}

/// Capabilities separated by commas, since libpam splits arguments at blanks. With '~' in front they are taken from
/// all of them, or from those that were set before.
fn parse_caps(value: &str, caps: &mut Option<u64>, warn: &dyn Fn(&str)) -> Result<(), Errno> {
    let (subtract, value) = match value.strip_prefix('~') {
        Some(value) => (true, value),
        None => (false, value),
    };
    let mut value = Some(value);
    while let Some(s) = extract_first_word(
        &mut value,
        Some(","),
        ExtractFlags::DONT_COALESCE_SEPARATORS,
    )? {
        let Ok(c) = capability_from_name(&s) else {
            warn(&format!("Unknown capability, ignoring: {s}"));
            continue;
        };
        let b = caps.unwrap_or_else(|| if subtract { all_capabilities() } else { 0 });
        *caps = Some(if subtract { b & !(1 << c) } else { b | 1 << c });
    }
    Ok(())
}

fn parse_argv(args: &[String], warn: &dyn Fn(&str)) -> Parameters {
    let mut a = Parameters::default();
    for arg in args {
        let Some((key, p)) = arg.split_once('=') else {
            if arg == "debug" {
                a.debug = true;
            } else {
                warn(&format!("Unknown parameter '{arg}', ignoring."));
            }
            continue;
        };
        let value = Some(p.to_owned());
        match key {
            "class" => a.class = value,
            "type" => a.type_ = value,
            "desktop" => a.desktop = value,
            "area" if !p.is_empty() && !filename_is_valid(p) => {
                warn(&format!(
                    "Area name specified among PAM module parameters is not valid, ignoring: {p}"
                ));
            }
            "area" => a.area = value,
            "inhibit" => a.inhibit_what = value,
            "inhibit-why" => a.inhibit_why = value,
            "debug" => match parse_boolean(p) {
                Ok(b) => a.debug = b,
                Err(_) => warn(&format!("Failed to parse debug= argument, ignoring: {p}")),
            },
            "default-capability-bounding-set" => {
                if parse_caps(p, &mut a.default_capability_bounding_set, warn).is_err() {
                    warn(&format!(
                        "Failed to parse default-capability-bounding-set= argument, ignoring: {p}"
                    ));
                }
            }
            "default-capability-ambient-set" => {
                if parse_caps(p, &mut a.default_capability_ambient_set, warn).is_err() {
                    warn(&format!(
                        "Failed to parse default-capability-ambient-set= argument, ignoring: {p}"
                    ));
                }
            }
            _ => warn(&format!("Unknown parameter '{arg}', ignoring.")),
        }
    }
    a
}

/// The record that pam_systemd_home left for us, or else a new one, which we leave for others.
fn acquire_user_record(pam: &PamModule) -> PamResult<UserRecord> {
    let error = |e, message: &str| pam.syslog_errno(LOG_ERR, e, message);
    let username = pam
        .user()
        .map_err(|r| pam.syslog_pam_error(LOG_ERR, r, "Failed to get user name: @PAMERR@"))?;
    let Some(username) = username.filter(|u| !u.is_empty()) else {
        return Err(pam.syslog_pam_error(LOG_ERR, PAM_SERVICE_ERR, "User name not valid."));
    };

    let field = format!("systemd-user-record-{username}");
    // SAFETY: this name is for a string with JSON in it, which our modules agree about.
    let cached = unsafe { pam.data_string(&field) }.map_err(|r| {
        pam.syslog_pam_error(LOG_ERR, r, "Failed to get PAM user record data: @PAMERR@")
    })?;

    let ur = if let Some(text) = cached {
        let v = json::parse(&text, ParseFlags::MUST_BE_OBJECT)
            .map_err(|e| error(e.into(), "Failed to parse JSON user record: %m"))?;
        let flags = UserRecordLoadFlags::LOAD_REFUSE_SECRET | UserRecordLoadFlags::PERMISSIVE;
        let ur =
            UserRecord::load(&v, flags).map_err(|e| error(e, "Failed to load user record: %m"))?;
        if !ur.matches_user_name(&username) {
            let message = "Acquired user record does not match user name.";
            return Err(pam.syslog_pam_error(LOG_ERR, PAM_SERVICE_ERR, message));
        }
        ur
    } else {
        let ur = userdb_by_name(&username, None, UserDBFlags::empty()).map_err(|e| {
            error(e, "Failed to get user record: %m");
            PAM_USER_UNKNOWN
        })?;
        if !uid_is_valid(ur.uid) {
            let message = format!("User record of user '{username}' has no UID, refusing.");
            return Err(pam.syslog_pam_error(LOG_ERR, PAM_USER_UNKNOWN, &message));
        }
        let text = json::format(&ur.json, FormatFlags::empty())
            .map_err(|e| error(e, "Failed to format user JSON: %m"))?;
        pam.set_data_string(&field, &text).map_err(|r| {
            let message = format!("Failed to set PAM user record data '{field}': @PAMERR@");
            pam.syslog_pam_error(LOG_ERR, r, &message)
        })?;
        ur
    };

    if !uid_is_valid(ur.uid) {
        return Err(pam.syslog_pam_error(
            LOG_ERR,
            PAM_SERVICE_ERR,
            "Acquired user record does not have a UID.",
        ));
    }
    Ok(ur)
}

/// `pam_acquire_bus_connection()`. Upstream keeps the connection with the session, but every user of it disconnects
/// it at once when done, so there is nothing to keep: a session lasts too long for a connection nobody reads.
fn acquire_bus_connection(s: &Session) -> PamResult<Bus> {
    let bus =
        Bus::open_system().map_err(|e| s.error_errno(e, "Failed to connect to system bus: %m"))?;
    s.debug(&format!(
        "New sd-bus connection (system-bus-pam-systemd-{}) opened.",
        std::process::id()
    ));
    Ok(bus)
}

fn acquire_inhibit_lock(s: &Session, what: &str, why: Option<&str>) -> PamResult {
    let bus = acquire_bus_connection(s)?;
    let service = s.pam.item(PAM_SERVICE).ok().flatten();
    let args = (
        what,
        service.as_deref().unwrap_or("pam_systemd"),
        why.unwrap_or("Active PAM session"),
        "block",
    );
    let reply = bus_call_method(&bus, &BUS_LOGIN_MGR, "Inhibit", &args).map_err(|e| {
        s.pam.syslog(
            LOG_WARNING,
            &format!("Failed to acquire inhibit lock: {}", e.bus_error_message()),
        );
        PAM_SESSION_ERR
    })?;
    let UnixFd(fd) = reply
        .read()
        .map_err(|e| s.error_errno(e, "Failed to parse bus message: %m"))?;
    s.pam
        .set_data_fd("systemd.inhibit-fd", fd_move_above_stdio(fd))
        .map_err(|r| {
            s.pam
                .syslog_pam_error(LOG_ERR, r, "Failed to store inhibit lock fd: @PAMERR@")
        })?;
    s.debug(&format!("Acquired inhibit lock for '{what}'."));
    Ok(())
}

fn acquire_context(s: &Session, a: &Parameters) -> PamResult<SessionContext> {
    let item = |item| {
        s.pam.item(item).map_err(|r| {
            s.pam
                .syslog_pam_error(LOG_ERR, r, "Failed to get PAM items: @PAMERR@")
        })
    };
    let data = |name| {
        // SAFETY: these names are for strings, see pam_systemd(8).
        unsafe { s.pam.data_string(name) }.map_err(|r| {
            s.pam
                .syslog_pam_error(LOG_ERR, r, "Failed to get PAM data: @PAMERR@")
        })
    };
    let env = |key, fallback: &Option<String>| s.getenv_harder(key).or_else(|| fallback.clone());
    let extra = s
        .getenv_harder("XDG_SESSION_EXTRA_DEVICE_ACCESS")
        .unwrap_or_default();
    Ok(SessionContext {
        service: item(PAM_SERVICE)?,
        display: item(PAM_XDISPLAY)?,
        tty: item(PAM_TTY)?,
        remote_user: item(PAM_RUSER)?,
        remote_host: item(PAM_RHOST)?,
        seat: env("XDG_SEAT", &None),
        vtnr: s.getenv_harder_uint32("XDG_VTNR", 0),
        type_: env("XDG_SESSION_TYPE", &a.type_),
        class: env("XDG_SESSION_CLASS", &a.class),
        desktop: env("XDG_SESSION_DESKTOP", &a.desktop),
        area: env("XDG_AREA", &a.area),
        incomplete: s.getenv_harder_bool("XDG_SESSION_INCOMPLETE", false),
        extra_device_access: extra
            .split(':')
            .filter(|d| !d.is_empty())
            .map(str::to_owned)
            .collect(),
        remote: false,
        memory_max: data("systemd.memory_max")?,
        tasks_max: data("systemd.tasks_max")?,
        cpu_weight: data("systemd.cpu_weight")?,
        io_weight: data("systemd.io_weight")?,
        runtime_max_sec: data("systemd.runtime_max_sec")?,
    })
}

fn open_session(pam: PamModule, args: &[String]) -> PamResult {
    let a = parse_argv(args, &|message| pam.syslog(LOG_WARNING, message));
    let s = Session {
        pam,
        debug: a.debug,
    };
    s.debug("pam-systemd: initializing...");

    let ur = acquire_user_record(&s.pam)?;
    let mut c = acquire_context(&s, &a)?;
    let inhibit_what = s.getenv_harder("XDG_SESSION_INHIBIT").or(a.inhibit_what);
    let inhibit_why = s.getenv_harder("XDG_SESSION_INHIBIT_WHY").or(a.inhibit_why);

    session_context_mangle(&mut c, &ur, &|level, message| {
        if level != LOG_DEBUG || s.debug {
            s.pam.syslog(level, message);
        }
    });

    let runtime_dir = register_session(&s, &mut c, &ur)?;

    if let Some(what) = inhibit_what {
        // The session is fine without it.
        let _ = acquire_inhibit_lock(&s, &what, inhibit_why.as_deref());
    }
    import_shell_credentials(&s)?;
    setup_environment(&s, &ur, runtime_dir.as_deref(), c.area.as_deref())?;
    apply_user_record_settings(
        &s,
        &ur,
        &c,
        a.default_capability_bounding_set.unwrap_or(CAP_MASK_UNSET),
        a.default_capability_ambient_set.unwrap_or(CAP_MASK_UNSET),
    )?;
    open_osc_context(&s, c.type_.as_deref(), &ur)
}

/// `false` if logind is not there on that way.
fn release_session_varlink(s: &Session, id: &str) -> PamResult<bool> {
    let mut vl = match Varlink::connect_address(LOGIND_SOCKET) {
        Ok(vl) => vl,
        Err(e) => {
            s.debug_errno(
                e,
                "Failed to connect to logind via Varlink, falling back to D-Bus: %m",
            );
            return Ok(false);
        }
    };
    let parameters = Builder::new().string("Id", id);
    let reply = vl
        .call_full("io.systemd.Login.ReleaseSession", parameters)
        .map_err(|e| {
            s.error_errno(
                e,
                "Failed to issue io.systemd.Login.ReleaseSession varlink call: %m",
            )
        })?;
    match &reply.error_id {
        None => Ok(true),
        Some(error_id) => Err(s.error_errno(
            error_to_errno(error_id, &reply.parameters),
            &format!("Varlink call io.systemd.Login.ReleaseSession failed: {error_id}"),
        )),
    }
}

fn close_session(pam: PamModule, args: &[String]) -> PamResult {
    let a = parse_argv(args, &|message| pam.syslog(LOG_WARNING, message));
    let s = Session {
        pam,
        debug: a.debug,
    };
    s.debug("pam-systemd: shutting down...");

    let _ = close_osc_context(&s);
    let _ = s.pam.unset_data("systemd.inhibit-fd");

    let Some(id) = s.pam.getenv("XDG_SESSION_ID") else {
        return Ok(());
    };
    if release_session_varlink(&s, &id)? {
        return Ok(());
    }
    let bus = acquire_bus_connection(&s)?;
    bus_call_method(&bus, &BUS_LOGIN_MGR, "ReleaseSession", &(id.as_str(),)).map_err(|e| {
        let message = format!("Failed to release session: {}", e.bus_error_message());
        s.pam.syslog_pam_error(LOG_ERR, PAM_SESSION_ERR, &message)
    })?;
    Ok(())
}

/// Runs a function of the module. A panic must not get into libpam, and is an error like any other there.
///
/// # Safety
///
/// The arguments are those libpam called us with.
unsafe fn hook(
    pamh: *mut PamHandle,
    argc: c_int,
    argv: *const *const c_char,
    f: fn(PamModule, &[String]) -> PamResult,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the handle is valid during the call.
        let Ok(pam) = (unsafe { PamModule::new(pamh) }) else {
            return PAM_SERVICE_ERR;
        };
        pam_log_setup();
        let args: Vec<String> = (0..argc.max(0) as usize)
            .map(|i| {
                // SAFETY: libpam passes an array of `argc` pointers.
                let arg = unsafe { argv.add(i) };
                // SAFETY: it is inside of that array.
                let arg = unsafe { *arg };
                // SAFETY: each of them is a string that lives as long as the call.
                unsafe { CStr::from_ptr(arg) }
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        f(pam, &args).err().unwrap_or(PAM_SUCCESS)
    }))
    .unwrap_or(PAM_SERVICE_ERR)
}

/// # Safety
///
/// libpam calls this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_open_session(
    pamh: *mut PamHandle,
    _flags: c_int,
    argc: c_int,
    argv: *const *const c_char,
) -> c_int {
    // SAFETY: up to libpam.
    unsafe { hook(pamh, argc, argv, open_session) }
}

/// # Safety
///
/// libpam calls this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_close_session(
    pamh: *mut PamHandle,
    _flags: c_int,
    argc: c_int,
    argv: *const *const c_char,
) -> c_int {
    // SAFETY: up to libpam.
    unsafe { hook(pamh, argc, argv, close_session) }
}
