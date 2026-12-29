//! `src/shared/cryptsetup-util.c`: libcryptsetup, loaded at run time, or `sd-crypt` in its place if systemd is built with
//! `$SYSTEMD_OPTION_CRYPTSETUP=rust`.

use std::ffi::c_int;

use sd_basic::escape::xescape;
use sd_basic::hexdecoct::hexmem;
use sd_basic::hmac::hmac_sha256;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field};
use sd_varlink::json::{self, FormatFlags, ParseFlags, Value};

#[cfg(cryptsetup_in_rust)]
mod in_rust;
#[cfg_attr(
    cryptsetup_in_rust,
    allow(dead_code, reason = "only plugins use the library then")
)]
mod libcryptsetup;

/// For the token plugins, which are always loaded by libcryptsetup and get its contexts.
pub mod library {
    pub use super::libcryptsetup::{
        CRYPT_LOG_DEBUG, CRYPT_LOG_ERROR, CRYPT_LOG_NORMAL, CRYPT_LOG_VERBOSE, LibCryptsetup,
        crypt_device, dlopen_cryptsetup,
    };
}

#[cfg(cryptsetup_in_rust)]
pub use in_rust::*;
#[cfg(not(cryptsetup_in_rust))]
pub use libcryptsetup::*;
pub use sd_basic::cryptsetup_params::*;

/// Such a token is missing, of another type or not valid, and one goes on with the next.
pub fn errno_is_cryptsetup_token_skip(e: Errno) -> bool {
    matches!(
        e,
        Errno::ENOENT | Errno::EINVAL | Errno::EMEDIUMTYPE | Errno::EUCLEAN
    )
}

/// - `EINVAL`, `ENOENT`: there is no such token, or it has no type
/// - `EMEDIUMTYPE`: it has another type
/// - `EUCLEAN`: it is not valid JSON
pub fn cryptsetup_get_token_as_json(
    cd: &CryptDevice,
    idx: c_int,
    verify_type: Option<&str>,
) -> Result<Value> {
    let v =
        json::parse(cd.token_json_get(idx)?, ParseFlags::empty()).map_err(|_e| Errno::EUCLEAN)?;
    if let Some(verify_type) = verify_type {
        let t = v.get("type").ok_or(Errno::EINVAL)?;
        if t.as_str() != Some(verify_type) {
            return Err(Errno::EMEDIUMTYPE);
        }
    }
    Ok(v)
}

pub fn cryptsetup_add_token_json(cd: &CryptDevice, v: &Value) -> Result {
    let text = json::format(v, FormatFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to format token data for LUKS"))?;
    log_debug!("Adding token text <{text}>");
    cd.token_json_set(CRYPT_ANY_TOKEN, Some(&text))
        .map(drop)
        .map_err(|e| log_debug_errno!(e, "Failed to write token data to LUKS"))
}

pub fn cryptsetup_get_volume_key_prefix(
    cd: &CryptDevice,
    volume_name: Option<&str>,
) -> Result<String> {
    let Some(uuid) = cd.uuid() else {
        log_debug!("Failed to get LUKS UUID.");
        return Err(Errno::EINVAL);
    };
    // The colon separates the parts.
    let volume = volume_name.map_or_else(|| format!("luks-{uuid}"), |n| xescape(n, ":"));
    Ok(format!("cryptsetup:{volume}:{uuid}"))
}

/// What is measured into the SHA256 bank when the volume is unlocked, in hexadecimal.
pub fn cryptsetup_get_volume_key_id(
    cd: &CryptDevice,
    volume_name: Option<&str>,
    volume_key: &[u8],
) -> Result<String> {
    let prefix = cryptsetup_get_volume_key_prefix(cd, volume_name).map_err(|e| {
        log_full_errno_field!(LOG_DEBUG, e, "Failed to get LUKS volume key prefix.")
    })?;
    Ok(hexmem(hmac_sha256(volume_key, prefix)))
}

/// The slot that a token of ours is for: these have exactly one.
pub fn cryptsetup_get_keyslot_from_token(v: &Value) -> Result<c_int> {
    let w = v.get("keyslots").ok_or(Errno::ENOENT)?;
    let Some([slot]) = w.as_array().map(Vec::as_slice) else {
        return Err(Errno::EMEDIUMTYPE);
    };
    let slot = slot.as_str().ok_or(Errno::EMEDIUMTYPE)?;
    let slot = sd_basic::parse_util::safe_atoi(slot)?;
    if slot < 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(slot)
    }
}

/// `None` for options that say that there are none.
pub fn mangle_none(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !matches!(*s, "" | "-" | "none"))
}

#[cfg(all(test, not(cryptsetup_in_rust)))]
#[path = "../tests/cryptsetup_util.rs"]
mod tests;
