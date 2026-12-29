//! Passwords, recovery keys and PINs: from the environment, the cache, credentials or by asking.

use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, ask_password_auto,
};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::password_quality_util::suggest_passwords;
use sd_basic::time::USEC_INFINITY;
use sd_basic::user_util::is_this_me;
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_notice,
};
use sd_bus::Error;
use sd_bus::names::*;
use sd_home_shared::{
    SecretRecord, user_record_set_fido2_user_presence_permitted,
    user_record_set_fido2_user_verification_permitted, user_record_set_password,
    user_record_set_pkcs11_protected_authentication_path_permitted, user_record_set_token_pin,
};
use sd_shared::log_error_synthetic;
use sd_userdb::UserRecord;

use AskPasswordFlags as F;

/// A kind of secret. The texts are what comes after "Failed to store " and so on.
struct Kind {
    env: &'static str,
    in_env: &'static str,
    one: &'static str,
    acquired: &'static str,
    several: &'static str,
    keyring: &'static str,
    credential: &'static str,
    store: fn(&mut UserRecord, &[String]) -> Result,
}

const PASSWORD: Kind = Kind {
    env: "PASSWORD",
    in_env: "password",
    one: "password",
    acquired: "password",
    several: "passwords",
    keyring: "home-password",
    credential: "home.password",
    store: |hr, l| user_record_set_password(hr, l, true),
};

/// Recovery keys are kept in the record exactly like passwords.
const RECOVERY_KEY: Kind = Kind {
    env: "PASSWORD",
    in_env: "password",
    one: "recovery key",
    acquired: "recovery keys",
    several: "recovery keys",
    keyring: "home-recovery-key",
    credential: "home.recovery-key",
    store: |hr, l| user_record_set_password(hr, l, true),
};

const TOKEN_PIN: Kind = Kind {
    env: "PIN",
    in_env: "PIN",
    one: "token PIN",
    acquired: "security token PIN",
    several: "security token PINs",
    keyring: "token-pin",
    credential: "home.token-pin",
    store: |hr, l| user_record_set_token_pin(hr, l, false),
};

fn acquire(
    kind: &Kind,
    user_name: &str,
    hr: &mut UserRecord,
    question: &str,
    mut flags: AskPasswordFlags,
) -> Result {
    // The environment is no place for secrets. This is only for tests, hence not documented.
    let env = getenv_steal_erase(kind.env)
        .map_err(|e| log_error_errno!(e, "Failed to acquire {} from environment", kind.in_env))?;
    if let Some(secret) = env {
        return (kind.store)(hr, &Passwords::from(vec![secret]))
            .map_err(|e| log_error_errno!(e, "Failed to store {}", kind.one));
    }

    // The cache is that of our own user.
    if !is_this_me(user_name).unwrap_or(false) {
        flags -= F::ACCEPT_CACHED | F::PUSH_CACHE;
    }

    let req = AskPasswordRequest {
        message: Some(question),
        icon: Some("user-home"),
        keyring: Some(kind.keyring),
        credential: Some(kind.credential),
        until: USEC_INFINITY,
        ..Default::default()
    };
    match ask_password_auto(&req, flags) {
        // Nothing was found, and the flags do not allow asking.
        Err(Errno::EUNATCH) => {
            log_debug!("No {} acquired.", kind.several);
            Ok(())
        }
        Err(e) => Err(log_error_errno!(e, "Failed to acquire {}", kind.acquired)),
        Ok(l) => (kind.store)(hr, &l)
            .map_err(|e| log_error_errno!(e, "Failed to store {}", kind.acquired)),
    }
}

pub fn acquire_existing_password(
    user_name: &str,
    hr: &mut UserRecord,
    emphasize_current_password: bool,
    flags: AskPasswordFlags,
) -> Result {
    let current = if emphasize_current_password {
        "current "
    } else {
        ""
    };
    let question = format!("Please enter {current}password for user {user_name}:");
    acquire(&PASSWORD, user_name, hr, &question, flags)
}

fn acquire_recovery_key(user_name: &str, hr: &mut UserRecord, flags: AskPasswordFlags) -> Result {
    let question = format!("Please enter recovery key for user {user_name}:");
    acquire(&RECOVERY_KEY, user_name, hr, &question, flags)
}

fn acquire_token_pin(user_name: &str, hr: &mut UserRecord, flags: AskPasswordFlags) -> Result {
    let question = format!("Please enter security token PIN for user {user_name}:");
    acquire(&TOKEN_PIN, user_name, hr, &question, flags)
}

fn log_touch(what: &str) {
    if emoji_enabled() {
        log_notice!("{} {what}", glyph(Glyph::Touch));
    } else {
        log_notice!("{what}");
    }
}

