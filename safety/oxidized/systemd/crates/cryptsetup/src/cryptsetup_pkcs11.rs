//! `src/cryptsetup/cryptsetup-pkcs11.c`

use nix::fcntl::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::memory_util::Erased;
use sd_basic::random_util::random_u64;
use sd_basic::{
    Errno, Result, log_error_errno, log_error_errno_field, log_info, log_warning_errno,
};
use sd_cryptsetup::cryptsetup_util::{
    CRYPT_LUKS2, CryptDevice, cryptsetup_get_keyslot_from_token, cryptsetup_get_token_as_json,
    errno_is_cryptsetup_token_skip,
};
use sd_cryptsetup::pkcs11_util::{
    Pkcs11CryptDevice, Pkcs11RsaPadding, pkcs11_crypt_device_callback, pkcs11_find_token,
    pkcs11_uri_valid,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::Value;

use crate::KeyFile;

/// Decrypts `encrypted_key`, or what is in the key file. Everything is logged except for `EAGAIN`: the token is not there yet.
pub fn decrypt_pkcs11_key(
    volume_name: &str,
    pkcs11_uri: &str,
    key_file: Option<&KeyFile<'_>>,
    data: Pkcs11CryptDevice<'_>,
) -> Result<Erased> {
    let loaded;
    let mut data = data;
    if let (true, Some(f)) = (data.encrypted_key.is_empty(), key_file) {
        let bind_name = format!("@{:x}/cryptsetup-pkcs11/{volume_name}", random_u64());
        loaded = read_full_file_full(
            AT_FDCWD,
            f.path,
            Some(f.offset).filter(|o| *o != 0),
            Some(f.size).filter(|s| *s != 0),
            ReadFullFileFlags::CONNECT_SOCKET,
            Some(&bind_name),
        )?;
        data.encrypted_key = &loaded;
    }
    pkcs11_find_token(Some(pkcs11_uri), |t| pkcs11_crypt_device_callback(t, &data))
}

/// What a token in the header says.
pub struct Pkcs11AutoData {
    pub uri: String,
    pub encrypted_key: Vec<u8>,
    pub rsa_padding: Pkcs11RsaPadding,
    pub keyslot: i32,
}

/// `ENXIO` if there is no token in the header, and `ENOTUNIQ` if there are several.
pub fn find_pkcs11_auto_data(cd: &CryptDevice) -> Result<Pkcs11AutoData> {
    let invalid = |what: &str| log_error_synthetic!(Errno::EINVAL, "{what}");
    let mut found: Option<Pkcs11AutoData> = None;
    for token in 0..cd.token_max(CRYPT_LUKS2) {
        let v = match cryptsetup_get_token_as_json(cd, token, Some("systemd-pkcs11")) {
            Err(e) if errno_is_cryptsetup_token_skip(e) => continue,
            v => v.map_err(|e| log_error_errno!(e, "Failed to read JSON token data off disk"))?,
        };
        let keyslot = match cryptsetup_get_keyslot_from_token(&v) {
            Ok(k) => k,
            // This field belongs to LUKS2, not to us.
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to extract keyslot index from PKCS#11 JSON data token {token}, skipping"
                );
                continue;
            }
        };
        if found.is_some() {
            return Err(log_error_synthetic!(
                Errno::ENOTUNIQ,
                "Multiple PKCS#11 tokens enrolled, cannot automatically determine token."
            ));
        }
        let uri = v
            .get("pkcs11-uri")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("PKCS#11 token data lacks 'pkcs11-uri' field."))?;
        if !pkcs11_uri_valid(uri) {
            return Err(invalid("PKCS#11 token data contains invalid PKCS#11 URI."));
        }
        let encrypted_key = v
            .get("pkcs11-key")
            .ok_or_else(|| invalid("PKCS#11 token data lacks 'pkcs11-key' field."))?
            .as_str()
            .ok_or(Errno::EINVAL)
            .and_then(unbase64mem)
            .map_err(|e| log_error_errno!(e, "Failed to decode base64 encoded key"))?;
        // Before there was this field it was PKCS#1 v1.5.
        let mut rsa_padding = Pkcs11RsaPadding::Pkcs1V15;
        if let Some(w) = v.get("pkcs11-padding") {
            let s = w
                .as_str()
                .ok_or_else(|| invalid("PKCS#11 token field 'pkcs11-padding' is not a string."))?;
            rsa_padding = Pkcs11RsaPadding::from_string(s).ok_or_else(|| {
                log_error_errno_field!(
                    Errno::EINVAL,
                    "PKCS#11 token field 'pkcs11-padding' has unsupported value '{s}'."
                )
            })?;
        }
        found = Some(Pkcs11AutoData {
            uri: uri.to_owned(),
            encrypted_key,
            rsa_padding,
            keyslot,
        });
    }
    let found = found
        .ok_or_else(|| log_error_synthetic!(Errno::ENXIO, "No valid PKCS#11 token data found."))?;
    log_info!(
        "Automatically discovered security PKCS#11 token '{}' unlocks volume.",
        found.uri
    );
    Ok(found)
}
