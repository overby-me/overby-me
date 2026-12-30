//! `pam_unix_acct.c`, `pam_unix_sess.c`, and what they need of `support.c` and `passverify.c`: accounts in /etc/shadow, and messages about sessions.
//!
//! In C a program that is set-user-ID root, `unix_chkpwd`, reads /etc/shadow. Here this process does, and who cannot read it gets the answer that
//! there is nothing to be known, which is an error.

use std::ffi::{CStr, CString, c_int};
use std::time::{SystemTime, UNIX_EPOCH};

use sd_basic::log::{LOG_CRIT, LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING};
use sd_basic::pam_util::*;

use super::{Call, account};
use crate::dispatch::Choice;
use crate::handle::log_as_program;
use crate::modutil::{pam_modutil_getlogin, pam_modutil_getspnam, search_key};

/// What an argument has to begin with. The order counts.
const OPTIONS: [&str; 25] = [
    "audit",
    "use_first_pass",
    "try_first_pass",
    "authtok_type=",
    "use_authtok",
    "shadow",
    "md5",
    "nullok",
    "debug",
    "nodelay",
    "nis",
    "likeauth",
    "remember=",
    "noreap",
    "broken_shadow",
    "sha256",
    "sha512",
    "rounds=",
    "blowfish",
    "minlen=",
    "quiet",
    "no_pass_expiry",
    "gost_yescrypt",
    "yescrypt",
    "nullresetok",
];
const HASHES: [&str; 6] = [
    "md5",
    "sha256",
    "sha512",
    "blowfish",
    "gost_yescrypt",
    "yescrypt",
];

#[derive(Default)]
struct Options {
    broken_shadow: bool,
    quiet: bool,
    no_pass_expiry: bool,
}

/// `_set_ctrl()`: most options are about passwords, and only checked.
fn parse_args(call: &Call) -> Options {
    if let Some(method) = search_key(c"/etc/login.defs", b"ENCRYPT_METHOD") {
        let method = String::from_utf8_lossy(&method);
        let known = |h: &&str| {
            method
                .get(..h.len())
                .is_some_and(|m| m.eq_ignore_ascii_case(h))
        };
        if !HASHES.iter().any(known) {
            let message = format!("unrecognized ENCRYPT_METHOD value [{method}]");
            call.log(LOG_WARNING, &message);
        }
    }
    let mut o = Options::default();
    for arg in call.args() {
        let known = OPTIONS.iter().find(|t| arg.starts_with(**t));
        match known.copied() {
            Some("broken_shadow") => o.broken_shadow = true,
            Some("quiet") => o.quiet = true,
            Some("no_pass_expiry") => o.no_pass_expiry = true,
            Some(t @ ("remember=" | "minlen=" | "rounds=")) => {
                let t = t.trim_end_matches('=');
                let message = format!("option {t} not allowed for this module type");
                call.log(LOG_ERR, &message);
            }
            Some(_) => {}
            None => call.log(LOG_ERR, &format!("unrecognized option [{arg}]")),
        }
    }
    o
}

/// The numbers of an entry in /etc/shadow, in days. What is not there is negative.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Expiry {
    pub last_change: i64,
    pub min: i64,
    pub max: i64,
    pub warn: i64,
    pub inactive: i64,
    pub expires: i64,
}

impl Expiry {
    fn of(call: &Call, user: &str) -> Option<Self> {
        let name = CString::new(user).ok()?;
        // SAFETY: a handle and a string.
        let entry = unsafe { pam_modutil_getspnam(call.handle.as_ptr(), name.as_ptr()) };
        // SAFETY: NULL, or an entry that belongs to the handle.
        let e = unsafe { entry.as_ref() }.filter(|e| !e.sp_pwdp.is_null())?;
        Some(Self {
            last_change: e.sp_lstchg,
            min: e.sp_min,
            max: e.sp_max,
            warn: e.sp_warn,
            inactive: e.sp_inact,
            expires: e.sp_expire,
        })
    }

    /// `check_shadow_expiry()`: the code, and how many days are left if that is worth a word.
    pub(crate) fn check(&self, today: i64) -> (c_int, i64) {
        if self.expires >= 0 && today >= self.expires {
            return (PAM_ACCT_EXPIRED, -1);
        }
        if self.last_change == 0 {
            return (PAM_NEW_AUTHTOK_REQD, 0);
        }
        // Passwords do not age, or the clock is wrong.
        if self.last_change < 0 || today < self.last_change {
            return (PAM_SUCCESS, -1);
        }
        let passed = today - self.last_change;
        let mut left = -1;
        if self.max >= 0 {
            if self.inactive >= 0 {
                let end = self.max.saturating_add(self.inactive);
                if passed >= end {
                    return (PAM_AUTHTOK_EXPIRED, end - passed);
                }
            }
            if passed >= self.max {
                return (PAM_NEW_AUTHTOK_REQD, -1);
            }
            if self.warn > 0 && (self.warn > self.max || passed >= self.max - self.warn) {
                left = self.max - passed;
            }
        }
        if self.min > 0 && passed < self.min {
            return (PAM_AUTHTOK_ERR, left);
        }
        (PAM_SUCCESS, left)
    }
}

