//! `src/home/homework-pkcs11.c`

use sd_basic::hexdecoct::base64mem;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_info};
use sd_cryptsetup::pkcs11::{
    CKF_LOGIN_REQUIRED, CKF_PROTECTED_AUTHENTICATION_PATH, CKF_USER_PIN_COUNT_LOW,
    CKF_USER_PIN_FINAL_TRY, CKR_OK, CKR_PIN_INCORRECT, CKR_PIN_LEN_RANGE, CKR_PIN_LOCKED,
};
use sd_cryptsetup::pkcs11_util::{
    Pkcs11RsaPadding, Token, pkcs11_find_token, pkcs11_token_decrypt_data,
    pkcs11_token_find_private_key, pkcs11_token_label,
};
use sd_shared::log_error_synthetic;
use sd_userdb::UserRecord;
use sd_userdb::user_record::Pkcs11EncryptedKey;

/// - `ENOANO`: a PIN is needed, and we have none
/// - `ERFKILL`: a protected authentication path is needed, and we may not use it
/// - `EOWNERDEAD`: the PIN is locked
/// - `ENOLCK`: the PIN is wrong
/// - `ETOOMANYREFS`: and only few tries are left
/// - `EUCLEAN`: and only a single one is
fn login(t: &Token<'_>, secret: &UserRecord) -> Result {
    let token_label = pkcs11_token_label(&t.token_info);
    let failed = |rv| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to log into security token '{token_label}': {}",
            t.strerror(rv)
        )
    };

    if t.token_info.flags & CKF_PROTECTED_AUTHENTICATION_PATH != 0 {
        if secret.pkcs11_protected_authentication_path_permitted != Some(true) {
            return Err(log_error_synthetic!(
                Errno::ERFKILL,
                "Security token requires authentication through protected authentication path."
            ));
        }
        let rv = t.login(None);
        if rv != CKR_OK {
            return Err(failed(rv));
        }
        log_info!(
            "Successfully logged into security token '{token_label}' via protected authentication path."
        );
        return Ok(());
    }
    if t.token_info.flags & CKF_LOGIN_REQUIRED == 0 {
        log_info!("No login into security token '{token_label}' required.");
        return Ok(());
    }
    if secret.token_pin.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOANO,
            "Security token requires PIN."
        ));
    }

    for i in &secret.token_pin {
        match t.login(Some(i.as_bytes())) {
            CKR_OK => {
                log_info!("Successfully logged into security token '{token_label}' with PIN.");
                return Ok(());
            }
            CKR_PIN_LOCKED => {
                return Err(log_error_synthetic!(
                    Errno::EOWNERDEAD,
                    "PIN of security token is blocked. Please unblock it first."
                ));
            }
            CKR_PIN_INCORRECT | CKR_PIN_LEN_RANGE => {}
            rv => return Err(failed(rv)),
        }
    }

    let info = t.updated_token_info().map_err(|rv| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to acquire updated security token information for slot {}: {}",
            t.slot_id,
            t.strerror(rv)
        )
    })?;
    Err(if info.flags & CKF_USER_PIN_FINAL_TRY != 0 {
        log_error_synthetic!(
            Errno::EUCLEAN,
            "PIN of security token incorrect, only a single try left."
        )
    } else if info.flags & CKF_USER_PIN_COUNT_LOW != 0 {
        log_error_synthetic!(
            Errno::ETOOMANYREFS,
            "PIN of security token incorrect, only a few tries left."
        )
    } else {
        log_error_synthetic!(Errno::ENOLCK, "PIN of security token incorrect.")
    })
}

/// Finds the token and has it decrypt the password. `EAGAIN` if it is not plugged in, for the others see [`login()`].
pub fn pkcs11_decrypt_password(
    secret: &UserRecord,
    encrypted_key: &Pkcs11EncryptedKey,
) -> Result<Erased> {
    let padding =
        Pkcs11RsaPadding::from_string(encrypted_key.padding.as_str()).ok_or(Errno::EINVAL)?;
    pkcs11_find_token(encrypted_key.uri.as_deref(), |t| {
        login(t, secret)?;
        let object = pkcs11_token_find_private_key(t)?;
        let decrypted_key = pkcs11_token_decrypt_data(t, object, &encrypted_key.data, padding)?;
        Ok(Erased::from(base64mem(&decrypted_key).into_bytes()))
    })
}
