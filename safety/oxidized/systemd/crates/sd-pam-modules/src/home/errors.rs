//! What to do about the errors of homed: mostly ask for one more secret.

use std::ffi::CStr;

use libc::c_int;
use sd_basic::pam_util::*;
use sd_bus::Error;
use sd_bus::names::*;
use sd_home_shared::{
    SecretRecord, erase_string, user_record_set_fido2_user_presence_permitted,
    user_record_set_fido2_user_verification_permitted,
    user_record_set_pkcs11_protected_authentication_path_permitted, user_record_set_token_pin,
};
use sd_userdb::UserRecord;

use crate::home::{PamResult, Session, store_password, translate};

/// Asks for a secret. `PAM_CONV_ERR` if that is not possible, which is not logged, `PAM_AUTHTOK_ERR` if there is
/// no answer.
fn ask(s: &Session, question: &'static CStr, what: &str) -> PamResult<String> {
    let answer = s
        .pam
        .prompt_graceful(PAM_PROMPT_ECHO_OFF, &translate(question, ""))
        // Whatever the reason was, it is in the debug log.
        .or(Err(PAM_CONV_ERR))?;
    answer.filter(|a| !a.is_empty()).ok_or_else(|| {
        s.debug(&format!("{what} request aborted."));
        PAM_AUTHTOK_ERR
    })
}

fn ask_password(
    s: &Session,
    secret: &mut UserRecord,
    question: &'static CStr,
    what: &str,
    stored: &str,
) -> PamResult {
    let password = ask(s, question, what)?;
    store_password(secret, password)
        .map_err(|e| s.error_errno(e, &format!("Failed to store {stored}: %m")))
}

fn ask_pin(s: &Session, secret: &mut UserRecord, question: &'static CStr) -> PamResult {
    let mut pin = [ask(s, question, "PIN")?];
    let r = user_record_set_token_pin(secret, &pin, false);
    erase_string(&mut pin[0]);
    r.map_err(|e| s.error_errno(e, "Failed to store PIN: %m"))
}

/// Success means that `secret` has something new in it, and the caller can try again. All errors but
/// `PAM_CONV_ERR` were logged.
pub fn handle_generic_user_record_error(
    s: &Session,
    user_name: &str,
    secret: Option<&mut SecretRecord>,
    error: &Error,
) -> PamResult {
    let failed = |r: c_int| {
        let message = error.bus_error_message();
        Err(s.error_pam(
            r,
            &format!("Failed to acquire home for user {user_name}: {message}"),
        ))
    };

    // Only calls that pass secrets fail for want of them.
    let mut none = SecretRecord::from(UserRecord::new());
    let secret = secret.unwrap_or(&mut none);

    match error.name.as_str() {
        BUS_ERROR_HOME_ABSENT => {
            s.show_error(
                c"Home of user %s is currently absent, please plug in the necessary storage device or backing file system.",
                user_name,
            );
            failed(PAM_PERM_DENIED)
        }
        BUS_ERROR_AUTHENTICATION_LIMIT_HIT => {
            s.show_error(
                c"Too frequent login attempts for user %s, try again later.",
                user_name,
            );
            failed(PAM_MAXTRIES)
        }
        BUS_ERROR_BAD_PASSWORD => {
            let question = if secret.password.is_empty() {
                c"Password: "
            } else {
                s.show_error(
                    c"Password incorrect or not sufficient for authentication of user %s.",
                    user_name,
                );
                c"Sorry, try again: "
            };
            ask_password(s, secret, question, "Password", "password")
        }
        // Homed wants this if there is no password, for example.
        BUS_ERROR_BAD_RECOVERY_KEY => {
            let question = if secret.password.is_empty() {
                c"Recovery key: "
            } else {
                s.show_error(
                    c"Password/recovery key incorrect or not sufficient for authentication of user %s.",
                    user_name,
                );
                c"Sorry, reenter recovery key: "
            };
            ask_password(s, secret, question, "Recovery key", "recovery key")
        }
        BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN => {
            let message = if secret.password.is_empty() {
                c"Security token of user %s not inserted."
            } else {
                c"Password incorrect or not sufficient, and configured security token of user %s not inserted."
            };
            s.show_error(message, user_name);
            ask_password(
                s,
                secret,
                c"Try again with password: ",
                "Password",
                "password",
            )
        }
        BUS_ERROR_TOKEN_PIN_NEEDED => ask_pin(s, secret, c"Security token PIN: "),
        BUS_ERROR_TOKEN_PROTECTED_AUTHENTICATION_PATH_NEEDED => {
            s.show(
                PAM_TEXT_INFO,
                c"Please authenticate physically on security token of user %s.",
                user_name,
            );
            user_record_set_pkcs11_protected_authentication_path_permitted(secret, Some(true))
                .map_err(|e| {
                    s.error_errno(
                        e,
                        "Failed to set PKCS#11 protected authentication path permitted flag: %m",
                    )
                })
        }
        BUS_ERROR_TOKEN_USER_PRESENCE_NEEDED => {
            s.show(
                PAM_TEXT_INFO,
                c"Please confirm presence on security token of user %s.",
                user_name,
            );
            user_record_set_fido2_user_presence_permitted(secret, Some(true)).map_err(|e| {
                s.error_errno(e, "Failed to set FIDO2 user presence permitted flag: %m")
            })
        }
        BUS_ERROR_TOKEN_USER_VERIFICATION_NEEDED => {
            s.show(
                PAM_TEXT_INFO,
                c"Please verify user on security token of user %s.",
                user_name,
            );
            user_record_set_fido2_user_verification_permitted(secret, Some(true)).map_err(|e| {
                s.error_errno(
                    e,
                    "Failed to set FIDO2 user verification permitted flag: %m",
                )
            })
        }
        BUS_ERROR_TOKEN_PIN_LOCKED => {
            s.show_error(
                c"Security token PIN is locked, please unlock it first. (Hint: Removal and re-insertion might suffice.)",
                "",
            );
            Err(PAM_SERVICE_ERR)
        }
        BUS_ERROR_TOKEN_BAD_PIN
        | BUS_ERROR_TOKEN_BAD_PIN_FEW_TRIES_LEFT
        | BUS_ERROR_TOKEN_BAD_PIN_ONE_TRY_LEFT => {
            let message = match error.name.as_str() {
                BUS_ERROR_TOKEN_BAD_PIN => c"Security token PIN incorrect for user %s.",
                BUS_ERROR_TOKEN_BAD_PIN_FEW_TRIES_LEFT => {
                    c"Security token PIN of user %s incorrect (only a few tries left!)"
                }
                _ => c"Security token PIN of user %s incorrect (only one try left!)",
            };
            s.show_error(message, user_name);
            ask_pin(s, secret, c"Sorry, retry security token PIN: ")
        }
        _ => failed(PAM_SERVICE_ERR),
    }
}
