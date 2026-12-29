//! `src/shared/cryptsetup-fido2.c`: volumes that a FIDO2 token unlocks.

use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, ask_password_auto,
};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::memory_util::Erased;
use sd_basic::time::Usec;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_warning_errno};
use sd_shared::cryptsetup_util::{
    CRYPT_LUKS2, CryptDevice, cryptsetup_get_keyslot_from_token, cryptsetup_get_token_as_json,
    errno_is_cryptsetup_token_skip,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{Kind, Value};

use crate::fido2_util::fido2_read_salt_file;
use crate::libfido2_util::{Fido2EnrollFlags, fido2_have_device, fido2_use_hmac_hash};
use crate::log_debug_synthetic;

/// Where the salt comes from.
#[derive(Clone, Copy, Debug)]
pub enum Fido2Salt<'a> {
    Data(&'a [u8]),
    /// It can be a socket. The size is that of the salt, whatever `keyfile-size=` says.
    File {
        path: &'a str,
        size: usize,
        offset: u64,
    },
}

/// `EAGAIN` if there is no token yet, and otherwise as `fido2_use_hmac_hash()`. Asks for the PIN until it is the right one.
#[expect(
    clippy::too_many_arguments,
    reason = "those of upstream's acquire_fido2_key()"
)]
pub fn acquire_fido2_key(
    volume_name: &str,
    device: Option<&str>,
    rp_id: Option<&str>,
    cid: &[u8],
    salt: Fido2Salt<'_>,
    until: Usec,
    required: Fido2EnrollFlags,
    mut askpw_flags: AskPasswordFlags,
) -> Result<Erased> {
    type F = Fido2EnrollFlags;
    let headless = askpw_flags.contains(AskPasswordFlags::HEADLESS);
    if required.intersects(F::PIN | F::UP | F::UV) && headless {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "Local verification is required to unlock this volume, but the 'headless' parameter was set."
        ));
    }

    let loaded_salt;
    let salt = match salt {
        Fido2Salt::Data(data) => data,
        Fido2Salt::File { path, size, offset } => {
            if size > 0 {
                log_debug!("Ignoring 'keyfile-size=' option for a FIDO2 salt file.");
            }
            loaded_salt =
                fido2_read_salt_file(path, offset, "cryptsetup", volume_name).map(Erased::from)?;
            &loaded_salt
        }
    };

    let mut pins = getenv_steal_erase("PIN")
        .map_err(|e| log_error_errno!(e, "Failed to acquire password from environment"))?
        .map_or_else(Passwords::default, |pin| Passwords::from(vec![pin]));

    // It would be confusing to be asked for the PIN of a token that is not plugged in.
    if !fido2_have_device(device)? {
        return Err(Errno::EAGAIN);
    }
    loop {
        // Without a PIN at first, which finds out whether one of the tokens has the credential at all.
        match fido2_use_hmac_hash(
            device,
            rp_id.unwrap_or("io.systemd.cryptsetup"),
            salt,
            cid,
            &pins,
            required,
        ) {
            Err(Errno::ENOANO | Errno::ENOLCK) => {}
            r => return r,
        }
        if headless {
            return Err(log_error_synthetic!(
                Errno::ENOPKG,
                "PIN querying disabled via 'headless' option. Use the '$PIN' environment variable."
            ));
        }
        let request = AskPasswordRequest {
            message: Some("Please enter security token PIN:"),
            icon: Some("drive-harddisk"),
            keyring: Some("fido2-pin"),
            credential: Some("cryptsetup.fido2-pin"),
            until,
            ..Default::default()
        };
        pins = ask_password_auto(&request, askpw_flags)
            .map_err(|e| log_error_errno!(e, "Failed to ask for user password"))?;
        askpw_flags -= AskPasswordFlags::ACCEPT_CACHED;
    }
}

fn bytes(v: &Value) -> Result<Vec<u8>> {
    unbase64mem(v.as_str().ok_or(Errno::EINVAL)?)
}

