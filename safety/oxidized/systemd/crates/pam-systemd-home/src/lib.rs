//! pam_systemd_home.so: `src/home/pam_systemd_home.c`

sd_basic::dlopen_notes! {
    required: "libpam.so.0";
}

mod acquire;
mod errors;

#[cfg(test)]
mod tests;

use std::ffi::{CStr, CString};
use std::panic::{AssertUnwindSafe, catch_unwind};

use libc::{c_char, c_int};
use sd_basic::Errno;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::pam_util::*;
use sd_basic::parse_util::parse_boolean;
use sd_basic::time::{USEC_PER_SEC, format_timespan, now};
use sd_bus::names::BUS_ERROR_HOME_BUSY;
use sd_bus::{Bus, Message};
use sd_bus_shared::bus_locator::{BUS_HOME_MGR, bus_message_new_method_call};
use sd_home_shared::{
    HOME_SLOW_BUS_CALL_TIMEOUT_USEC, SecretRecord, bus_message_append_secret, erase_string,
    user_record_set_password,
};
use sd_userdb::UserRecord;

use crate::acquire::{acquire_home, acquire_user_record, release_home_fd};
use crate::errors::handle_generic_user_record_error;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct AcquireHomeFlags: u32 {
        const MUST_AUTHENTICATE = 1 << 0;
        const PLEASE_SUSPEND = 1 << 1;
        const REF_ANYWAY = 1 << 2;
    }
}

/// Errors are codes of PAM.
type PamResult<T = ()> = Result<T, c_int>;

/// A message in the language of the user, "%s" standing for `arg`.
fn translate(message: &'static CStr, arg: &str) -> String {
    unsafe extern "C" {
        fn dgettext(domainname: *const c_char, msgid: *const c_char) -> *mut c_char;
    }
    // SAFETY: both arguments are strings that live for good.
    let text = unsafe { dgettext(c"systemd".as_ptr(), message.as_ptr()) };
    // SAFETY: this is a string that is never freed, the message itself if there is no translation.
    let text = unsafe { CStr::from_ptr(text) };
    text.to_string_lossy().replacen("%s", arg, 1)
}

/// The connection that the hooks share. The names say which module it belongs to, and which process.
#[derive(Clone)]
struct CachedBus {
    bus: Bus,
    id: String,
}