/// Obtains what homed says is missing, so that the caller can try again.
pub fn handle_generic_user_record_error(
    user_name: &str,
    hr: &mut UserRecord,
    error: &Error,
    emphasize_current_password: bool,
) -> Result {
    // What is in the cache and the credentials was tried already, but what the user enters is cached.
    let ask = F::PUSH_CACHE | F::NO_CREDENTIAL;

    match error.name.as_str() {
        BUS_ERROR_HOME_ABSENT => Err(log_error_synthetic!(
            Errno::EREMOTE,
            "Home of user {user_name} is currently absent, please plug in the necessary storage device or backing file system."
        )),
        BUS_ERROR_AUTHENTICATION_LIMIT_HIT => Err(log_error_synthetic!(
            Errno::ETOOMANYREFS,
            "Too frequent login attempts for user {user_name}, try again later."
        )),
        BUS_ERROR_BAD_PASSWORD => {
            if !hr.password.is_empty() {
                log_notice!("Password incorrect or not sufficient, please try again.");
            }
            acquire_existing_password(user_name, hr, emphasize_current_password, ask)
        }
        BUS_ERROR_BAD_RECOVERY_KEY => {
            if !hr.password.is_empty() {
                log_notice!("Recovery key incorrect or not sufficient, please try again.");
            }
            acquire_recovery_key(user_name, hr, ask)
        }
        BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN => {
            if hr.password.is_empty() {
                log_notice!("Security token not inserted, please enter password.");
            } else {
                log_notice!(
                    "Password incorrect or not sufficient, and configured security token not inserted, please try again."
                );
            }
            acquire_existing_password(user_name, hr, emphasize_current_password, ask)
        }
        // The first time a PIN is wanted, the cache and the credentials may have it.
        BUS_ERROR_TOKEN_PIN_NEEDED => {
            acquire_token_pin(user_name, hr, F::ACCEPT_CACHED | F::PUSH_CACHE)
        }
        BUS_ERROR_TOKEN_PROTECTED_AUTHENTICATION_PATH_NEEDED => {
            log_touch("Please authenticate physically on security token.");
            user_record_set_pkcs11_protected_authentication_path_permitted(hr, Some(true)).map_err(
                |e| {
                    log_error_errno!(
                        e,
                        "Failed to set PKCS#11 protected authentication path permitted flag"
                    )
                },
            )
        }
        BUS_ERROR_TOKEN_USER_PRESENCE_NEEDED => {
            log_touch("Please confirm presence on security token.");
            user_record_set_fido2_user_presence_permitted(hr, Some(true)).map_err(|e| {
                log_error_errno!(e, "Failed to set FIDO2 user presence permitted flag")
            })
        }
        BUS_ERROR_TOKEN_USER_VERIFICATION_NEEDED => {
            log_touch("Please verify user on security token.");
            user_record_set_fido2_user_verification_permitted(hr, Some(true)).map_err(|e| {
                log_error_errno!(e, "Failed to set FIDO2 user verification permitted flag")
            })
        }
        BUS_ERROR_TOKEN_PIN_LOCKED => Err(log_error_synthetic!(
            Errno::EPERM,
            "Security token PIN is locked, please unlock it first. (Hint: Removal and re-insertion might suffice.)"
        )),
        BUS_ERROR_TOKEN_BAD_PIN => {
            log_notice!("Security token PIN incorrect, please try again.");
            acquire_token_pin(user_name, hr, ask)
        }
        BUS_ERROR_TOKEN_BAD_PIN_FEW_TRIES_LEFT => {
            log_notice!("Security token PIN incorrect, please try again (only a few tries left!).");
            acquire_token_pin(user_name, hr, ask)
        }
        BUS_ERROR_TOKEN_BAD_PIN_ONE_TRY_LEFT => {
            log_notice!("Security token PIN incorrect, please try again (only one try left!).");
            acquire_token_pin(user_name, hr, ask)
        }
        _ => Err(log_error_errno_field!(
            error.errno(),
            "Operation on home {user_name} failed: {}",
            error.bus_error_message()
        )),
    }
}

/// A record of the secrets in the environment, the cache and the credentials, without asking anybody.
/// It is empty if there are none.
pub fn acquire_passed_secrets(user_name: &str) -> Result<SecretRecord> {
    let flags = F::ACCEPT_CACHED | F::NO_TTY | F::NO_AGENT;
    let mut secret = SecretRecord::from(UserRecord::new());
    acquire_existing_password(user_name, &mut secret, false, flags)?;
    acquire_token_pin(user_name, &mut secret, flags)?;
    acquire_recovery_key(user_name, &mut secret, flags)?;
    Ok(secret)
}

/// Adds a new password to the record and returns it.
pub fn acquire_new_password(
    user_name: &str,
    hr: &mut UserRecord,
    suggest: bool,
) -> Result<Passwords> {
    let store = |hr: &mut UserRecord, l: &[String]| {
        user_record_set_password(hr, l, true)
            .map_err(|e| log_error_errno!(e, "Failed to store password"))
    };

    // As above, only for tests.
    let env = getenv_steal_erase("NEWPASSWORD")
        .map_err(|e| log_error_errno!(e, "Failed to acquire password from environment"))?;
    if let Some(password) = env {
        let password = Passwords::from(vec![password]);
        store(hr, &password)?;
        return Ok(password);
    }

    if suggest {
        let _ = suggest_passwords();
    }

    let ask = |question: String| {
        let req = AskPasswordRequest {
            message: Some(&question),
            icon: Some("user-home"),
            keyring: Some("home-password"),
            credential: Some("home.new-password"),
            until: USEC_INFINITY,
            ..Default::default()
        };
        // Nothing is cached, since a new password is wanted.
        ask_password_auto(&req, F::empty())
            .map_err(|e| log_error_errno!(e, "Failed to acquire password"))
    };
    for _ in 0..4 {
        let first = ask(format!("Please enter new password for user {user_name}:"))?;
        let second = ask(format!(
            "Please enter new password for user {user_name} (repeat):"
        ))?;
        if first == second {
            store(hr, &first)?;
            return Ok(Passwords::from(vec![first[0].clone()]));
        }
        log_error!("Password didn't match, try again.");
    }
    Err(log_error_synthetic!(
        Errno::ENOKEY,
        "Too many attempts, giving up."
    ))
}