/// What a token in the header says that it needs. Version 248 did not have these fields: then `unset` is what it did.
fn requirement(
    v: &Value,
    field: &str,
    flag: Fido2EnrollFlags,
    unset: Fido2EnrollFlags,
) -> Result<Fido2EnrollFlags> {
    match v.get(field).map(Value::kind) {
        None => Ok(unset),
        Some(Kind::Bool(true)) => Ok(flag),
        Some(Kind::Bool(false)) => Ok(Fido2EnrollFlags::empty()),
        Some(_) => Err(log_error_synthetic!(
            Errno::EINVAL,
            "FIDO2 token data's '{field}' field is not a boolean."
        )),
    }
}

/// Tries the tokens of the LUKS2 header one after the other.
pub fn acquire_fido2_key_auto(
    cd: &CryptDevice,
    name: &str,
    fido2_device: Option<&str>,
    until: Usec,
    askpw_flags: AskPasswordFlags,
) -> Result<Erased> {
    type F = Fido2EnrollFlags;
    let mut last = None;
    // Upstream collects the requirements of all tokens that it has tried.
    let mut required = F::empty();
    for token in 0..cd.token_max(CRYPT_LUKS2) {
        let v = match cryptsetup_get_token_as_json(cd, token, Some("systemd-fido2")) {
            Err(e) if errno_is_cryptsetup_token_skip(e) => continue,
            v => v.map_err(|e| log_error_errno!(e, "Failed to read JSON token data off disk"))?,
        };
        if let Err(e) = cryptsetup_get_keyslot_from_token(&v) {
            // This field belongs to LUKS2, not to us.
            log_warning_errno!(
                e,
                "Failed to extract keyslot index from FIDO2 JSON data token {token}, skipping"
            );
            continue;
        }
        let field = |name: &str| {
            v.get(name).ok_or_else(|| {
                log_error_synthetic!(Errno::EINVAL, "FIDO2 token data lacks '{name}' field.")
            })
        };
        let cid = bytes(field("fido2-credential")?)
            .map_err(|e| log_error_errno!(e, "Invalid base64 data in 'fido2-credential' field"))?;
        let salt = bytes(field("fido2-salt")?)
            .map_err(|e| log_error_errno!(e, "Failed to decode base64 encoded salt"))?;
        let rp = v
            .get("fido2-rp")
            .map(|w| {
                w.as_str().ok_or_else(|| {
                    log_error_synthetic!(
                        Errno::EINVAL,
                        "FIDO2 token data's 'fido2-rp' field is not a string."
                    )
                })
            })
            .transpose()?;
        for (field, flag, unset) in [
            ("fido2-clientPin-required", F::PIN, F::PIN_IF_NEEDED),
            ("fido2-up-required", F::UP, F::UP_IF_NEEDED),
            ("fido2-uv-required", F::UV, F::UV_OMIT),
        ] {
            let r = requirement(&v, field, flag, unset)?;
            if r != unset {
                required -= flag;
            }
            required |= r;
        }

        let r = acquire_fido2_key(
            name,
            fido2_device,
            rp,
            &cid,
            Fido2Salt::Data(&salt),
            until,
            required,
            askpw_flags,
        );
        let done = r.is_ok();
        last = Some(r);
        if done {
            break;
        }
    }
    match last {
        None => Err(log_error_synthetic!(
            Errno::ENXIO,
            "No valid FIDO2 token data found."
        )),
        // The caller waits for a token.
        Some(Err(e @ Errno::EAGAIN)) => Err(log_debug_synthetic!(
            e,
            "FIDO2 token does not exist, or UV is blocked."
        )),
        Some(Err(e)) => Err(log_error_errno!(
            e,
            "Failed to unlock LUKS volume with FIDO2 token"
        )),
        Some(Ok(key)) => {
            log_info!("Unlocked volume via automatically discovered security FIDO2 token.");
            Ok(key)
        }
    }
}
