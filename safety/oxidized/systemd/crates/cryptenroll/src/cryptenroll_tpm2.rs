//! `src/cryptenroll/cryptenroll-tpm2.c`

use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::hexdecoct::{base64mem, unhexmem};
use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_info, log_notice, log_warning_errno,
};
use sd_shared::cryptsetup_util::{
    CRYPT_ANY_SLOT, CRYPT_LUKS2, CryptDevice, cryptsetup_add_token_json,
    cryptsetup_get_keyslot_from_token, cryptsetup_get_token_as_json,
    errno_is_cryptsetup_token_skip,
};
use sd_shared::log_error_synthetic;
use sd_tpm2::cryptsetup_tpm2::{AcquireTpm2Key, AskPin, acquire_tpm2_key, find_tpm2_auto_data};
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::TPM2_SHA256_DIGEST_SIZE;
use sd_varlink::json::Value;

use crate::context::{EnrollContext, Tpm2WithPin};
use crate::cryptenroll_password::{Unlocked, ask_twice};

/// The slot of a token that has exactly these policies.
fn search_policy_hash(cd: &CryptDevice, policy_hash: &[Vec<u8>]) -> Result<Option<i32>> {
    for token in 0..cd.token_max(CRYPT_LUKS2) {
        let v = match cryptsetup_get_token_as_json(cd, token, Some("systemd-tpm2")) {
            Err(e) if errno_is_cryptsetup_token_skip(e) => continue,
            v => v.map_err(|e| log_error_errno!(e, "Failed to read JSON token data off disk"))?,
        };
        let keyslot = match cryptsetup_get_keyslot_from_token(&v) {
            Ok(s) => s,
            // The field belongs to LUKS2, so it is not for us to complain.
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine keyslot of JSON token {token}, skipping"
                );
                continue;
            }
        };
        // One hash alone is not in an array.
        let hashes = match v.get("tpm2-policy-hash") {
            None => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "TPM2 token data lacks 'tpm2-policy-hash' field."
                ));
            }
            Some(v) => v
                .as_array()
                .map_or(std::slice::from_ref(v), |a| a.as_slice()),
        };
        if hashes.len() != policy_hash.len() {
            continue;
        }
        let hashes: Vec<Vec<u8>> = hashes
            .iter()
            .map(|h| h.as_str().ok_or(Errno::EINVAL).and_then(unhexmem))
            .collect::<Result<_>>()
            .map_err(|e| log_error_errno!(e, "Invalid hex data in 'tpm2-policy-hash' field"))?;
        if hashes == policy_hash {
            return Ok(Some(keyslot));
        }
    }
    Ok(None)
}

fn get_pin() -> Result<Erased> {
    let pin = getenv_steal_erase("NEWPIN")
        .map_err(|e| log_error_errno!(e, "Failed to acquire PIN from environment"))?;
    if let Some(pin) = pin {
        return Ok(Erased::from(pin.into_bytes()));
    }
    let request = AskPasswordRequest {
        icon: Some("drive-harddisk"),
        keyring: Some("tpm2-pin"),
        credential: Some("cryptenroll.new-tpm2-pin"),
        until: USEC_INFINITY,
        ..Default::default()
    };
    ask_twice(
        "Please enter TPM2 PIN",
        request,
        5,
        "Failed to ask for user pin",
        "PINs didn't match, please try again!",
    )
}

pub fn load_volume_key_tpm2(c: &EnrollContext, cd: &CryptDevice) -> Result<Unlocked> {
    let mut found_some = false;
    let mut start_token = 0;
    let decrypted_key = loop {
        let (token, data) = match find_tpm2_auto_data(cd, None, start_token) {
            Ok(d) => d,
            Err(Errno::ENXIO) => {
                log_notice!(
                    "{}",
                    if found_some {
                        "No TPM2 metadata matching the current system state found in LUKS2 header."
                    } else {
                        "No TPM2 metadata enrolled in LUKS2 header."
                    }
                );
                return Err(Errno::EAGAIN);
            }
            Err(e) if errno_is_not_supported(e) => {
                log_debug!("TPM2 support not available.");
                return Err(Errno::EAGAIN);
            }
            Err(e) => return Err(e),
        };
        found_some = true;

        let flags = if c.interactive {
            AskPasswordFlags::empty()
        } else {
            AskPasswordFlags::HEADLESS
        };
        let r = acquire_tpm2_key(&AcquireTpm2Key {
            volume_name: &c.node,
            device: c.unlock_tpm2_device.as_deref(),
            token: &data,
            signature_path: None,
            pcrlock_path: None,
            key_file: None,
            ask_pin: AskPin {
                until: 0,
                credential: Some("cryptenroll.tpm2-pin"),
                flags,
            },
        });
        match r {
            Err(Errno::EACCES | Errno::ENOLCK) => {
                log_notice!("TPM2 PIN unlock failed");
                return Err(Errno::EAGAIN);
            }
            Err(e) if errno_is_tpm2_token_mismatch(e) => start_token = token + 1,
            r => break r.map_err(|e| log_error_errno!(e, "Unlocking via TPM2 device failed"))?,
        }
    };

    let passphrase = Erased::from(base64mem(&*decrypted_key).into_bytes());
    cd.volume_key_get(CRYPT_ANY_SLOT, &passphrase)
        .map_err(|e| log_error_errno!(e, "Unlocking via TPM2 device failed"))
}

