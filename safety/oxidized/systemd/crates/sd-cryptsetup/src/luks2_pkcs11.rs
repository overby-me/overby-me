//! `luks2-pkcs11.c` and `cryptsetup-token-systemd-pkcs11.c` of `src/cryptsetup/cryptsetup-tokens`: the plugin for the tokens
//! that `systemd-cryptenroll --pkcs11-token-uri=` makes.

use std::ffi::{CStr, c_char, c_int, c_void};

use sd_basic::ask_password_api::AskPasswordFlags;
use sd_basic::errno::strerror;
use sd_basic::hexdecoct::base64mem;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sd_varlink::json::Value;

use crate::cryptsetup_token_util::{TokenDevice, TokenPlugin, crypt_dump_buffer_to_hex_string};
use crate::luks2_fido2::{parse_object, variant_unbase64};
use crate::pkcs11::{CKF_USER_PIN_COUNT_LOW, CKF_USER_PIN_FINAL_TRY};
use crate::pkcs11_util::{
    Pkcs11CryptDevice, Pkcs11RsaPadding, Token, pkcs11_crypt_device_callback, pkcs11_find_token,
    pkcs11_token_decrypt_data, pkcs11_token_find_private_key, pkcs11_token_label,
    pkcs11_token_login_by_pin, pkcs11_token_updated_info, pkcs11_uri_valid,
    systemd_pkcs11_plugin_params,
};

pub const TOKEN_NAME: &str = "systemd-pkcs11";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Luks2Pkcs11 {
    pub uri: String,
    pub encrypted_key: Vec<u8>,
    pub rsa_padding: Pkcs11RsaPadding,
}

/// The text is one that `validate()` has seen.
pub fn parse_luks2_pkcs11_data(cd: TokenDevice, json: &str) -> Result<Luks2Pkcs11> {
    let v = parse_object(json)?;
    let uri = v
        .get("pkcs11-uri")
        .and_then(Value::as_str)
        .ok_or(Errno::EINVAL)?;
    let encrypted_key =
        variant_unbase64(v.get("pkcs11-key").ok_or(Errno::EINVAL)?).inspect_err(|e| {
            cd.log_debug(&format!(
                "Failed to decode base64 encoded key: {}.",
                strerror(*e)
            ));
        })?;
    // Before there was this field it was PKCS#1 v1.5.
    let mut rsa_padding = Pkcs11RsaPadding::Pkcs1V15;
    if let Some(w) = v.get("pkcs11-padding") {
        let Some(s) = w.as_str() else {
            cd.log_debug("LUKS2 token field 'pkcs11-padding' is not a string.");
            return Err(Errno::EINVAL);
        };
        rsa_padding = Pkcs11RsaPadding::from_string(s).ok_or_else(|| {
            cd.log_debug(&format!(
                "LUKS2 token field 'pkcs11-padding' has unsupported value '{s}'."
            ));
            Errno::EINVAL
        })?;
    }
    Ok(Luks2Pkcs11 {
        uri: uri.to_owned(),
        encrypted_key,
        rsa_padding,
    })
}

fn luks2_pkcs11_callback(
    t: &Token<'_>,
    cd: TokenDevice,
    pin: Option<&[u8]>,
    token: &Luks2Pkcs11,
) -> Result<Erased> {
    let mut flags = t.token_info.flags;
    let token_label = pkcs11_token_label(&t.token_info);
    if let Err(mut e) = pkcs11_token_login_by_pin(t, &t.token_info, &token_label, pin) {
        if e == Errno::ENOLCK {
            // What to say depends on what has become of the flags.
            flags = pkcs11_token_updated_info(t)
                .map_err(|(e, message)| {
                    cd.log_error(&message);
                    e
                })?
                .flags;
            e = Errno::ENOANO;
        }
        if e == Errno::ENOANO {
            if flags & CKF_USER_PIN_FINAL_TRY != 0 {
                cd.log_error(&format!(
                    "Please enter correct PIN for security token '{token_label}' in order to unlock it (final try)."
                ));
            } else if flags & CKF_USER_PIN_COUNT_LOW != 0 {
                cd.log_error(&format!(
                    "PIN has been entered incorrectly previously, please enter correct PIN for security token '{token_label}' in order to unlock it."
                ));
            }
        }
        // To libcryptsetup a PIN that is locked is the same as none.
        return Err(if e == Errno::EPERM { Errno::ENOANO } else { e });
    }
    let object = pkcs11_token_find_private_key(t)?;
    pkcs11_token_decrypt_data(t, object, &token.encrypted_key, token.rsa_padding)
}

