//! User records from homed, and references to home directories.

use std::os::fd::OwnedFd;

use sd_basic::fd_util::fd_move_above_stdio;
use sd_basic::log::{LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::pam_util::*;
use sd_basic::path_util::filename_is_valid;
use sd_basic::user_util::{NOBODY_USER_NAME, ValidUserFlags, valid_user_group_name};
use sd_bus::names::{
    BUS_ERROR_HOME_BUSY, BUS_ERROR_HOME_LOCKED, BUS_ERROR_HOME_NOT_ACTIVE, BUS_ERROR_NO_SUCH_HOME,
};
use sd_bus::{ObjectPath, UnixFd};
use sd_bus_shared::bus_locator::{BUS_HOME_MGR, bus_call_method};
use sd_bus_shared::bus_util::bus_error_is_unknown_service;
use sd_home_shared::{SecretRecord, bus_message_append_secret};
use sd_userdb::{UserRecord, UserRecordLoadFlags};
use sd_varlink::json::{self, ParseFlags};

use crate::home::errors::handle_generic_user_record_error;
use crate::home::{AcquireHomeFlags, PamResult, Session, c_string, store_password};

// The names of our data have the user name in them. sudo, for one, authenticates one user and opens the session of
// another in the same transaction, so what is cached for the one must not be taken for the other.

fn homed_field(username: &str) -> String {
    format!("systemd-home-user-record-{username}")
}

/// This one is shared with pam_systemd, which is content with records from elsewhere, too.
fn generic_field(username: &str) -> String {
    format!("systemd-user-record-{username}")
}

fn fd_field(username: &str) -> String {
    format!("systemd-home-fd-{username}")
}

/// The record as text from homed. `PAM_USER_UNKNOWN` if it does not manage such a user, which is remembered.
fn query_user_record(s: &Session, username: &str) -> PamResult<String> {
    let bus = s.acquire_bus_connection()?;
    let e = match bus_call_method(&bus, &BUS_HOME_MGR, "GetUserRecordByName", &(username,)) {
        Ok(reply) => {
            let (text, _, _) = reply
                .read_args::<(&str, bool, ObjectPath)>()
                .map_err(|e| s.error_errno(e, "Failed to parse bus message: %m"))?;
            return Ok(text.to_owned());
        }
        Err(e) => e,
    };

    let message = e.bus_error_message();
    if bus_error_is_unknown_service(&e) {
        s.debug(&format!("systemd-homed is not available: {message}"));
    } else if e.has_name(BUS_ERROR_NO_SUCH_HOME) {
        s.debug(&format!("Not a user managed by systemd-homed: {message}"));
    } else {
        return Err(s.error_pam(
            PAM_SERVICE_ERR,
            &format!("Failed to query user record: {message}"),
        ));
    }
    let field = homed_field(username);
    if let Err(r) = s.pam.set_data_invalid(&field) {
        let message =
            format!("Failed to set PAM user record data '{field}' to invalid, ignoring: @PAMERR@");
        s.error_pam(r, &message);
    }
    Err(PAM_USER_UNKNOWN)
}

/// The record of the user that `username` or PAM says, which for PAM is then the user under the primary name.
pub fn acquire_user_record(s: &Session, username: Option<&str>) -> PamResult<UserRecord> {
    let username = match username {
        Some(username) => username.to_owned(),
        None => s.user()?,
    };
    // There may be the name of an area after the user name.
    let (username, area) = match username.rsplit_once('%') {
        Some((u, area)) if area.is_empty() || filename_is_valid(area) => (u, Some(area)),
        _ => (username.as_str(), None),
    };

    // These we certainly do not manage, no need to ask.
    if ["root", NOBODY_USER_NAME].contains(&username)
        || !valid_user_group_name(username, ValidUserFlags::empty())
    {
        return Err(PAM_USER_UNKNOWN);
    }

    let field = homed_field(username);
    // SAFETY: only we use this name, for strings.
    let cached = unsafe { s.pam.data_string_or_invalid(&field) }
        .map_err(|r| s.error_pam(r, "Failed to get PAM user record data: @PAMERR@"))?;
    let fresh_data = cached.is_none();
    let text = match cached {
        Some(Some(text)) => text,
        Some(None) => return Err(PAM_USER_UNKNOWN),
        None => query_user_record(s, username)?,
    };

    let v = json::parse(&text, ParseFlags::MUST_BE_OBJECT)
        .map_err(|e| s.error_errno(e.into(), "Failed to parse JSON user record: %m"))?;
    let flags = UserRecordLoadFlags::LOAD_REFUSE_SECRET | UserRecordLoadFlags::PERMISSIVE;
    let ur = UserRecord::load(&v, flags)
        .map_err(|e| s.error_errno(e, "Failed to load user record: %m"))?;
    if !ur.matches_user_name(username) {
        return Err(s.error_pam(
            PAM_SERVICE_ERR,
            "Acquired user record does not match user name.",
        ));
    }

    // All that comes after us shall see the primary name, not an alias.
    let name = ur.user_name.as_deref().unwrap_or(username);
    s.pam.set_item(PAM_USER, &c_string(s, name)?).map_err(|r| {
        s.error_pam(
            r,
            &format!("Failed to update username PAM item to '{name}': @PAMERR@"),
        )
    })?;

    if fresh_data {
        for field in [field, generic_field(name)] {
            s.pam.set_data_string(&field, &text).map_err(|r| {
                s.error_pam(
                    r,
                    &format!("Failed to set PAM user record data '{field}': @PAMERR@"),
                )
            })?;
        }
    }

    // For pam_systemd
    if let Some(area) = area {
        s.pam.putenv(&format!("XDG_AREA={area}")).map_err(|r| {
            let message =
                format!("Failed to set environment variable $XDG_AREA to '{area}': @PAMERR@");
            s.error_pam(r, &message)
        })?;
    }
    Ok(ur)
}

fn release_user_record(s: &Session, username: &str) -> PamResult {
    let mut ret = Ok(());
    for field in [homed_field(username), generic_field(username)] {
        let r = s.pam.unset_data(&field).map_err(|r| {
            s.error_pam(
                r,
                &format!("Failed to release PAM user record data '{field}': @PAMERR@"),
            )
        });
        if matches!(ret, Ok(()) | Err(PAM_NO_MODULE_DATA)) {
            ret = r;
        }
    }
    match ret {
        Err(PAM_NO_MODULE_DATA) => Ok(()),
        ret => ret,
    }
}

/// Takes a reference to the home, which lasts until the session is closed:
///
/// 1. RefHome(), unless authentication is wanted anyway, works if the home is active or not encrypted.
/// 2. AcquireHome() activates it, for which it may take passwords.
/// 3. RefHomeUnrestricted() always works, and is what is left with `REF_ANYWAY`.
///
/// Whether somebody authenticated matters in the authentication hook, but not for the session. When ssh logs a user
/// in with its own keys, only the session hook is called, and cannot ask for anything. Then the session begins without
/// a home directory, and the fallback shell asks for the password later on.
pub fn acquire_home(s: &Session, flags: AcquireHomeFlags) -> PamResult {
    let username = s.user()?;
    let fd_field = fd_field(&username);
    let have = s
        .pam
        .data_fd(&fd_field)
        .map_err(|r| s.error_pam(r, "Failed to retrieve PAM home reference fd: @PAMERR@"))?;
    if have.is_some() {
        return Ok(());
    }

    let ur = acquire_user_record(s, Some(&username))?;
    let user_name = ur.user_name.as_deref().unwrap_or(&username);
    let bus = s.acquire_bus_connection()?;

    let must_authenticate = flags.contains(AcquireHomeFlags::MUST_AUTHENTICATE);
    let please_suspend = flags.contains(AcquireHomeFlags::PLEASE_SUSPEND);
    let mut do_auth = must_authenticate;
    let (mut home_not_active, mut home_locked, mut unrestricted) = (false, false, false);
    let mut secret: Option<SecretRecord> = None;
    let mut n_attempts = 0;

    // The loop is here rather than in the program that logs in, since passwords add up: if the image was used on another
    // system where the password was changed, it takes the one of the record and the one of the image.
    let acquired_fd: OwnedFd = loop {
        if do_auth && secret.is_none() {
            let mut new = SecretRecord::from(UserRecord::new());
            // Without a cached password it may still work, with a security token for example.
            let cached_password = s
                .pam
                .item(PAM_AUTHTOK)
                .map_err(|r| s.error_pam(r, "Failed to get cached password: @PAMERR@"))?;
            if let Some(password) = cached_password.filter(|p| !p.is_empty()) {
                store_password(&mut new, password)
                    .map_err(|e| s.error_errno(e, "Failed to store password: %m"))?;
            }
            secret = Some(new);
        }

        let method = if do_auth {
            "AcquireHome"
        } else if unrestricted {
            "RefHomeUnrestricted"
        } else {
            "RefHome"
        };
        let r = s.call_home(&bus, method, |m| {
            m.append(user_name)?;
            if do_auth && let Some(secret) = &secret {
                bus_message_append_secret(m, secret)?;
            }
            m.append(&please_suspend)
        })?;

        let e = match r {
            Ok(reply) => {
                let UnixFd(fd) = reply
                    .read()
                    .map_err(|e| s.error_errno(e, "Failed to parse bus message: %m"))?;
                break fd_move_above_stdio(fd);
            }
            Err(e) => e,
        };
        if e.has_names(&[BUS_ERROR_HOME_NOT_ACTIVE, BUS_ERROR_HOME_BUSY]) {
            // Only from RefHome(): it takes a password.
            home_not_active = true;
            do_auth = true;
        } else if e.has_name(BUS_ERROR_HOME_LOCKED) {
            home_locked = true;
            do_auth = true;
        } else {
            match handle_generic_user_record_error(s, user_name, secret.as_mut(), &e) {
                Ok(()) => do_auth = true,
                Err(PAM_CONV_ERR) if flags.contains(AcquireHomeFlags::REF_ANYWAY) => {
                    unrestricted = true;
                    do_auth = false;
                }
                // Nobody can be asked in the session hook of OpenSSH, or for PAMName= of a service.
                Err(PAM_CONV_ERR) => {
                    if home_not_active {
                        s.show_error(
                            c"Home of user %s is currently not active, please log in locally first.",
                            user_name,
                        );
                    }
                    if home_locked {
                        s.show_error(
                            c"Home of user %s is currently locked, please unlock locally first.",
                            user_name,
                        );
                    }
                    let message = "Failed to prompt for password/prompt.";
                    if must_authenticate {
                        s.pam.syslog(LOG_ERR, message);
                    } else {
                        s.debug(message);
                    }
                    let refused = home_not_active || home_locked;
                    return Err(if refused {
                        PAM_PERM_DENIED
                    } else {
                        PAM_CONV_ERR
                    });
                }
                r => r?,
            }
        }

        n_attempts += 1;
        if n_attempts >= 5 {
            s.show_error(
                c"Too many unsuccessful login attempts for user %s, refusing.",
                user_name,
            );
            let message = e.bus_error_message();
            let message = format!("Failed to acquire home for user {user_name}: {message}");
            return Err(s.error_pam(PAM_MAXTRIES, &message));
        }
    };

    // Other modules may need the password, but not after the authentication.
    if must_authenticate && let Some(password) = secret.as_ref().and_then(|s| s.password.first()) {
        s.pam
            .set_item(PAM_AUTHTOK, &c_string(s, password)?)
            .map_err(|r| s.error_pam(r, "Failed to set PAM auth token: @PAMERR@"))?;
    }

    s.pam
        .set_data_fd_close_always(&fd_field, acquired_fd)
        .map_err(|r| s.error_pam(r, "Failed to set PAM bus data: @PAMERR@"))?;

    if do_auth {
        // The home that was just activated may have brought a newer record with it.
        release_user_record(s, user_name)?;
    }

    if unrestricted {
        // The home directory is not there yet, so logind must not start the user's service manager. pam_systemd looks at
        // this variable, and the fallback shell completes the session.
        s.pam.putenv("XDG_SESSION_INCOMPLETE=1").map_err(|r| {
            let message = "Failed to set XDG_SESSION_INCOMPLETE= environment variable: @PAMERR@";
            s.pam.syslog_pam_error(LOG_WARNING, r, message)
        })?;
        let message = format!(
            "Home for user {user_name} acquired in incomplete mode, requires later activation."
        );
        s.pam.syslog(LOG_NOTICE, &message);
    } else {
        s.pam.syslog(
            LOG_NOTICE,
            &format!("Home for user {user_name} successfully acquired."),
        );
    }
    Ok(())
}

/// Returns false if there is no reference to give up.
pub fn release_home_fd(s: &Session, username: &str) -> PamResult<bool> {
    let field = fd_field(username);
    let fd = s
        .pam
        .data_fd(&field)
        .map_err(|r| s.error_pam(r, "Failed to retrieve PAM home reference fd: @PAMERR@"))?;
    if fd.is_none() {
        return Ok(false);
    }
    s.pam
        .unset_data(&field)
        .map_err(|r| s.error_pam(r, "Failed to release PAM home reference fd: @PAMERR@"))?;
    Ok(true)
}
