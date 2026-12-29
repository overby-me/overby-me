//! `src/home/homectl-pkcs11.c`

use sd_basic::ask_password_api::AskPasswordFlags;
use sd_basic::hexdecoct::base64mem;
use sd_basic::libcrypt_util::hash_password;
use sd_basic::{Errno, Result, log_error_errno};
use sd_cryptsetup::pkcs11_util::{
    Pkcs11RsaPadding, pkcs11_acquire_public_key, pkcs11_rsa_padding_to_oaep_hash,
};
use sd_shared::crypto_util::pkey_generate_volume_keys;
use sd_varlink::json::{self, Builder, Value};

/// Adds the PIN to the secrets of the record.
pub fn identity_add_token_pin(v: &mut Value, pin: Option<&[u8]>) -> Result {
    let Some(pin) = pin.filter(|p| !p.is_empty()) else {
        return Ok(());
    };
    let Ok(pin) = std::str::from_utf8(pin) else {
        return Err(log_error_errno!(
            Errno::EINVAL,
            "Failed to allocate new PIN array JSON"
        ));
    };
    let mut w = v.get("secret").cloned().unwrap_or(Value::NULL);
    let mut pins = json::variant_strv(w.get("tokenPin").unwrap_or(&Value::NULL))
        .map_err(|e| log_error_errno!(e, "Failed to convert PIN array"))?;
    if pins.iter().any(|p| p == pin) {
        return Ok(());
    }
    pins.push(pin.into());
    sd_basic::strv::strv_uniq(&mut pins);
    json::set_field(&mut w, "tokenPin", json::strv(&pins))
        .map_err(|e| log_error_errno!(e, "Failed to update PIN field"))?;
    json::set_field(v, "secret", w)
        .map_err(|e| log_error_errno!(e, "Failed to update secret object"))
}

fn add_pkcs11_token_uri(v: &mut Value, uri: &str) -> Result {
    let mut l = json::variant_strv(v.get("pkcs11TokenUri").unwrap_or(&Value::NULL))
        .map_err(|e| log_error_errno!(e, "Failed to parse PKCS#11 token list"))?;
    if l.iter().any(|u| u == uri) {
        return Ok(());
    }
    l.push(uri.into());
    json::set_field(v, "pkcs11TokenUri", json::strv(&l))
        .map_err(|e| log_error_errno!(e, "Failed to update PKCS#11 token URI list"))
}

fn add_pkcs11_encrypted_key(
    v: &mut Value,
    uri: &str,
    rsa_padding: Option<Pkcs11RsaPadding>,
    encrypted_key: &[u8],
    decrypted_key: &[u8],
) -> Result {
    // The key is binary, but crypt() takes strings.
    let hashed = hash_password(&base64mem(decrypted_key))
        .map_err(|e| log_error_errno!(e, "Failed to UNIX hash secret key"))?;
    let mut b = Builder::new()
        .string("uri", uri)
        .base64("data", encrypted_key)
        .string("hashedPassword", hashed.as_str());
    // Without the field it is PKCS#1 v1.5, which is all that old versions know.
    if let Some(padding @ (Pkcs11RsaPadding::OaepSha1 | Pkcs11RsaPadding::OaepSha256)) = rsa_padding
    {
        b = b.string("padding", padding.as_str());
    }

    let mut w = v.get("privileged").cloned().unwrap_or(Value::NULL);
    let mut l = w.get("pkcs11EncryptedKey").cloned().unwrap_or(Value::NULL);
    json::append_array(&mut l, b.build())
        .map_err(|e| log_error_errno!(e, "Failed to append PKCS#11 encrypted key"))?;
    json::set_field(&mut w, "pkcs11EncryptedKey", l)
        .map_err(|e| log_error_errno!(e, "Failed to set PKCS#11 encrypted key"))?;
    json::set_field(v, "privileged", w)
        .map_err(|e| log_error_errno!(e, "Failed to update privileged field"))
}

/// Encrypts a new random key with the public key of the token, and adds it to the record.
pub fn identity_add_pkcs11_key_data(v: &mut Value, uri: &str) -> Result {
    let acquired = pkcs11_acquire_public_key(
        uri,
        "home directory operation",
        "user-home",
        "home.token-pin",
        AskPasswordFlags::empty(),
    )?;
    let (decrypted_key, saved_key) = pkey_generate_volume_keys(
        &acquired.pkey,
        pkcs11_rsa_padding_to_oaep_hash(acquired.rsa_padding),
    )
    .map_err(|e| log_error_errno!(e, "Failed to generate volume keys"))?;

    add_pkcs11_token_uri(v, uri)?;
    add_pkcs11_encrypted_key(v, uri, acquired.rsa_padding, &saved_key, &decrypted_key)?;
    // Homed most likely has to get the key from the token again, for LUKS or fscrypt.
    identity_add_token_pin(v, acquired.pin_used.as_deref())
}