/// # Safety
/// `s` is NULL or a string, which is there for as long as the result is used.
unsafe fn optional<'a>(s: *const c_char) -> Result<Option<&'a str>> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller says that it is a string then.
    let s = unsafe { CStr::from_ptr(s) };
    s.to_str().map(Some).map_err(|_not_utf8| Errno::EINVAL)
}

/// With parameters we are called by a program of ours, and ask for the PIN ourselves.
///
/// # Safety
/// The strings in `params` are valid.
pub unsafe fn acquire_luks2_key(
    cd: TokenDevice,
    json: &str,
    params: Option<&systemd_pkcs11_plugin_params>,
    pin: Option<&[u8]>,
) -> Result<Erased> {
    let token = parse_luks2_pkcs11_data(cd, json)?;
    if params.is_some() && pin.is_some() {
        cd.log_verbose("PIN parameter ignored in interactive mode.");
    }
    let key = match params {
        Some(params) => {
            // SAFETY: the caller says that the strings are valid.
            let friendly_name = unsafe { optional(params.friendly_name) }?;
            // SAFETY: as above.
            let askpw_credential = unsafe { optional(params.askpw_credential) }?;
            let data = Pkcs11CryptDevice {
                friendly_name: friendly_name.unwrap_or("(null)"),
                until: params.until,
                encrypted_key: &token.encrypted_key,
                askpw_credential,
                askpw_flags: AskPasswordFlags::from_bits_retain(params.askpw_flags as u32),
                rsa_padding: token.rsa_padding,
            };
            pkcs11_find_token(Some(&token.uri), |t| pkcs11_crypt_device_callback(t, &data))
        }
        None => pkcs11_find_token(Some(&token.uri), |t| {
            luks2_pkcs11_callback(t, cd, pin, &token)
        }),
    }?;
    // homed needs a passphrase that is text, so all of them are.
    Ok(Erased::from(base64mem(&*key).into_bytes()))
}

pub struct Pkcs11Plugin;

impl TokenPlugin for Pkcs11Plugin {
    /// `usrptr` is a [`systemd_pkcs11_plugin_params`].
    unsafe fn open(
        cd: TokenDevice,
        _token: c_int,
        json: &str,
        pin: &[u8],
        usrptr: *mut c_void,
    ) -> Result<Erased> {
        let pin = (!pin.is_empty()).then_some(pin);
        // SAFETY: the caller says that it is NULL or a structure of this type.
        let params = unsafe { usrptr.cast::<systemd_pkcs11_plugin_params>().as_ref() };
        // SAFETY: the strings in it are valid as well.
        unsafe { acquire_luks2_key(cd, json, params, pin) }
    }

    fn dump(cd: TokenDevice, json: &str) {
        match parse_luks2_pkcs11_data(cd, json) {
            Ok(t) => {
                cd.log_normal(&format!("\tpkcs11-uri: {}\n", t.uri));
                cd.log_normal(&format!(
                    "\tpkcs11-key: {}\n",
                    crypt_dump_buffer_to_hex_string(&t.encrypted_key)
                ));
                cd.log_normal(&format!("\tpkcs11-padding: {}\n", t.rsa_padding));
            }
            Err(e) => cd.log_debug(&format!(
                "Failed to parse {TOKEN_NAME} metadata: {}.",
                strerror(e)
            )),
        }
    }

    fn validate(cd: TokenDevice, json: &str) -> Result<bool> {
        let invalid = |what: &str| {
            cd.log_debug(what);
            Ok(false)
        };
        let failed = |e, what: &str| {
            cd.log_debug(&format!("{what}: {}.", strerror(e)));
            e
        };
        let v = parse_object(json)
            .map_err(|e| failed(e, &format!("Could not parse {TOKEN_NAME} json object")))?;
        let Some(uri) = v.get("pkcs11-uri").and_then(Value::as_str) else {
            return invalid("PKCS#11 token data lacks 'pkcs11-uri' field.");
        };
        if !pkcs11_uri_valid(uri) {
            return invalid("PKCS#11 token data contains invalid PKCS#11 URI.");
        }
        let Some(key) = v.get("pkcs11-key") else {
            return invalid("PKCS#11 token data lacks 'pkcs11-key' field.");
        };
        variant_unbase64(key).map_err(|e| failed(e, "Failed to decode base64 encoded key"))?;
        match v.get("pkcs11-padding").map(Value::as_str) {
            None => Ok(true),
            Some(None) => invalid("PKCS#11 token field 'pkcs11-padding' is not a string."),
            Some(Some(s)) if Pkcs11RsaPadding::from_string(s).is_none() => {
                invalid("PKCS#11 token field 'pkcs11-padding' has unsupported value.")
            }
            Some(Some(_)) => Ok(true),
        }
    }
}
