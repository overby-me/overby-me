//! `src/cryptsetup/cryptsetup-tokens/cryptsetup-token-systemd-tpm2.c`: the plugin for the tokens that `systemd-cryptenroll --tpm2-device=`
//! makes.

use std::ffi::{CStr, c_char, c_int, c_void};

use sd_basic::hexdecoct::{base64mem, unbase64mem, unhexmem};
use sd_basic::memory_util::Erased;
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::{Errno, Result};
use sd_tpm2::cryptsetup_tpm2::acquire_luks2_key;
use sd_tpm2::tpm2_util::*;
use sd_varlink::json::{self, ParseFlags, Value};

use crate::cryptsetup_token_util::{
    CRYPT_DUMP_LINE_SEP, TokenDevice, TokenPlugin, crypt_dump_buffer_to_hex_string,
};

pub const TOKEN_NAME: &str = "systemd-tpm2";

/// `systemd_tpm2_plugin_params`: what programs of systemd pass to `crypt_activate_by_token_pin()`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Tpm2PluginParams {
    /// `u32::MAX` for any.
    pub search_pcr_mask: u32,
    pub device: *const c_char,
    pub signature_path: *const c_char,
    pub pcrlock_path: *const c_char,
}

/// # Safety
/// A string, or null.
unsafe fn optional<'a>(s: *const c_char) -> Result<Option<&'a str>> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: promised by the caller.
    unsafe { CStr::from_ptr(s) }
        .to_str()
        .map(Some)
        .map_err(|_e| Errno::EINVAL)
}

/// `EPERM` lets libcryptsetup go on with the next token, for what other tokens may still do better.
fn open_error(cd: TokenDevice, token: c_int, e: Errno) -> Errno {
    match e {
        Errno::EAGAIN => {
            cd.log_debug("TPM2 device not found.");
            e
        }
        Errno::ENOSTR => {
            cd.log_debug(&format!(
                "Token {token}: no matching TPM2 token data found."
            ));
            Errno::EPERM
        }
        Errno::EREMCHG | Errno::EREMOTE | Errno::EADDRNOTAVAIL => {
            cd.log_debug(&format!(
                "Token {token}: TPM policy does not match current system state, skipping."
            ));
            Errno::EPERM
        }
        e => cd.log_debug_errno(e, &format!("Token {token}: open failed")),
    }
}

/// Whether a field of one item or an array of them can be decoded.
fn validate_items(
    cd: TokenDevice,
    v: &Value,
    name: &str,
    encoding: &str,
    decode: fn(&str) -> Result<Vec<u8>>,
) -> Result<bool> {
    let items = match v.get(name) {
        None => {
            cd.log_debug(&format!("TPM2 token data lacks '{name}' field."));
            return Ok(false);
        }
        Some(v) => v
            .as_array()
            .map_or(std::slice::from_ref(v), |a| a.as_slice()),
    };
    for i in items {
        i.as_str()
            .ok_or(Errno::EINVAL)
            .and_then(decode)
            .map_err(|e| {
                cd.log_debug_errno(e, &format!("Invalid {encoding} data in '{name}' field"))
            })?;
    }
    Ok(true)
}

fn validate(cd: TokenDevice, text: &str) -> Result<bool> {
    let refuse = |why: &str| {
        cd.log_debug(why);
        Ok(false)
    };
    let v = json::parse(text, ParseFlags::MUST_BE_OBJECT)
        .map_err(|e| cd.log_debug_errno(e.errno, "Could not parse systemd-tpm2 json object"))?;

    let Some(pcrs) = v.get("tpm2-pcrs").and_then(Value::as_array) else {
        return refuse("TPM2 token data lacks 'tpm2-pcrs' field.");
    };
    for e in pcrs {
        if !e.is_number() {
            return refuse("TPM2 PCR is not a number.");
        }
        // Upstream takes a number that is not an unsigned integer for 0.
        if json::unsigned(e).unwrap_or(0) >= u64::from(TPM2_PCRS_MAX) {
            return refuse("TPM2 PCR number out of range.");
        }
    }

    // Older versions did not write these two.
    if let Some(w) = v.get("tpm2-pcr-bank") {
        let Some(s) = w.as_str() else {
            return refuse("TPM2 PCR bank is not a string.");
        };
        if tpm2_hash_alg_from_string(s).is_err() {
            return refuse(&format!("TPM2 PCR bank invalid or not supported: {s}."));
        }
    }
    if let Some(w) = v.get("tpm2-primary-alg") {
        let Some(s) = w.as_str() else {
            return refuse("TPM2 primary key algorithm is not a string.");
        };
        if tpm2_asym_alg_from_string(s).is_err() {
            return refuse(&format!(
                "TPM2 primary key algorithm invalid or not supported: {s}"
            ));
        }
    }

    if !validate_items(cd, &v, "tpm2-blob", "base64", |s| unbase64mem(s))?
        || !validate_items(cd, &v, "tpm2-policy-hash", "hex", |s| unhexmem(s))?
    {
        return Ok(false);
    }
    if v.get("tpm2-pin").is_some_and(|w| !w.is_boolean()) {
        return refuse("TPM2 PIN policy is not a boolean.");
    }
    Ok(true)
}