impl PamData for CachedBus {
    fn cleanup(self, pam: &PamModule, forked: bool) {
        if forked {
            // test/units/end.sh looks for this text.
            let message = format!(
                "Warning: cannot close sd-bus connection ({}) after fork when it was opened before the fork.",
                self.id
            );
            pam.syslog(LOG_DEBUG, &message);
            // It is the parent's, and must not be closed here.
            let _ = std::mem::ManuallyDrop::new(self);
        }
    }
}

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

    fn error_errno(&self, e: Errno, message: &str) -> c_int {
        self.pam.syslog_errno(LOG_ERR, e, message)
    }

    fn error_pam(&self, r: c_int, message: &str) -> c_int {
        self.pam.syslog_pam_error(LOG_ERR, r, message)
    }

    fn show(&self, style: c_int, message: &'static CStr, arg: &str) {
        let _ = self.pam.prompt_graceful(style, &translate(message, arg));
    }

    fn show_error(&self, message: &'static CStr, arg: &str) {
        self.show(PAM_ERROR_MSG, message, arg);
    }

    fn user(&self) -> PamResult<String> {
        self.pam
            .user()
            .map_err(|r| self.error_pam(r, "Failed to get user name: @PAMERR@"))?
            .filter(|u| !u.is_empty())
            .ok_or_else(|| self.error_pam(PAM_SERVICE_ERR, "User name not set."))
    }

    /// An item that is a string, empty if it is not set.
    fn item(&self, item: c_int, error: &str) -> PamResult<String> {
        let item = self.pam.item(item).map_err(|r| self.error_pam(r, error))?;
        Ok(item.unwrap_or_default())
    }

    fn bus_cache_id() -> String {
        format!("system-bus-pam-systemd-home-{}", std::process::id())
    }

    /// `pam_acquire_bus_connection()`: a connection for as long as the transaction lasts, or until
    /// `disconnect_bus()`.
    fn acquire_bus_connection(&self) -> PamResult<Bus> {
        let id = Self::bus_cache_id();
        // SAFETY: only we use this name.
        let cached = unsafe { self.pam.data_value::<CachedBus>(&id) }
            .map_err(|r| self.error_pam(r, "Failed to get bus connection: @PAMERR@"))?;
        if let Some(cached) = cached {
            return Ok(cached.bus);
        }
        let bus = Bus::open_system()
            .map_err(|e| self.error_errno(e, "Failed to connect to system bus: %m"))?;
        let cached = CachedBus {
            bus: bus.clone(),
            id: id.clone(),
        };
        self.pam
            .set_data_value(&id, cached)
            .map_err(|r| self.error_pam(r, "Failed to set PAM bus data: @PAMERR@"))?;
        self.debug(&format!("New sd-bus connection ({id}) opened."));
        Ok(bus)
    }

    fn disconnect_bus(&self) {
        let id = Self::bus_cache_id();
        // SAFETY: only we use this name.
        let cached = unsafe { self.pam.data_value::<CachedBus>(&id) };
        if matches!(cached, Ok(Some(_)))
            && let Err(r) = self.pam.unset_data(&id)
        {
            self.error_pam(
                r,
                "Failed to release PAM user record data, ignoring: @PAMERR@",
            );
        }
    }

    /// Calls a method of homed. The outer error is about making the message, and logged already.
    fn call_home(
        &self,
        bus: &Bus,
        member: &str,
        fill: impl FnOnce(&mut Message) -> sd_basic::Result,
    ) -> PamResult<sd_bus::BusResult<Message>> {
        let m = bus_message_new_method_call(bus, &BUS_HOME_MGR, member).and_then(|mut m| {
            fill(&mut m)?;
            Ok(m)
        });
        let m = m.map_err(|e| self.error_errno(e, "Failed to create bus message: %m"))?;
        Ok(bus.call(m, HOME_SLOW_BUS_CALL_TIMEOUT_USEC))
    }
}

/// The arguments of the module that concern `flags`, and whether to debug.
fn parse_argv(args: &[String], flags: &mut AcquireHomeFlags, warn: &dyn Fn(&str)) -> bool {
    let mut debug = false;
    for arg in args {
        if let Some(v) = arg.strip_prefix("suspend=") {
            match parse_boolean(v) {
                Ok(b) => flags.set(AcquireHomeFlags::PLEASE_SUSPEND, b),
                Err(_) => warn(&format!("Failed to parse suspend= argument, ignoring: {v}")),
            }
        } else if arg == "debug" {
            debug = true;
        } else if let Some(v) = arg.strip_prefix("debug=") {
            match parse_boolean(v) {
                Ok(b) => debug = b,
                Err(_) => warn(&format!("Failed to parse debug= argument, ignoring: {v}")),
            }
        } else {
            warn(&format!("Unknown parameter '{arg}', ignoring."));
        }
    }
    debug
}

/// Whether to suspend is up to the code of a display manager rather than its configuration, hence a variable: of
/// the PAM transaction, or else of the process.
fn parse_env(pam: &PamModule) -> AcquireHomeFlags {
    let mut flags = AcquireHomeFlags::empty();
    let v = pam
        .getenv("SYSTEMD_HOME_SUSPEND")
        .or_else(|| sd_basic::env_util::secure_getenv("SYSTEMD_HOME_SUSPEND"));
    if let Some(v) = v {
        match parse_boolean(&v) {
            Ok(b) => flags.set(AcquireHomeFlags::PLEASE_SUSPEND, b),
            Err(_) => pam.syslog(
                LOG_WARNING,
                &format!("Failed to parse $SYSTEMD_HOME_SUSPEND argument, ignoring: {v}"),
            ),
        }
    }
    flags
}

