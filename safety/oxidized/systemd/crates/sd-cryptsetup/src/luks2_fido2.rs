//! `luks2-fido2.c` and `cryptsetup-token-systemd-fido2.c` of `src/cryptsetup/cryptsetup-tokens`: the plugin for the tokens
//! that `systemd-cryptenroll --fido2-device=` makes.

use std::ffi::{CStr, c_int, c_void};

use sd_basic::hexdecoct::{base64mem, unbase64mem};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sd_varlink::json::{ParseFlags, Value, parse};

use crate::cryptsetup_token_util::{
    CRYPT_DUMP_LINE_SEP, TokenDevice, TokenPlugin, crypt_dump_buffer_to_hex_string,
    crypt_normalize_pin,
};
use crate::libfido2_util::{Fido2EnrollFlags, fido2_use_hmac_hash};

pub const TOKEN_NAME: &str = "systemd-fido2";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Luks2Fido2 {
    pub rp_id: Option<String>,
    pub salt: Vec<u8>,
    pub cid: Vec<u8>,
    pub required: Fido2EnrollFlags,
}

/// An object, `EINVAL` if it is something else.
pub(crate) fn parse_object(json: &str) -> Result<Value> {
    let v = parse(json, ParseFlags::empty()).map_err(|_invalid| Errno::EINVAL)?;
    if v.is_object() {
        Ok(v)
    } else {
        Err(Errno::EINVAL)
    }
}

pub(crate) fn variant_unbase64(v: &Value) -> Result<Vec<u8>> {
    unbase64mem(v.as_str().ok_or(Errno::EINVAL)?)
}

/// The text is one that `validate()` has seen.
pub fn parse_luks2_fido2_data(cd: TokenDevice, json: &str) -> Result<Luks2Fido2> {
    type F = Fido2EnrollFlags;
    let v =
        parse_object(json).map_err(|e| cd.log_error_errno(e, "Failed to parse JSON token data"))?;
    let field = |name: &str, called: &str| {
        variant_unbase64(v.get(name).ok_or(Errno::EINVAL)?)
            .map_err(|e| cd.log_error_errno(e, &format!("Failed to parse '{called}' field")))
    };
    let cid = field("fido2-credential", "fido2-credentials")?;
    let salt = field("fido2-salt", "fido2-salt")?;
    let mut required = F::empty();
    for (name, flag, unset) in [
        ("fido2-clientPin-required", F::PIN, F::PIN_IF_NEEDED),
        ("fido2-up-required", F::UP, F::UP_IF_NEEDED),
        ("fido2-uv-required", F::UV, F::UV_OMIT),
    ] {
        required |= match v.get(name) {
            // Version 248 did not have these fields, and did this.
            None => unset,
            Some(b) if b.as_bool() == Some(true) => flag,
            Some(_) => F::empty(),
        };
    }
    Ok(Luks2Fido2 {
        rp_id: v.get("fido2-rp").and_then(Value::as_str).map(str::to_owned),
        salt,
        cid,
        required,
    })
}

pub fn acquire_luks2_key(
    cd: TokenDevice,
    json: &str,
    device: Option<&str>,
    pin: Option<&str>,
) -> Result<Erased> {
    let token = parse_luks2_fido2_data(cd, json)?;
    if token.required.contains(Fido2EnrollFlags::PIN) && pin.is_none() {
        return Err(Errno::ENOANO);
    }
    let mut pins: Vec<String> = pin.map(str::to_owned).into_iter().collect();
    let r = fido2_use_hmac_hash(
        device,
        token.rp_id.as_deref().unwrap_or("io.systemd.cryptsetup"),
        &token.salt,
        &token.cid,
        &pins,
        token.required,
    );
    for pin in pins.drain(..) {
        drop(Erased::from(pin.into_bytes()));
    }
    let key = r.map_err(|e| match e {
        // To libcryptsetup a wrong PIN is the same as none.
        Errno::ENOLCK => Errno::ENOANO,
        e => e,
    })?;
    // homed needs a passphrase that is text, so all of them are.
    Ok(Erased::from(base64mem(&*key).into_bytes()))
}