/// The PIN as the TPM gets it, and what to derive the volume key with besides the secret of the TPM.
struct Pin {
    tpm_pin: String,
    key1: Option<Erased>,
    salt: Vec<u8>,
    flags: TPM2Flags,
}

impl Drop for Pin {
    fn drop(&mut self) {
        drop(Erased::from(std::mem::take(&mut self.tpm_pin).into_bytes()));
        drop(Erased::from(std::mem::take(&mut self.salt)));
    }
}

fn prepare_pin(c: &EnrollContext) -> Result<Option<Pin>> {
    if c.tpm2_pin == Tpm2WithPin::No {
        return Ok(None);
    }
    let pin = get_pin()?;
    let salt = crypto_random_bytes_allocate_iovec(TPM2_SHA256_DIGEST_SIZE)
        .map_err(|e| log_error_errno!(e, "Failed to acquire random salt"))?;
    let text = |b: &[u8]| {
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_e| Errno::EINVAL)
    };
    if c.tpm2_pin == Tpm2WithPin::Yes {
        if pin.is_empty() {
            return Err(log_error_synthetic!(
                Errno::ENOANO,
                "Argon2id PIN requires a non-empty PIN."
            ));
        }
        let (key1, tpm_pin) =
            tpm2_argon2id_derive_split(&text(&pin)?, &salt, &c.tpm2_argon2id_params)
                .map_err(|e| log_error_errno!(e, "Failed to perform Argon2id"))?;
        return Ok(Some(Pin {
            tpm_pin: text(&tpm_pin)?,
            key1: Some(key1),
            salt,
            flags: TPM2Flags::USE_PIN | TPM2Flags::USE_ARGON2ID,
        }));
    }
    if pin.is_empty() {
        return Err(log_error_errno!(Errno::EINVAL, "Failed to perform PBKDF2"));
    }
    let salted = tpm2_util_pbkdf2_hmac_sha256(&pin, &salt);
    Ok(Some(Pin {
        tpm_pin: base64mem(&*salted),
        key1: None,
        salt,
        flags: TPM2Flags::USE_PIN,
    }))
}

/// The public key for signed PCR policies, and a signature by it to check that unlocking is going to work.
#[derive(Default)]
struct PublicKey {
    pem: Vec<u8>,
    public: Option<sd_tpm2::tss::TpmtPublic>,
    signature: Option<Value>,
}

fn load_public_key(c: &EnrollContext) -> Result<PublicKey> {
    if c.tpm2_public_key.is_none() && !c.tpm2_load_public_key {
        return Ok(PublicKey::default());
    }
    let pem = match tpm2_load_pcr_public_key(c.tpm2_public_key.as_deref()) {
        Err(e @ Errno::ENOENT) if c.tpm2_public_key.is_none() && c.tpm2_signature.is_none() => {
            log_debug_errno!(e, "Failed to read TPM2 PCR public key, proceeding without");
            return Ok(PublicKey::default());
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to read TPM PCR public key"))?,
    };
    let public = tpm2_tpm2b_public_from_pem(&pem)
        .map_err(|e| log_error_errno!(e, "Could not convert public key to TPM2B_PUBLIC"))?;
    let signature = c
        .tpm2_signature
        .as_deref()
        .map(|path| tpm2_load_pcr_signature(Some(path)))
        .transpose()
        .map_err(|e| log_error_errno!(e, "Failed to read TPM PCR signature"))?;
    Ok(PublicKey {
        pem,
        public: Some(public),
        signature,
    })
}

/// What to seal with: the TPM itself, or the public part of its key.
enum Sealer {
    Tpm(Tpm2Context),
    DeviceKey(sd_tpm2::tss::TpmtPublic),
}

impl Sealer {
    /// Completes the PCR values as well.
    fn new(c: &EnrollContext, values: &mut [Tpm2PCRValue]) -> Result<Self> {
        if let Some(path) = &c.tpm2_device_key {
            let public = tpm2_load_public_key_file(path)?;
            if !tpm2_pcr_values_has_all_values(values) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Must provide all PCR values when using TPM2 device key."
                ));
            }
            return Ok(Self::DeviceKey(public));
        }
        let context = tpm2_context_new_or_warn(c.tpm2_device.as_deref())?;
        if !tpm2_pcr_values_has_all_values(values) {
            tpm2_pcr_read_missing_values(&context, values)
                .map_err(|e| log_error_errno!(e, "Could not read pcr values"))?;
        }
        Ok(Self::Tpm(context))
    }

    fn seal(&self, handle: u32, policy_hash: &[Vec<u8>], pin: Option<&str>) -> Result<Tpm2Sealed> {
        match self {
            Self::Tpm(context) => tpm2_seal(context, handle, policy_hash, pin),
            Self::DeviceKey(public) => {
                let policy = policy_hash.first().ok_or(Errno::EINVAL)?;
                let (secret, blob, srk) =
                    tpm2_calculate_seal(handle, public, None, None, Some(policy), pin)?;
                Ok(Tpm2Sealed {
                    secret,
                    blobs: vec![blob],
                    primary_alg: public.type_(),
                    srk,
                })
            }
        }
    }
}