fn begin(pam: PamModule, args: &[String], what: &str) -> (Session, AcquireHomeFlags) {
    let mut flags = parse_env(&pam);
    let debug = parse_argv(args, &mut flags, &|m| pam.syslog(LOG_WARNING, m));
    let s = Session { pam, debug };
    s.debug(&format!("pam-systemd-homed: {what}..."));
    (s, flags)
}

fn authenticate(pam: PamModule, _: c_int, args: &[String]) -> PamResult {
    let (s, flags) = begin(pam, args, "authenticating");
    acquire_home(&s, flags | AcquireHomeFlags::MUST_AUTHENTICATE)
}

/// The fallback shell asks on the terminal. So there must be one: no X11 display, and neither "cron", which crond
/// says for whatever reason, nor something with a colon, as graphical logins do. ssh says "ssh", which is fine.
fn fallback_shell_can_work(s: &Session) -> PamResult<AcquireHomeFlags> {
    let error = "Failed to get PAM items: @PAMERR@";
    let tty = s.pam.item(PAM_TTY).map_err(|r| s.error_pam(r, error))?;
    let display = s.item(PAM_XDISPLAY, error)?;
    let works = display.is_empty() && tty.is_some_and(|t| !t.contains(':') && t != "cron");
    Ok(if works {
        AcquireHomeFlags::REF_ANYWAY
    } else {
        AcquireHomeFlags::empty()
    })
}

fn open_session(pam: PamModule, _: c_int, args: &[String]) -> PamResult {
    let (s, mut flags) = begin(pam, args, "starting session");
    flags |= fallback_shell_can_work(&s)?;

    let r = acquire_home(&s, flags);
    // The session may last long, and the bus does not like clients that never read anything.
    s.disconnect_bus();
    match r {
        // Not managed by homed, which is no reason to complain.
        Err(PAM_USER_UNKNOWN) => return Ok(()),
        r => r?,
    }

    let suspend = u8::from(flags.contains(AcquireHomeFlags::PLEASE_SUSPEND));
    for (assignment, name) in [
        ("SYSTEMD_HOME=1".to_owned(), "SYSTEMD_HOME"),
        (
            format!("SYSTEMD_HOME_SUSPEND={suspend}"),
            "SYSTEMD_HOME_SUSPEND",
        ),
    ] {
        s.pam.putenv(&assignment).map_err(|r| {
            s.error_pam(
                r,
                &format!("Failed to set PAM environment variable ${name}: @PAMERR@"),
            )
        })?;
    }
    Ok(())
}

fn close_session(pam: PamModule, _: c_int, args: &[String]) -> PamResult {
    let debug = parse_argv(args, &mut AcquireHomeFlags::empty(), &|m| {
        pam.syslog(LOG_WARNING, m)
    });
    let s = Session { pam, debug };
    s.debug("pam-systemd-homed: closing session...");

    let username = s.user()?;
    // As long as we have a reference ourselves, ReleaseHome() cannot do anything.
    if !release_home_fd(&s, &username)? {
        return Ok(());
    }

    let bus = s.acquire_bus_connection()?;
    if let Err(e) = s.call_home(&bus, "ReleaseHome", |m| m.append(username.as_str()))? {
        if !e.has_name(BUS_ERROR_HOME_BUSY) {
            let message = format!("Failed to release user home: {}", e.bus_error_message());
            return Err(s.error_pam(PAM_SESSION_ERR, &message));
        }
        let message =
            format!("Not deactivating home directory of {username}, as it is still used.");
        s.pam.syslog(LOG_NOTICE, &message);
    }
    Ok(())
}