pub struct Fido2Plugin;

impl TokenPlugin for Fido2Plugin {
    /// `usrptr` is the path of the device, a string.
    unsafe fn open(
        cd: TokenDevice,
        _token: c_int,
        json: &str,
        pin: &[u8],
        usrptr: *mut c_void,
    ) -> Result<Erased> {
        let pin = crypt_normalize_pin(pin)
            .and_then(|p| {
                p.map(|p| {
                    std::str::from_utf8(&p)
                        .map(str::to_owned)
                        .map_err(|_not_utf8| Errno::EINVAL)
                })
                .transpose()
            })
            .map_err(|e| cd.log_debug_errno(e, "Cannot normalize PIN"))?;
        // SAFETY: as the caller says.
        let device = (!usrptr.is_null()).then(|| unsafe { CStr::from_ptr(usrptr.cast()) });
        let device = device
            .map(|d| d.to_str().map_err(|_not_utf8| Errno::EINVAL))
            .transpose()?;
        let r = acquire_luks2_key(cd, json, device, pin.as_deref());
        drop(pin.map(|p| Erased::from(p.into_bytes())));
        r
    }

    fn dump(cd: TokenDevice, json: &str) {
        type F = Fido2EnrollFlags;
        let t = match parse_luks2_fido2_data(cd, json) {
            Ok(t) => t,
            Err(e) => {
                let e = sd_basic::errno::strerror(e);
                cd.log_debug(&format!("Failed to parse {TOKEN_NAME} metadata: {e}."));
                return;
            }
        };
        cd.log_normal(&format!(
            "\tfido2-credential:{CRYPT_DUMP_LINE_SEP}{}\n",
            crypt_dump_buffer_to_hex_string(&t.cid)
        ));
        cd.log_normal(&format!(
            "\tfido2-salt: {}\n",
            crypt_dump_buffer_to_hex_string(&t.salt)
        ));
        if let Some(rp_id) = t.rp_id {
            cd.log_normal(&format!("\tfido2-rp:   {rp_id}\n"));
        }
        for (name, flag, unset) in [
            ("fido2-clientPin-required", F::PIN, F::PIN_IF_NEEDED),
            ("fido2-up-required", F::UP, F::UP_IF_NEEDED),
            ("fido2-uv-required", F::UV, F::UV_OMIT),
        ] {
            let required = t.required.contains(flag);
            if required || !t.required.contains(unset) {
                cd.log_normal(&format!("\t{name}:{CRYPT_DUMP_LINE_SEP}{required}\n"));
            }
        }
    }

    fn validate(cd: TokenDevice, json: &str) -> Result<bool> {
        let failed = |e, what: &str| {
            let e2 = sd_basic::errno::strerror(e);
            cd.log_debug(&format!("{what}: {e2}."));
            e
        };
        let v = parse_object(json)
            .map_err(|e| failed(e, &format!("Could not parse {TOKEN_NAME} json object")))?;
        for (name, invalid) in [
            (
                "fido2-credential",
                "Invalid base64 data in 'fido2-credential' field",
            ),
            ("fido2-salt", "Failed to decode base64 encoded salt"),
        ] {
            let Some(w) = v.get(name) else {
                cd.log_debug(&format!("FIDO2 token data lacks '{name}' field."));
                return Ok(false);
            };
            variant_unbase64(w).map_err(|e| failed(e, invalid))?;
        }
        if v.get("fido2-rp").is_some_and(|w| !w.is_string()) {
            cd.log_debug("FIDO2 token data's 'fido2-rp' field is not a string.");
            return Ok(false);
        }
        for name in [
            "fido2-clientPin-required",
            "fido2-up-required",
            "fido2-uv-required",
        ] {
            if v.get(name).is_some_and(|w| !w.is_boolean()) {
                cd.log_debug(&format!(
                    "FIDO2 token data's '{name}' field is not a boolean."
                ));
                return Ok(false);
            }
        }
        Ok(true)
    }
}