/// Bank and mask of the PCRs whose values are part of the policy, or that signatures are about.
fn select_pcrs(
    sealer: &Sealer,
    values: &[Tpm2PCRValue],
    pubkey_pcr_mask: u32,
) -> Result<(u16, u32)> {
    if let Some(first) = values.first() {
        let count = tpm2_pcr_values_hash_count(values)
            .map_err(|e| log_error_errno!(e, "Could not get hash count"))?;
        if count > 1 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Multiple PCR banks selected."
            ));
        }
        let mask = tpm2_pcr_values_to_mask(values, first.hash)
            .map_err(|e| log_error_errno!(e, "Could not get hash mask"))?;
        return Ok((first.hash, mask));
    }
    match sealer {
        Sealer::Tpm(context) if pubkey_pcr_mask != 0 => {
            tpm2_get_best_pcr_bank(context, pubkey_pcr_mask)
                .map(|bank| (bank, 0))
                .map_err(|e| log_error_errno!(e, "Failed to determine best PCR bank"))
        }
        _ => Ok((0, 0)),
    }
}

/// The slot, and the one to wipe in exchange if this is a new PIN for the same policy.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn enroll_tpm2(
    c: &EnrollContext,
    cd: &CryptDevice,
    volume_key: &[u8],
) -> Result<(i32, Option<i32>)> {
    assert!(
        tpm2_pcr_values_valid(&c.tpm2_hash_pcr_values),
        "PCR values that nobody checked"
    );
    let node = cd.device_name().unwrap_or_default();

    let pin = prepare_pin(c)?;
    let tpm_pin = pin.as_ref().map(|p| p.tpm_pin.as_str());
    let mut flags = pin.as_ref().map_or(TPM2Flags::empty(), |p| p.flags);

    let pubkey = load_public_key(c)?;
    let pubkey_pcr_mask = if pubkey.public.is_some() {
        c.tpm2_public_key_pcr_mask
    } else {
        0
    };
    let policy_ref = c
        .tpm2_public_key_policyref
        .as_deref()
        .filter(|_| pubkey.public.is_some());

    let mut any_pcr_value_specified = tpm2_pcr_values_has_any_values(&c.tpm2_hash_pcr_values);
    let mut pcrlock_policy = None;
    if let Some(path) = &c.tpm2_pcrlock {
        pcrlock_policy = Some(tpm2_pcrlock_policy_load(Some(path))?.ok_or_else(|| {
            log_error_synthetic!(Errno::ENOENT, "Couldn't find pcrlock policy {path}.")
        })?);
        any_pcr_value_specified = true;
        flags |= TPM2Flags::USE_PCRLOCK;
    }
    let pcrlock_policy = pcrlock_policy.as_ref();

    let mut values = c.tpm2_hash_pcr_values.clone();
    let sealer = Sealer::new(c, &mut values)?;
    let (hash_pcr_bank, hash_pcr_mask) = select_pcrs(&sealer, &values, pubkey_pcr_mask)?;

    // PolicyAuthorize for signed PCRs and PolicyAuthorizeNV for pcrlock do not go together. With both the secret has two
    // halves, the first sealed with the one and the second with the other.
    let calculate = |public: Option<&_>, pcrlock: Option<&_>| -> Result<Vec<u8>> {
        let mut digest = vec![0; TPM2_SHA256_DIGEST_SIZE];
        let policy_ref = policy_ref.filter(|_| public.is_some());
        tpm2_calculate_sealing_policy(
            &values,
            public,
            policy_ref,
            pin.is_some(),
            pcrlock,
            &mut digest,
        )?;
        Ok(digest)
    };
    let public = pubkey.public.as_ref();
    let mut policy_hash = vec![calculate(
        public,
        pcrlock_policy.filter(|_| public.is_none()),
    )?];
    if public.is_some() && pcrlock_policy.is_some() {
        if matches!(sealer, Sealer::DeviceKey(_)) {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Combined signed PCR policies and pcrlock policies cannot be calculated offline, currently."
            ));
        }
        policy_hash.push(calculate(None, pcrlock_policy)?);
    }

    let Tpm2Sealed {
        secret,
        blobs,
        primary_alg,
        srk,
    } = sealer
        .seal(c.tpm2_seal_key_handle, &policy_hash, tpm_pin)
        .map_err(|e| log_error_errno!(e, "Failed to seal to TPM2"))?;

    let slot_to_wipe = search_policy_hash(cd, &policy_hash)?;
    match slot_to_wipe {
        None => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "PCR policy hash not yet enrolled, enrolling now."
            );
        }
        Some(_) if pin.is_some() => {
            log_debug!("This PCR set is already enrolled, re-enrolling anyway to update PIN.");
        }
        Some(slot) => {
            log_info!("This PCR set is already enrolled, executing no operation.");
            // The caller must not wipe this one.
            return Ok((slot, None));
        }
    }

    // Whether it can be unsealed can only be told if it is for the current state.
    if let Sealer::Tpm(context) = &sealer
        && (public.is_none() || pubkey.signature.is_some())
        && !any_pcr_value_specified
    {
        log_debug!("Unsealing for verification...");
        let unsealed = tpm2_unseal(context, &Tpm2UnsealParameters {
            hash_pcr_mask,
            pcr_bank: hash_pcr_bank,
            pubkey: &pubkey.pem,
            pubkey_policy_ref: policy_ref,
            pubkey_pcr_mask,
            signature: pubkey.signature.as_ref(),
            pin: tpm_pin,
            pcrlock_policy,
            primary_alg,
            blobs: &blobs,
            known_policy_hash: &policy_hash,
            srk: &srk,
        })
        .map_err(|e| match e {
            Errno::EUCLEAN => log_error_errno_field!(
                e,
                "PCR values kept changing while unsealing the TPM2 secret, giving up. Something on this system extends a PCR continuously."
            ),
            e => log_error_errno!(e, "Failed to unseal secret using TPM2"),
        })?;
        if unsealed != secret {
            return Err(log_error_synthetic!(
                Errno::ENOTRECOVERABLE,
                "TPM2 seal/unseal verification failed."
            ));
        }
    }

    let key = match pin.as_ref().and_then(|p| p.key1.as_ref()) {
        Some(key1) => tpm2_argon2id_hkdf(key1, &secret)
            .map_err(|e| log_error_errno!(e, "Failed to derive final volume key via HKDF"))?,
        None => secret,
    };
    // In Base64, for compatibility with systemd-homed, and because it might have to be typed in.
    let passphrase = Erased::from(base64mem(&*key).into_bytes());

    cd.set_minimal_pbkdf()
        .map_err(|e| log_error_errno!(e, "Failed to set minimal PBKDF"))?;
    let keyslot = cd
        .keyslot_add_by_volume_key(CRYPT_ANY_SLOT, volume_key, &passphrase)
        .map_err(|e| log_error_errno!(e, "Failed to add new TPM2 key to {node}"))?;

    let v = tpm2_make_luks2_json(&Tpm2Luks2 {
        keyslot,
        hash_pcr_mask,
        pcr_bank: hash_pcr_bank,
        pubkey: pubkey.pem,
        pubkey_policy_ref: policy_ref.map(str::to_owned),
        pubkey_pcr_mask,
        primary_alg,
        blobs,
        policy_hash,
        salt: pin.as_ref().map(|p| p.salt.clone()).unwrap_or_default(),
        srk,
        pcrlock_nv: pcrlock_policy
            .map(|p| p.nv_handle.clone())
            .unwrap_or_default(),
        flags,
        argon2id_params: c.tpm2_argon2id_params,
    })
    .map_err(|e| log_error_errno!(e, "Failed to prepare TPM2 JSON token object"))?;
    cryptsetup_add_token_json(cd, &v)
        .map_err(|e| log_error_errno!(e, "Failed to add TPM2 JSON token to LUKS2 header"))?;

    log_info!("New TPM2 token enrolled as key slot {keyslot}.");
    Ok((keyslot, slot_to_wipe))
}
