//! LUKS2 volumes that a TPM2 unlocks: `src/shared/cryptsetup-tpm2.c`, for programs, and the function of the same kind of
//! `src/cryptsetup/cryptsetup-tokens/luks2-tpm2.c`, for the plugin of libcryptsetup, which cannot ask for a PIN itself.
//!
//! What it takes to get the key of a volume is a [`Tpm2Luks2`]. Either `find_tpm2_auto_data()` finds one in the header,
//! or it is put together from options.

use std::borrow::Cow;

use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::hexdecoct::base64mem;
use sd_basic::memory_util::Erased;
use sd_basic::random_util::random_bytes;
use sd_basic::time::Usec;
use sd_basic::{
    Errno, Result, log_error_errno, log_error_errno_field, log_info, log_warning_errno,
};
use sd_shared::cryptsetup_util::{
    CRYPT_LUKS2, CryptDevice, cryptsetup_get_token_as_json, errno_is_cryptsetup_token_skip,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::Value;

use crate::tpm2_util::*;

/// Where to get the PIN from, `$PIN` aside.
#[derive(Clone, Copy, Debug, Default)]
pub struct AskPin<'a> {
    /// In `CLOCK_MONOTONIC`, 0 for no limit.
    pub until: Usec,
    pub credential: Option<&'a str>,
    pub flags: AskPasswordFlags,
}

/// The file with the sealed key, for a [`Tpm2Luks2`] without blobs. It can be a socket. A size of 0 is all of it.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyFile<'a> {
    pub path: &'a str,
    pub offset: u64,
    pub size: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct AcquireTpm2Key<'a> {
    pub volume_name: &'a str,
    /// `None` is the one of the system.
    pub device: Option<&'a str>,
    pub token: &'a Tpm2Luks2,
    /// `None` looks for tpm2-pcr-signature.json.
    pub signature_path: Option<&'a str>,
    /// `None` looks for pcrlock.json.
    pub pcrlock_path: Option<&'a str>,
    pub key_file: Option<KeyFile<'a>>,
    pub ask_pin: AskPin<'a>,
}

fn get_pin(ask: &AskPin<'_>, flags: AskPasswordFlags) -> Result<Erased> {
    if let Some(pin) = getenv_steal_erase("PIN")
        .map_err(|e| log_error_errno!(e, "Failed to acquire PIN from environment"))?
    {
        return Ok(Erased::from(pin.into_bytes()));
    }
    if flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "PIN querying disabled via 'headless' option. Use the '$PIN' environment variable."
        ));
    }
    let request = AskPasswordRequest {
        message: Some("Please enter TPM2 PIN:"),
        icon: Some("drive-harddisk"),
        keyring: Some("tpm2-pin"),
        credential: ask.credential,
        until: ask.until,
        ..Default::default()
    };
    let pins = ask_password_auto(&request, flags)
        .map_err(|e| log_error_errno!(e, "Failed to ask for user pin"))?;
    Ok(Erased::from(
        pins.first().ok_or(Errno::ENOANO)?.clone().into_bytes(),
    ))
}

/// What the TPM gets as PIN, and the first half of the key that Argon2id derives, if that is in use.
fn derive_pin(token: &Tpm2Luks2, pin: Erased) -> Result<(Erased, Option<Erased>)> {
    if token.flags.contains(TPM2Flags::USE_ARGON2ID) {
        if pin.is_empty() {
            return Err(log_error_synthetic!(
                Errno::ENOANO,
                "Argon2id PIN requires a non-empty PIN."
            ));
        }
        if token.salt.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Argon2id PIN requires salt in LUKS2 token."
            ));
        }
        let text = std::str::from_utf8(&pin).map_err(|_e| Errno::EINVAL)?;
        let (key1, tpm_pin) = tpm2_argon2id_derive_split(text, &token.salt, &token.argon2id_params)
            .map_err(|e| log_error_errno!(e, "Failed to perform Argon2id"))?;
        return Ok((tpm_pin, Some(key1)));
    }
    if token.salt.is_empty() {
        // Before version 253 there was no salt.
        return Ok((pin, None));
    }
    if pin.is_empty() {
        return Err(log_error_errno!(Errno::EINVAL, "Failed to perform PBKDF2"));
    }
    let salted = tpm2_util_pbkdf2_hmac_sha256(&pin, &token.salt);
    Ok((Erased::from(base64mem(&*salted).into_bytes()), None))
}

/// What is needed besides the token, and the device.
struct Unlocker<'a> {
    token: &'a Tpm2Luks2,
    blobs: Cow<'a, [Vec<u8>]>,
    signature: Option<Value>,
    pcrlock_policy: Option<Tpm2PCRLockPolicy>,
    context: Tpm2Context,
}