fn dump(cd: TokenDevice, text: &str) -> Result {
    let v = json::parse(text, ParseFlags::MUST_BE_OBJECT)
        .map_err(|e| cd.log_debug_errno(e.errno, "Failed to parse systemd-tpm2 JSON object"))?;
    let t = tpm2_parse_luks2_json_no_keyslot(&v)
        .map_err(|e| cd.log_debug_errno(e, "Failed to parse systemd-tpm2 JSON fields"))?;

    let line = |name: &str, value: &str| cd.log_normal(&format!("\t{name:<18}{value}\n"));
    let flag = |f| if t.flags.contains(f) { "true" } else { "false" };
    let is_set = |v: &[u8]| if v.is_empty() { "false" } else { "true" };
    line("tpm2-hash-pcrs:", &tpm2_pcr_mask_to_string(t.hash_pcr_mask));
    line(
        "tpm2-pcr-bank:",
        tpm2_hash_alg_to_string(t.pcr_bank).unwrap_or("n/a"),
    );
    cd.log_normal(&format!(
        "\ttpm2-pubkey:{CRYPT_DUMP_LINE_SEP}{}\n",
        if t.pubkey.is_empty() {
            "(null)".to_owned()
        } else {
            crypt_dump_buffer_to_hex_string(&t.pubkey)
        }
    ));
    line(
        "tpm2-pubkey-ref:",
        t.pubkey_policy_ref.as_deref().unwrap_or("(null)"),
    );
    line(
        "tpm2-pubkey-pcrs:",
        &tpm2_pcr_mask_to_string(t.pubkey_pcr_mask),
    );
    if t.primary_alg != 0 {
        line(
            "tpm2-primary-alg:",
            tpm2_asym_alg_to_string(t.primary_alg).unwrap_or("n/a"),
        );
    }
    line("tpm2-pin:", flag(TPM2Flags::USE_PIN));
    line("tpm2-pcrlock:", flag(TPM2Flags::USE_PCRLOCK));
    line("tpm2-argon2id:", flag(TPM2Flags::USE_ARGON2ID));
    line("tpm2-salt:", is_set(&t.salt));
    line("tpm2-srk:", is_set(&t.srk));
    line("tpm2-pcrlock-nv:", is_set(&t.pcrlock_nv));
    for p in &t.policy_hash {
        cd.log_normal(&format!(
            "\ttpm2-policy-hash:{CRYPT_DUMP_LINE_SEP}{}\n",
            crypt_dump_buffer_to_hex_string(p)
        ));
    }
    for b in &t.blobs {
        cd.log_normal(&format!(
            "\ttpm2-blob:  {}\n",
            crypt_dump_buffer_to_hex_string(b)
        ));
    }
    Ok(())
}

pub struct Tpm2Plugin;

impl TokenPlugin for Tpm2Plugin {
    /// `usrptr` is a [`Tpm2PluginParams`].
    unsafe fn open(
        cd: TokenDevice,
        token: c_int,
        json: &str,
        pin: &[u8],
        usrptr: *mut c_void,
    ) -> Result<Erased> {
        let pin = Some(pin)
            .filter(|p| !p.is_empty())
            .map(|p| {
                let p = make_cstring(p, MakeCStringMode::AllowTrailingNul)?;
                std::str::from_utf8(p).map_err(|_e| Errno::EINVAL)
            })
            .transpose()
            .map_err(|e| cd.log_debug_errno(e, "Cannot normalize PIN"))?;

        let v = json::parse(json, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
            cd.log_debug_errno(
                e.errno,
                &format!("Token {token}: failed to parse JSON data"),
            );
            Errno::EPERM
        })?;
        let data = tpm2_parse_luks2_json_no_keyslot(&v).map_err(|e| open_error(cd, token, e))?;

        let (mut device, mut signature_path, mut pcrlock_path) = (None, None, None);
        // SAFETY: the caller says that it is NULL or a structure of this type.
        if let Some(p) = unsafe { usrptr.cast::<Tpm2PluginParams>().as_ref() } {
            if p.search_pcr_mask != u32::MAX && p.search_pcr_mask != data.hash_pcr_mask {
                cd.log_debug(&format!(
                    "Token {token}: PCR mask doesn't match expectation ({} vs. {})",
                    data.hash_pcr_mask, p.search_pcr_mask
                ));
                return Err(Errno::EPERM);
            }
            // SAFETY: it has strings or null in all three.
            device = unsafe { optional(p.device) }?;
            // SAFETY: as above.
            signature_path = unsafe { optional(p.signature_path) }?;
            // SAFETY: as above.
            pcrlock_path = unsafe { optional(p.pcrlock_path) }?;
        }
        let key = acquire_luks2_key(device, &data, signature_path, pcrlock_path, pin)
            .map_err(|e| open_error(cd, token, e))?;
        // In Base64, for compatibility with systemd-homed.
        Ok(Erased::from(base64mem(&*key).into_bytes()))
    }

    fn dump(cd: TokenDevice, json: &str) {
        let _ = dump(cd, json);
    }

    fn validate(cd: TokenDevice, json: &str) -> Result<bool> {
        validate(cd, json)
    }
}
