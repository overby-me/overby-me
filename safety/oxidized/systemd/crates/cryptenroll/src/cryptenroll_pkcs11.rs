//! `src/cryptenroll/cryptenroll-pkcs11.c`

use sd_basic::ask_password_api::AskPasswordFlags;
use sd_basic::hexdecoct::base64mem;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_error, log_error_errno, log_info};
use sd_cryptsetup::pkcs11::CKO_PRIVATE_KEY;
use sd_cryptsetup::pkcs11_util::{
    Pkcs11RsaPadding, Uri, pkcs11_acquire_public_key, pkcs11_rsa_padding_to_oaep_hash,
};
pub use sd_cryptsetup::pkcs11_util::{pkcs11_find_token_auto, pkcs11_list_tokens};
use sd_shared::crypto_util::pkey_generate_volume_keys;
use sd_shared::cryptsetup_util::{CRYPT_ANY_SLOT, CryptDevice, cryptsetup_add_token_json};
use sd_shared::log_error_synthetic;
use sd_varlink::json::Builder;

use crate::context::EnrollContext;

/// A URI that names a certificate or a public key names the private key afterwards. So users can take what the tools print.
/// `None` if it names no kind of object.
fn uri_set_private_class(uri: &str) -> Result<Option<String>> {
    let mut u = Uri::from_string(uri)
        .map_err(|e| log_error_errno!(e, "Failed to parse PKCS#11 URI '{uri}'"))?;
    if !u.has_class() {
        return Ok(None);
    }
    u.set_class(CKO_PRIVATE_KEY)
        .inspect_err(|_| log_error!("Failed to set class for URI '{uri}'."))?;
    u.format()
        .map(Some)
        .map_err(|_message| log_error_synthetic!(Errno::EIO, "Failed to format PKCS#11 URI."))
}

pub fn enroll_pkcs11(c: &EnrollContext, cd: &CryptDevice, volume_key: &[u8]) -> Result<i32> {
    let node = cd.device_name().unwrap_or_default();
    let uri = c.pkcs11_token_uri.as_deref().ok_or(Errno::EINVAL)?;
    let flags = if c.interactive {
        AskPasswordFlags::empty()
    } else {
        AskPasswordFlags::HEADLESS
    };
    let acquired = pkcs11_acquire_public_key(
        uri,
        "volume enrollment operation",
        "drive-harddisk",
        "cryptenroll.pkcs11-pin",
        flags,
    )?;
    let oaep_hash = pkcs11_rsa_padding_to_oaep_hash(acquired.rsa_padding);
    let (decrypted_key, saved_key) = pkey_generate_volume_keys(&acquired.pkey, oaep_hash)
        .map_err(|e| log_error_errno!(e, "Failed to generate volume keys"))?;
    // In Base64, for compatibility with systemd-homed, and because it might have to be typed in.
    let passphrase = Erased::from(base64mem(&*decrypted_key).into_bytes());

    cd.set_minimal_pbkdf()
        .map_err(|e| log_error_errno!(e, "Failed to set minimal PBKDF"))?;
    let keyslot = cd
        .keyslot_add_by_volume_key(CRYPT_ANY_SLOT, volume_key, &passphrase)
        .map_err(|e| log_error_errno!(e, "Failed to add new PKCS#11 key to {node}"))?;

    let private_uri = uri_set_private_class(uri)?;
    let mut v = Builder::new()
        .string("type", "systemd-pkcs11")
        .strv("keyslots", &[keyslot.to_string()])
        .string("pkcs11-uri", private_uri.as_deref().unwrap_or(uri))
        .base64("pkcs11-key", &saved_key);
    if let Some(padding) = acquired
        .rsa_padding
        .filter(|p| *p != Pkcs11RsaPadding::Pkcs1V15)
    {
        v = v.string("pkcs11-padding", padding.as_str());
    }
    cryptsetup_add_token_json(cd, &v.into())
        .map_err(|e| log_error_errno!(e, "Failed to add PKCS#11 JSON token to LUKS2 header"))?;
    log_info!("New PKCS#11 token enrolled as key slot {keyslot}.");
    Ok(keyslot)
}