impl<'a> Unlocker<'a> {
    fn new(
        device: &str,
        token: &'a Tpm2Luks2,
        blobs: Cow<'a, [Vec<u8>]>,
        signature: Option<Value>,
        pcrlock_path: Option<&str>,
    ) -> Result<Self> {
        let mut pcrlock_policy = None;
        if token.flags.contains(TPM2Flags::USE_PCRLOCK) {
            pcrlock_policy = tpm2_pcrlock_policy_load(pcrlock_path)?;
            if pcrlock_policy.is_none() {
                // Such a credential may be sealed with the TPM itself.
                crate::creds_hook::install();
                pcrlock_policy =
                    tpm2_pcrlock_policy_from_credentials(&token.srk, &token.pcrlock_nv)?;
            }
            if pcrlock_policy.is_none() {
                return Err(log_error_synthetic!(
                    Errno::EREMOTE,
                    "Couldn't find pcrlock policy for volume."
                ));
            }
        }
        let context = tpm2_context_new_or_warn(Some(device))?;
        Ok(Self {
            token,
            blobs,
            signature,
            pcrlock_policy,
            context,
        })
    }

    fn unseal(&self, pin: Option<&[u8]>) -> Result<Erased> {
        let pin = pin
            .map(|p| std::str::from_utf8(p).map_err(|_e| Errno::EINVAL))
            .transpose()?;
        let t = self.token;
        tpm2_unseal(
            &self.context,
            &Tpm2UnsealParameters {
                hash_pcr_mask: t.hash_pcr_mask,
                pcr_bank: t.pcr_bank,
                pubkey: &t.pubkey,
                pubkey_policy_ref: t.pubkey_policy_ref.as_deref(),
                pubkey_pcr_mask: t.pubkey_pcr_mask,
                signature: self.signature.as_ref(),
                pin,
                pcrlock_policy: self.pcrlock_policy.as_ref(),
                primary_alg: t.primary_alg,
                blobs: &self.blobs,
                known_policy_hash: &t.policy_hash,
                srk: &t.srk,
            },
        )
    }
}

/// Logs what `tpm2_unseal()` returned, and turns it into what our callers return. Without a PIN there is no lockout.
fn unseal_failed(e: Errno, with_pin: bool) -> Errno {
    let warning = |what: &str| sd_basic::log_warning_errno_field!(e, "{what}");
    match e {
        Errno::EREMOTE => warning(
            "TPM key integrity check failed. Key enrolled in superblock most likely does not belong to this TPM.",
        ),
        Errno::EADDRNOTAVAIL => warning(
            "NV index referenced by token is missing, unwritten, or unusable, it could be for another system.",
        ),
        Errno::EUCLEAN => log_error_errno_field!(
            e,
            "PCR values kept changing while unsealing the TPM2 secret, giving up. Something on this system extends a PCR continuously."
        ),
        Errno::ENOLCK if with_pin => {
            log_error_errno_field!(e, "TPM is in dictionary attack lock-out mode.")
        }
        Errno::ENOSTR => log_warning_errno!(
            e,
            "No signature for current PCR policy in TPM2 signature JSON, token does not apply to current boot state"
        ),
        e if errno_is_tpm2_unseal_bad_pcr(e) => {
            log_warning_errno!(
                e,
                "TPM policy does not match current system state. Either system has been tampered with or policy out-of-date"
            );
            // Not ENOANO, which our callers take for a missing PIN.
            Errno::EPERM
        }
        e => log_error_errno!(e, "Failed to unseal secret using TPM2"),
    }
}

fn find_device(device: Option<&str>) -> Result<String> {
    match device {
        Some(d) => Ok(d.to_owned()),
        None => tpm2_find_device_auto().map_err(|e| match e {
            // So that the caller waits for one.
            Errno::ENODEV => Errno::EAGAIN,
            e => log_error_errno!(e, "Could not find TPM2 device"),
        }),
    }
}

fn volume_key(key1: Option<&Erased>, unsealed: Erased) -> Result<Erased> {
    match key1 {
        None => Ok(unsealed),
        Some(key1) => tpm2_argon2id_hkdf(key1, &unsealed)
            .map_err(|e| log_error_errno!(e, "Failed to derive volume key via HKDF")),
    }
}