fn acct_mgmt(pam: PamModule, _: c_int, args: &[String]) -> PamResult {
    let (s, mut flags) = begin(pam, args, "starting account management");
    flags |= fallback_shell_can_work(&s)?;
    acquire_home(&s, flags)?;
    let ur = acquire_user_record(&s, None)?;

    if let Err(e) = ur.test_blocked() {
        let message = match e {
            Errno::ESTALE => {
                let message = format!(
                    "User record for '{}' is newer than current system time, assuming incorrect system clock, allowing access.",
                    ur.user_name.as_deref().unwrap_or("(null)")
                );
                s.pam.syslog(LOG_WARNING, &message);
                None
            }
            Errno::ENOLCK => Some(c"User record is blocked, prohibiting access."),
            Errno::EL2HLT => Some(c"User record is not valid yet, prohibiting access."),
            Errno::EL3HLT => Some(c"User record is not valid anymore, prohibiting access."),
            _ => Some(c"User record not valid, prohibiting access."),
        };
        if let Some(message) = message {
            s.show_error(message, "");
            return Err(PAM_ACCT_EXPIRED);
        }
    }

    let t = ur.ratelimit_next_try();
    let n = now(libc::CLOCK_REALTIME);
    if t != u64::MAX && t > n {
        s.show_error(
            c"Too many logins, try again in %s.",
            &format_timespan(t - n, USEC_PER_SEC),
        );
        return Err(PAM_MAXTRIES);
    }

    let (message, r) = match ur.test_password_change_required() {
        // `EROFS` says that it could not be changed, but it need not be.
        Ok(()) | Err(Errno::EROFS) => return Ok(()),
        Err(Errno::ESTALE) => {
            s.pam.syslog(
                LOG_WARNING,
                "Couldn't check if password change is required, last change is in the future, system clock likely wrong.",
            );
            return Ok(());
        }
        Err(Errno::EKEYREVOKED) => (c"Password change required.", Err(PAM_NEW_AUTHTOK_REQD)),
        Err(Errno::EOWNERDEAD) => (
            c"Password expired, change required.",
            Err(PAM_NEW_AUTHTOK_REQD),
        ),
        // Somebody with a security token could do without, but this distinction is not made.
        Err(Errno::EKEYREJECTED) => (
            c"Password is expired, but can't change, refusing login.",
            Err(PAM_AUTHTOK_EXPIRED),
        ),
        Err(Errno::EKEYEXPIRED) => (c"Password will expire soon, please change.", Ok(())),
        Err(_) => (
            c"User record not valid, prohibiting access.",
            Err(PAM_AUTHTOK_EXPIRED),
        ),
    };
    s.show_error(message, "");
    r
}

fn chauthtok(pam: PamModule, sm_flags: c_int, args: &[String]) -> PamResult {
    let debug = parse_argv(args, &mut AcquireHomeFlags::empty(), &|m| {
        pam.syslog(LOG_WARNING, m)
    });
    let s = Session { pam, debug };
    s.debug("pam-systemd-homed: starting authentication token management...");

    let ur = acquire_user_record(&s, None)?;
    let user_name = ur.user_name.clone().unwrap_or_default();

    let error = "Failed to get cached passwords: @PAMERR@";
    let old_password = s.item(PAM_OLDAUTHTOK, error)?;
    let mut new_password = s.item(PAM_AUTHTOK, error)?;
    if new_password.is_empty() {
        let password = s
            .pam
            .authtok(None, "New password: ")
            .map_err(|r| s.error_pam(r, "Failed to get new password: @PAMERR@"))?
            .unwrap_or_default();
        if password.is_empty() {
            s.debug("Password request aborted.");
            return Err(PAM_AUTHTOK_ERR);
        }
        // In lower case, since PAM puts "Retype" in front.
        new_password = s
            .pam
            .authtok(Some(&password), "new password: ")
            .map_err(|r| s.error_pam(r, "Failed to get password again: @PAMERR@"))?
            .unwrap_or_default();
    }
    // The passwords are cached and checked, which is all that the first round is for.
    if sm_flags & PAM_PRELIM_CHECK != 0 {
        return Ok(());
    }

    let mut old_secret = SecretRecord::from(UserRecord::new());
    if !old_password.is_empty() {
        store_password(&mut old_secret, old_password)
            .map_err(|e| s.error_errno(e, "Failed to store old password: %m"))?;
    }
    let mut new_secret = SecretRecord::from(UserRecord::new());
    store_password(&mut new_secret, new_password)
        .map_err(|e| s.error_errno(e, "Failed to store new password: %m"))?;

    let bus = s.acquire_bus_connection()?;
    for _ in 0..5 {
        let r = s.call_home(&bus, "ChangePasswordHome", |m| {
            m.append(user_name.as_str())?;
            bus_message_append_secret(m, &new_secret)?;
            bus_message_append_secret(m, &old_secret)
        })?;
        let Err(e) = r else {
            s.pam.syslog(
                LOG_NOTICE,
                &format!("Successfully changed password for user {user_name}."),
            );
            return Ok(());
        };
        handle_generic_user_record_error(&s, &user_name, Some(&mut old_secret), &e).inspect_err(
            |r| {
                if *r == PAM_CONV_ERR {
                    s.error_pam(*r, "Failed to prompt for password/prompt.");
                }
            },
        )?;
    }
    let message = format!("Failed to change password for user {user_name}: @PAMERR@");
    Err(s.pam.syslog_pam_error(LOG_NOTICE, PAM_MAXTRIES, &message))
}