/// `is_pwd_shadowed()`
fn is_shadowed(name: &str, password: &str) -> bool {
    password == "x" || password.strip_prefix("##") == Some(name)
}

/// `_unix_verify_user()`
fn verify(call: &Call, o: &Options, user: &str) -> (c_int, i64) {
    let Some(a) = account(user) else {
        let message = format!("could not identify user (from getpwnam({user}))");
        call.log(LOG_ERR, &message);
        return (PAM_USER_UNKNOWN, -1);
    };
    if !is_shadowed(&a.name, &a.passwd) {
        return (PAM_SUCCESS, -1);
    }
    let Some(expiry) = Expiry::of(call, user) else {
        // That is what the other program says.
        log_as_program(LOG_ERR, &format!("could not obtain user info ({user})"));
        let code = if o.broken_shadow {
            PAM_SUCCESS
        } else {
            PAM_AUTHINFO_UNAVAIL
        };
        return (code, -1);
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let today = now.map_or(0, |d| d.as_secs() / (24 * 60 * 60)) as i64;
    if expiry.last_change > today && !(expiry.expires >= 0 && today >= expiry.expires) {
        let message = format!("account {user} has password changed in future");
        log_as_program(LOG_DEBUG, &message);
    }
    expiry.check(today)
}

fn account_management(call: &Call, o: &Options) -> Result<(), c_int> {
    let Some(user) = call.handle.item_text(PAM_USER) else {
        let message = format!(
            "could not identify user (from uid={})",
            nix::unistd::getuid()
        );
        call.log(LOG_ERR, &message);
        return Err(PAM_USER_UNKNOWN);
    };
    let (mut code, left) = verify(call, o, &user);
    // Nobody was asked for a password.
    if o.no_pass_expiry && matches!(code, PAM_NEW_AUTHTOK_REQD | PAM_AUTHTOK_EXPIRED) {
        code = PAM_SUCCESS;
    }
    let remark = |style, message: &str| {
        if call.flags & PAM_SILENT == 0 {
            call.say(style, message);
        }
    };
    const EXPIRED: &str = "Your account has expired; please contact your system administrator.";
    match code {
        PAM_ACCT_EXPIRED => {
            let message = format!("account {user} has expired (account expired)");
            call.log(LOG_NOTICE, &message);
            remark(PAM_ERROR_MSG, EXPIRED);
        }
        PAM_NEW_AUTHTOK_REQD => {
            let (level, why, told) = if left == 0 {
                (LOG_NOTICE, "root enforced", "administrator enforced")
            } else {
                (LOG_DEBUG, "password aged", "password expired")
            };
            call.log(level, &format!("expired password for user {user} ({why})"));
            let message = format!("You are required to change your password immediately ({told}).");
            remark(PAM_ERROR_MSG, &message);
        }
        PAM_AUTHTOK_EXPIRED => {
            let message = format!("account {user} has expired (failed to change password)");
            call.log(LOG_NOTICE, &message);
            remark(PAM_ERROR_MSG, EXPIRED);
        }
        // The second one says that the password was changed too recently, which only matters for changing it.
        PAM_SUCCESS | PAM_AUTHTOK_ERR => {
            if left >= 0 {
                let message = format!("password for user {user} will expire in {left} days");
                call.log(LOG_DEBUG, &message);
                let days = if left == 1 { "day" } else { "days" };
                let message = format!("Warning: your password will expire in {left} {days}.");
                remark(PAM_TEXT_INFO, &message);
            }
            return Ok(());
        }
        _ => {}
    }
    Err(code)
}

fn session(call: &Call, o: &Options) -> Result<(), c_int> {
    let opens = call.choice == Choice::OpenSession;
    let function = if opens {
        "open_session"
    } else {
        "close_session"
    };
    let item = |item| call.handle.item_text(item).filter(|t| !t.is_empty());
    let Some(user) = item(PAM_USER) else {
        call.log(LOG_ERR, &format!("{function} - error recovering username"));
        return Err(PAM_SESSION_ERR);
    };
    if item(PAM_SERVICE).is_none() {
        call.log(LOG_CRIT, &format!("{function} - error recovering service"));
        return Err(PAM_SESSION_ERR);
    }
    if o.quiet {
        return Ok(());
    }
    if !opens {
        call.log(LOG_INFO, &format!("session closed for user {user}"));
        return Ok(());
    }
    // SAFETY: a handle.
    let login = unsafe { pam_modutil_getlogin(call.handle.as_ptr()) };
    let login = if login.is_null() {
        String::new()
    } else {
        // SAFETY: a string that belongs to the handle.
        unsafe { CStr::from_ptr(login) }
            .to_string_lossy()
            .into_owned()
    };
    let uid = account(&user).map_or_else(|| "getpwnam error".to_owned(), |a| a.uid.to_string());
    let own = nix::unistd::getuid();
    let message = format!("session opened for user {user}(uid={uid}) by {login}(uid={own})");
    call.log(LOG_INFO, &message);
    Ok(())
}

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    let o = parse_args(call);
    match call.choice {
        // Would be what the module found when the user logged in, which nobody has done here.
        Choice::SetCred => Ok(()),
        Choice::Account => account_management(call, &o),
        Choice::OpenSession | Choice::CloseSession => session(call, &o),
    }
}