/// The key of a volume, asking for the PIN if it needs one. In Base64 it is the passphrase of the slot.
///
/// - `EAGAIN`: there is no TPM2 yet
/// - `EPERM`, `ENOSTR`, `EREMOTE`, `EADDRNOTAVAIL`: the token is not for this state or TPM2, but another may be, see
///   `errno_is_tpm2_token_mismatch()`
/// - `EACCES`: wrong PINs only
/// - `ENOLCK`: there were too many of them
/// - `ENOPKG`: a PIN is needed, but nobody may be asked
pub fn acquire_tpm2_key(r: &AcquireTpm2Key<'_>) -> Result<Erased> {
    let device = find_device(r.device)?;

    let mut blobs = Cow::Borrowed(r.token.blobs.as_slice());
    if let (true, Some(f)) = (blobs.is_empty(), &r.key_file) {
        // This is how a service at the socket can tell which volume it is asked about.
        let mut nonce = [0; 8];
        random_bytes(&mut nonce);
        let bind_name = format!(
            "@{:x}/cryptsetup-tpm2/{}",
            u64::from_ne_bytes(nonce),
            r.volume_name
        );
        blobs = Cow::Owned(vec![read_full_file_full(
            AT_FDCWD,
            f.path,
            Some(f.offset).filter(|o| *o != 0),
            Some(f.size).filter(|s| *s != 0),
            ReadFullFileFlags::CONNECT_SOCKET,
            Some(&bind_name),
        )?]);
    }
    let mut signature = None;
    if r.token.pubkey_pcr_mask != 0 {
        signature = Some(
            tpm2_load_pcr_signature(r.signature_path)
                .map_err(|e| log_error_errno!(e, "Failed to load pcr signature"))?,
        );
    }
    let u = Unlocker::new(&device, r.token, blobs, signature, r.pcrlock_path)?;

    if !r.token.flags.contains(TPM2Flags::USE_PIN) {
        return u.unseal(None).map_err(|e| unseal_failed(e, false));
    }

    let what = if r.token.flags.contains(TPM2Flags::USE_ARGON2ID) {
        "password"
    } else {
        "PIN"
    };
    let mut flags = r.ask_pin.flags;
    for _ in 0..5 {
        let pin = get_pin(&r.ask_pin, flags)?;
        flags.remove(AskPasswordFlags::ACCEPT_CACHED);
        let (pin, key1) = derive_pin(r.token, pin)?;
        match u.unseal(Some(&pin)) {
            Ok(unsealed) => return volume_key(key1.as_ref(), unsealed),
            Err(e @ Errno::EILSEQ) => {
                sd_basic::log_warning_errno_field!(e, "Bad {what}.");
            }
            Err(e) => return Err(unseal_failed(e, true)),
        }
    }
    Err(Errno::EACCES)
}

/// `acquire_luks2_key()` of the plugin: asks nobody, `ENOANO` if a PIN is needed or if it is the wrong one.
pub fn acquire_luks2_key(
    device: Option<&str>,
    token: &Tpm2Luks2,
    signature_path: Option<&str>,
    pcrlock_path: Option<&str>,
    pin: Option<&str>,
) -> Result<Erased> {
    let device = find_device(device)?;
    if token.flags.contains(TPM2Flags::USE_PIN) && pin.is_none() {
        return Err(Errno::ENOANO);
    }
    let argon2id = token.flags.contains(TPM2Flags::USE_ARGON2ID);
    let (pin, key1) = match pin {
        Some(pin) => {
            let (pin, key1) = derive_pin(token, Erased::from(pin.as_bytes().to_vec()))?;
            (Some(pin), key1)
        }
        None if argon2id => {
            derive_pin(token, Erased::default()).map(|(pin, key1)| (Some(pin), key1))?
        }
        None => (None, None),
    };
    let mut signature = None;
    if token.pubkey_pcr_mask != 0 {
        signature = Some(
            tpm2_load_pcr_signature(signature_path)
                .map_err(|e| log_error_errno!(e, "Failed to load PCR signature"))?,
        );
    }
    let u = Unlocker::new(
        &device,
        token,
        Cow::Borrowed(&token.blobs),
        signature,
        pcrlock_path,
    )?;
    let unsealed = u.unseal(pin.as_deref()).map_err(|e| match e {
        Errno::EILSEQ => {
            log_error_synthetic!(
                Errno::ENOANO,
                "Bad {}.",
                if argon2id { "password" } else { "PIN" }
            )
        }
        e => unseal_failed(e, true),
    })?;
    volume_key(key1.as_ref(), unsealed)
}

/// The first of our tokens from `start_token` on, if `search_pcr_mask` is given one that is bound to exactly these PCRs.
/// Returns its index too. `ENXIO` if there is none.
pub fn find_tpm2_auto_data(
    cd: &CryptDevice,
    search_pcr_mask: Option<u32>,
    start_token: i32,
) -> Result<(i32, Tpm2Luks2)> {
    for token in start_token..cd.token_max(CRYPT_LUKS2) {
        let v = match cryptsetup_get_token_as_json(cd, token, Some("systemd-tpm2")) {
            Err(e) if errno_is_cryptsetup_token_skip(e) => continue,
            v => v.map_err(|e| log_error_errno!(e, "Failed to read JSON token data off disk"))?,
        };
        let data = match tpm2_parse_luks2_json(&v) {
            // Something that is not ours is wrong with it.
            Err(Errno::EUCLEAN) => continue,
            d => d.map_err(|e| log_error_errno!(e, "Failed to parse TPM2 JSON data"))?,
        };
        if search_pcr_mask.is_none_or(|m| m == data.hash_pcr_mask) {
            if start_token <= 0 {
                log_info!("Automatically discovered security TPM2 token unlocks volume.");
            }
            return Ok((token, data));
        }
    }
    Err(log_error_synthetic!(
        Errno::ENXIO,
        "No valid TPM2 token data found."
    ))
}

#[cfg(test)]
#[path = "tests/cryptsetup_tpm2.rs"]
mod tests;