/// Adds a password to the secrets, and overwrites what is left of it.
fn store_password(secret: &mut UserRecord, password: String) -> sd_basic::Result {
    let mut password = [password];
    let r = user_record_set_password(secret, &password, true);
    erase_string(&mut password[0]);
    r
}

type Hook = fn(PamModule, c_int, &[String]) -> PamResult;

/// Runs a function of the module. A panic must not get into libpam, and is an error like any other there.
///
/// # Safety
///
/// The arguments are those libpam called us with.
unsafe fn hook(
    pamh: *mut PamHandle,
    flags: c_int,
    argc: c_int,
    argv: *const *const c_char,
    f: Hook,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the handle is valid during the call.
        let Ok(pam) = (unsafe { PamModule::new(pamh) }) else {
            return PAM_SERVICE_ERR;
        };
        pam_log_setup();
        let args: &[*const c_char] = match usize::try_from(argc) {
            // SAFETY: libpam gives us an array of that many strings, which it keeps until we return.
            Ok(n @ 1..) => unsafe { std::slice::from_raw_parts(argv, n) },
            // There may be no array then.
            _ => &[],
        };
        let args: Vec<String> = args
            .iter()
            // SAFETY: see above, each of them is a string.
            .map(|arg| unsafe { CStr::from_ptr(*arg) })
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        f(pam, flags, &args).err().unwrap_or(PAM_SUCCESS)
    }))
    .unwrap_or(PAM_SERVICE_ERR)
}

macro_rules! hooks {
    ($($name:ident: $f:ident),+ $(,)?) => { $(
        /// # Safety
        ///
        /// libpam calls this.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            pamh: *mut PamHandle,
            flags: c_int,
            argc: c_int,
            argv: *const *const c_char,
        ) -> c_int {
            // SAFETY: up to libpam.
            unsafe { hook(pamh, flags, argc, argv, $f) }
        }
    )+ };
}

hooks! {
    pam_sm_authenticate: authenticate,
    pam_sm_open_session: open_session,
    pam_sm_close_session: close_session,
    pam_sm_acct_mgmt: acct_mgmt,
    pam_sm_chauthtok: chauthtok,
}

/// # Safety
///
/// libpam calls this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_setcred(
    _: *mut PamHandle,
    _: c_int,
    _: c_int,
    _: *const *const c_char,
) -> c_int {
    PAM_SUCCESS
}

fn c_string(s: &Session, value: &str) -> PamResult<CString> {
    let Ok(value) = CString::new(value) else {
        return Err(s.error_errno(Errno::EINVAL, "Failed to store password: %m"));
    };
    Ok(value)
}
