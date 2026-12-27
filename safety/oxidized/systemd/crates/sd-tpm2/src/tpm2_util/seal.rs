//! Sealed objects: secrets that a TPM releases if a policy is satisfied. They are created by the TPM, or calculated
//! from the public part of one of its keys.

use sd_basic::memory_util::Erased;
use sd_basic::random_util::{crypto_random_bytes, crypto_random_bytes_allocate_iovec};
use sd_basic::time::{format_timespan, now};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_warning};
use sd_shared::crypto_util::openssl_cipher;
use sd_varlink::json::Value;

use super::pkey::TPM2_RSA_DEFAULT_EXPONENT;
use super::policy::{SealingPolicy, tpm2_build_sealing_policy};
use super::*;
use crate::log_debug_synthetic;
use crate::tss::esys::Tr;
use crate::tss::hash::{hash, hmac, kdfa, kdfe};
use crate::tss::mu::{Marshal, Reader, marshal_2b, put_2b, put_u32, unmarshal_2b};
use crate::tss::*;

/// Our own format for a sealed object: the private part, the public part, and the seed if the TPM did not create the
/// object itself.
pub fn tpm2_marshal_blob(public: &TpmtPublic, private: &[u8], seed: &[u8]) -> Vec<u8> {
    let mut blob = Vec::new();
    put_2b(&mut blob, private);
    blob.extend(marshal_2b(public));
    if !seed.is_empty() {
        put_2b(&mut blob, seed);
    }
    blob
}

/// The seed is empty if there is none.
pub fn tpm2_unmarshal_blob(
    blob: &[u8],
) -> Result<(TpmtPublic, Tpm2bPrivate, Tpm2bEncryptedSecret)> {
    let mut r = Reader::new(blob);
    let private = r.tpm2b(TPM2B_PRIVATE_MAX).map_err(|rc| {
        log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to unmarshal private key: {rc}"
        )
    })?;
    let public = unmarshal_2b(&mut r).map_err(|rc| {
        log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to unmarshal public key: {rc}"
        )
    })?;
    let seed = if r.is_empty() {
        Vec::new()
    } else {
        r.tpm2b(TPM2B_ENCRYPTED_SECRET_MAX).map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to unmarshal encrypted seed: {rc}"
            )
        })?
    };
    Ok((public, private, seed))
}

/// What `tpm2_serialize()` returns for a key with this handle, name and public area.
pub fn tpm2_calculate_serialize(
    handle: TPM2_HANDLE,
    name: &[u8],
    public: &TpmtPublic,
) -> Result<Vec<u8>> {
    const IESYSC_KEY_RSRC: u32 = 1;
    let mut serialized = Vec::new();
    put_u32(&mut serialized, handle);
    put_2b(&mut serialized, name);
    put_u32(&mut serialized, IESYSC_KEY_RSRC);
    serialized.extend(marshal_2b(public));
    Ok(serialized)
}

/// The result can be deserialized after a reboot too, if the handle is persistent and the TPM the same.
pub fn tpm2_serialize(_c: &Tpm2Context, handle: &Tpm2Handle) -> Result<Vec<u8>> {
    handle
        .tr()
        .serialize()
        .map_err(|rc| log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to serialize: {rc}"))
}

/// `None` if there is nothing to deserialize.
pub fn tpm2_deserialize(c: &Tpm2Context, serialized: &[u8]) -> Result<Option<Tpm2Handle>> {
    if serialized.is_empty() {
        return Ok(None);
    }
    // The object was in the TPM before, so it is not ours to flush.
    Tr::deserialize(serialized)
        .map(|tr| Some(Tpm2Handle::new(c, tr, false)))
        .map_err(|rc| log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to deserialize: {rc}"))
}

fn tpm2_calculate_seal_public(
    parent: &TpmtPublic,
    attributes: Option<TPMA_OBJECT>,
    policy: Option<&[u8]>,
    seed: &[u8],
    secret: &[u8],
) -> Result<TpmtPublic> {
    log_debug!("Calculating public part of sealed object.");
    let unique = hash(parent.name_alg, &[seed, secret]).ok_or(Errno::EOPNOTSUPP)?;
    Ok(TpmtPublic {
        name_alg: parent.name_alg,
        object_attributes: attributes.unwrap_or(0),
        auth_policy: policy.map_or_else(|| vec![0; unique.len()], <[u8]>::to_vec),
        parameters: TpmuPublicParms::KeyedHash {
            scheme: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::KeyedHash(unique),
    })
}

fn parent_symmetric(parent: &TpmtPublic) -> Result<&TpmtSymDef> {
    match &parent.parameters {
        TpmuPublicParms::Rsa { symmetric, .. } | TpmuPublicParms::Ecc { symmetric, .. } => {
            Ok(symmetric)
        }
        _ => Err(Errno::EOPNOTSUPP),
    }
}

fn tpm2_calculate_seal_private(
    parent: &TpmtPublic,
    name: &[u8],
    pin: Option<&str>,
    seed: &[u8],
    secret: &[u8],
) -> Result<Tpm2bPrivate> {
    log_debug!("Calculating private part of sealed object.");
    let alg = parent.name_alg;
    let symmetric = parent_symmetric(parent)?;
    let bits = usize::from(symmetric.key_bits);
    let storage_key =
        Erased::from(kdfa(alg, seed, "STORAGE", name, &[], bits).ok_or(Errno::EOPNOTSUPP)?);
    let bits_integrity = tpm2_hash_alg_to_size(alg).map_err(|_e| Errno::EOPNOTSUPP)? * 8;
    let integrity_key = Erased::from(
        kdfa(alg, seed, "INTEGRITY", &[], &[], bits_integrity).ok_or(Errno::EOPNOTSUPP)?,
    );

    let sensitive = TpmtSensitive {
        sensitive_type: TPM2_ALG_KEYEDHASH,
        auth_value: pin
            .map(|pin| tpm2_auth_value_from_pin(alg, pin))
            .transpose()?
            .unwrap_or_default(),
        seed_value: seed.to_vec(),
        sensitive: secret.to_vec(),
    };
    let marshalled_sensitive = Erased::from(marshal_2b(&sensitive));
    drop(
        [
            sensitive.auth_value,
            sensitive.seed_value,
            sensitive.sensitive,
        ]
        .map(Erased::from),
    );

    let sym_alg = tpm2_sym_alg_to_string(symmetric.algorithm).ok_or(Errno::EOPNOTSUPP)?;
    let sym_mode = tpm2_sym_mode_to_string(symmetric.mode).ok_or(Errno::EOPNOTSUPP)?;
    let encrypted_sensitive = openssl_cipher(
        sym_alg,
        bits,
        sym_mode,
        &storage_key,
        &[],
        &marshalled_sensitive,
    )?;

    let outer_hmac =
        hmac(alg, &integrity_key, &[&encrypted_sensitive, name]).ok_or(Errno::EOPNOTSUPP)?;
    let mut private = Vec::new();
    put_2b(&mut private, &outer_hmac);
    private.extend(encrypted_sensitive);
    Ok(private)
}

fn tpm2_calculate_seal_rsa_seed(parent: &TpmtPublic) -> Result<(Erased, Tpm2bEncryptedSecret)> {
    log_debug!("Calculating encrypted seed for RSA sealed object.");
    let parent_pkey = tpm2_tpm2b_public_to_openssl_pkey(parent)
        .map_err(|e| log_debug_errno!(e, "Could not convert TPM2B_PUBLIC to OpenSSL PKEY"))?;
    let size = tpm2_hash_alg_to_size(parent.name_alg).map_err(|_e| Errno::EOPNOTSUPP)?;
    let mut seed = Erased::from(vec![0; size]);
    crypto_random_bytes(&mut seed)
        .map_err(|e| log_debug_errno!(e, "Failed to generate random seed"))?;
    let hash_alg_name = tpm2_hash_alg_to_string(parent.name_alg).ok_or(Errno::EOPNOTSUPP)?;
    let encrypted = sd_shared::crypto_util::rsa_oaep_encrypt_bytes(
        &parent_pkey,
        hash_alg_name,
        Some("DUPLICATE"),
        &seed,
    )
    .map_err(|e| log_debug_errno!(e, "Could not RSA-OAEP encrypt random seed"))?;
    Ok((seed, encrypted))
}

fn tpm2_calculate_seal_ecc_seed(
    parent: &TpmtPublic,
    curve_id: TPM2_ECC_CURVE,
    parent_point: &TpmsEccPoint,
) -> Result<(Erased, Tpm2bEncryptedSecret)> {
    log_debug!("Calculating encrypted seed for ECC sealed object.");
    let (point, shared_secret) = crate::crypto_util::ecc_ecdh_ephemeral(curve_id, parent_point)
        .map_err(|e| log_debug_errno!(e, "Could not generate ECC shared secret"))?;
    let bits = tpm2_hash_alg_to_size(parent.name_alg).map_err(|_e| Errno::EOPNOTSUPP)? * 8;
    let seed = kdfe(
        parent.name_alg,
        &shared_secret,
        "DUPLICATE",
        &point.x,
        &parent_point.x,
        bits,
    )
    .ok_or(Errno::EOPNOTSUPP)?;
    Ok((Erased::from(seed), point.to_bytes()))
}

fn tpm2_calculate_seal_seed(parent: &TpmtPublic) -> Result<(Erased, Tpm2bEncryptedSecret)> {
    log_debug!("Calculating encrypted seed for sealed object.");
    match (&parent.parameters, &parent.unique) {
        (TpmuPublicParms::Rsa { .. }, _) => tpm2_calculate_seal_rsa_seed(parent),
        (TpmuPublicParms::Ecc { curve_id, .. }, TpmuPublicId::Ecc(point)) => {
            tpm2_calculate_seal_ecc_seed(parent, *curve_id, point)
        }
        _ => {
            return Err(log_debug_synthetic!(
                Errno::EOPNOTSUPP,
                "Unsupported parent key type 0x{:x}",
                parent.type_()
            ));
        }
    }
    .map_err(|e| log_debug_errno!(e, "Could not calculate encrypted seed"))
}

/// Seals without a TPM, for the one whose key `parent_public` is. `parent_handle` is the handle it has there, 0 for the
/// SRK. Returns the secret (a random one if none is given), the sealed object, and the serialized parent.
pub fn tpm2_calculate_seal(
    parent_handle: TPM2_HANDLE,
    parent_public: &TpmtPublic,
    attributes: Option<TPMA_OBJECT>,
    secret: Option<&[u8]>,
    policy: Option<&[u8]>,
    pin: Option<&str>,
) -> Result<(Erased, Vec<u8>, Vec<u8>)> {
    log_debug!("Calculating sealed object.");
    let parent_handle = if parent_handle == 0 {
        TPM2_SRK_HANDLE
    } else {
        parent_handle
    };
    match (parent_handle >> 24) as u8 {
        TPM2_HT_PERSISTENT | TPM2_HT_NV_INDEX => {}
        TPM2_HT_TRANSIENT => {
            log_warning!("Handle is transient, sealed secret may not be recoverable.")
        }
        _ => {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "Handle 0x{parent_handle:x} not persistent, transient, or NV."
            ));
        }
    }

    let secret = match secret {
        Some(s) => s.to_vec(),
        None => crypto_random_bytes_allocate_iovec(TPM2_SHA256_DIGEST_SIZE)
            .map_err(|e| log_debug_errno!(e, "Failed to generate secret key"))?,
    };
    let secret = Erased::from(secret);
    if secret.len() > TPM2_MAX_SEALED_DATA {
        return Err(log_debug_synthetic!(
            Errno::EOVERFLOW,
            "Secret size {} too large, limit is {TPM2_MAX_SEALED_DATA} bytes.",
            secret.len()
        ));
    }

    let (random_seed, seed) = tpm2_calculate_seal_seed(parent_public)?;
    let public =
        tpm2_calculate_seal_public(parent_public, attributes, policy, &random_seed, &secret)?;
    let name = tpm2_calculate_pubkey_name(&public)?;
    let private = tpm2_calculate_seal_private(parent_public, &name, pin, &random_seed, &secret)?;
    let blob = tpm2_marshal_blob(&public, &private, &seed);
    let parent_name = tpm2_calculate_pubkey_name(parent_public)?;
    let serialized_parent = tpm2_calculate_serialize(parent_handle, &parent_name, parent_public)?;
    Ok((secret, blob, serialized_parent))
}

/// What `tpm2_seal()` returns: `srk` is the serialized key it was sealed with, empty from `tpm2_seal_legacy()`.
#[derive(Clone, Debug, Default)]
pub struct Tpm2Sealed {
    pub secret: Erased,
    pub blobs: Vec<Vec<u8>>,
    pub primary_alg: u16,
    pub srk: Vec<u8>,
}

/// Seals a random secret, with one object of 32 bytes for each of the policies. `seal_key_handle` is a transient or
/// persistent key, 0 for the SRK, which is created if need be.
pub fn tpm2_seal(
    c: &Tpm2Context,
    seal_key_handle: TPM2_HANDLE,
    policy_hash: &[Tpm2bDigest],
    pin: Option<&str>,
) -> Result<Tpm2Sealed> {
    seal(c, Some(seal_key_handle), policy_hash, pin)
}

/// Seals with a primary key which `tpm2_unseal()` creates again from its algorithm alone, as credentials do it. This
/// is `tpm2_seal()` without `ret_srk` in C.
pub fn tpm2_seal_legacy(
    c: &Tpm2Context,
    policy_hash: &[Tpm2bDigest],
    pin: Option<&str>,
) -> Result<Tpm2Sealed> {
    seal(c, None, policy_hash, pin)
}

fn legacy_primary(c: &Tpm2Context) -> Result<(u16, Tpm2Handle)> {
    let mut primary_alg = TPM2_ALG_ECC;
    let mut template = tpm2_get_legacy_template(primary_alg)
        .map_err(|e| log_debug_errno!(e, "Could not get legacy ECC template"))?;
    if !tpm2_supports_tpmt_public(c, &template) {
        primary_alg = TPM2_ALG_RSA;
        template = tpm2_get_legacy_template(primary_alg)
            .map_err(|e| log_debug_errno!(e, "Could not get legacy RSA template"))?;
        if !tpm2_supports_tpmt_public(c, &template) {
            return Err(log_debug_synthetic!(
                Errno::EOPNOTSUPP,
                "TPM does not support either ECC or RSA legacy template."
            ));
        }
    }
    let (_, handle) = tpm2_create_primary(c, None, TPM2_RH_OWNER, &template, None)?;
    Ok((primary_alg, handle))
}

fn seal_key(c: &Tpm2Context, seal_key_handle: TPM2_HANDLE) -> Result<Tpm2Object> {
    if matches!(seal_key_handle, 0 | TPM2_SRK_HANDLE) {
        return tpm2_get_or_create_srk(c, None).map(|(_, srk)| srk);
    }
    if !matches!(
        (seal_key_handle >> 24) as u8,
        TPM2_HT_TRANSIENT | TPM2_HT_PERSISTENT
    ) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Seal key handle 0x{seal_key_handle:x} is neither transient nor persistent."
        ));
    }
    // Nothing but the SRK is created automatically.
    tpm2_object_index_to_handle(c, seal_key_handle, None)?.ok_or_else(|| {
        log_debug_synthetic!(
            Errno::ENOENT,
            "No handle found at index 0x{seal_key_handle:x}"
        )
    })
}

const FIXED: TPMA_OBJECT = TPMA_OBJECT_FIXEDTPM | TPMA_OBJECT_FIXEDPARENT;

fn seal(
    c: &Tpm2Context,
    seal_key_handle: Option<TPM2_HANDLE>,
    policy_hash: &[Tpm2bDigest],
    pin: Option<&str>,
) -> Result<Tpm2Sealed> {
    let start = now(libc::CLOCK_MONOTONIC);

    // A PIN has low entropy, so the lockout has to protect it. A PCR policy gains nothing from that.
    let mut attributes = FIXED | if pin.is_some() { 0 } else { TPMA_OBJECT_NODA };
    let user_auth = pin
        .map(|pin| tpm2_auth_value_from_pin(TPM2_ALG_SHA256, pin))
        .transpose()?;
    let user_auth = Erased::from(user_auth.unwrap_or_default());

    let _ = tpm2_credit_random(c);

    let (primary_alg, primary_handle) = match seal_key_handle {
        Some(h) => {
            let key = seal_key(c, h)?;
            attributes = (attributes & !FIXED) | (key.public.object_attributes & FIXED);
            (key.public.type_(), key.handle)
        }
        None => legacy_primary(c)?,
    };

    let encryption_session = tpm2_make_encryption_session(c, Some(&primary_handle), None)?;

    log_debug!("Generating secret key data.");
    const SHARD_SIZE: usize = TPM2_SHA256_DIGEST_SIZE;
    let n_shards = policy_hash.len().max(1);
    let secret = crypto_random_bytes_allocate_iovec(SHARD_SIZE * n_shards)
        .map(Erased::from)
        .map_err(|e| log_debug_errno!(e, "Failed to generate secret key"))?;

    let mut blobs = Vec::new();
    for (shard, data) in secret.as_chunks::<SHARD_SIZE>().0.iter().enumerate() {
        // An object with a keyed hash scheme is what every TPM can use to store a small blob.
        let template = TpmtPublic {
            name_alg: TPM2_ALG_SHA256,
            object_attributes: attributes,
            auth_policy: policy_hash
                .get(shard)
                .cloned()
                .unwrap_or_else(|| vec![0; TPM2_SHA256_DIGEST_SIZE]),
            parameters: TpmuPublicParms::KeyedHash {
                scheme: TpmtScheme::NULL,
            },
            unique: TpmuPublicId::KeyedHash(vec![0; TPM2_SHA256_DIGEST_SIZE]),
        };
        let sensitive = TpmsSensitiveCreate {
            user_auth: user_auth.to_vec(),
            data: data.to_vec(),
        };

        log_debug!("Creating HMAC key on TPM for shard {shard}.");
        let created = tpm2_create(
            c,
            &primary_handle,
            Some(&encryption_session),
            &template,
            Some(&sensitive),
        );
        drop([sensitive.user_auth, sensitive.data].map(Erased::from));
        let (public, private) = created?;

        log_debug!("Marshalling private and public part of HMAC key for shard {shard}.");
        blobs.push(tpm2_marshal_blob(&public, &private, &[]));
    }
    log_debug!(
        "Completed TPM2 key sealing in {}.",
        format_timespan(now(libc::CLOCK_MONOTONIC) - start, 1)
    );

    let srk = if seal_key_handle.is_some() {
        tpm2_serialize(c, &primary_handle)?
    } else {
        Vec::new()
    };
    Ok(Tpm2Sealed {
        secret,
        blobs,
        primary_alg,
        srk,
    })
}

/// `pcr_bank` 0xffff is a header of an old version that did not say which one it is. `srk` is empty for what
/// `tpm2_seal_legacy()` sealed, and `known_policy_hash` if it is not known.
#[derive(Clone, Copy, Default)]
pub struct Tpm2UnsealParameters<'a> {
    pub hash_pcr_mask: u32,
    pub pcr_bank: u16,
    pub pubkey: &'a [u8],
    pub pubkey_policy_ref: Option<&'a str>,
    pub pubkey_pcr_mask: u32,
    pub signature: Option<&'a Value>,
    pub pin: Option<&'a str>,
    pub pcrlock_policy: Option<&'a Tpm2PCRLockPolicy>,
    pub primary_alg: u16,
    pub blobs: &'a [Vec<u8>],
    pub known_policy_hash: &'a [Vec<u8>],
    pub srk: &'a [u8],
}

const RETRY_UNSEAL_MAX: u32 = 30;

enum Attempt {
    Unsealed(Erased),
    PcrChanged,
    /// The policy may have been calculated with the exponent written as 0 (upstream's issue 30546).
    RetryWithDefaultExponent,
}

/// Errors:
/// - `EREMOTE`: the blob is of another TPM
/// - `EADDRNOTAVAIL`: the NV index of the policy is missing, unwritten or unusable
/// - `ENOSTR`: the signature has no entry for the current PCR policy
/// - `EDEADLK`: not authorized to create the primary key
/// - `ENOLCK`: the TPM is in dictionary lockout mode
/// - `EREMCHG`: the policy is not the one that the NV index has
/// - `ENOANO`: no branch of a PolicyOR matches
/// - `EUCLEAN`: a PCR kept being extended while we were unsealing, which says nothing about the policy
/// - `EPERM`: the stored policy does not match the state of the TPM
/// - `EILSEQ`: wrong PIN
/// - `ENOTRECOVERABLE`: anything else from the TPM
///
/// # Panics
/// Without a blob, and if there is a policy reference but no public key.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertions"
)]
pub fn tpm2_unseal(c: &Tpm2Context, p: &Tpm2UnsealParameters<'_>) -> Result<Erased> {
    assert!(!p.blobs.is_empty(), "nothing to unseal");
    assert!(
        p.pubkey_policy_ref.is_none() || !p.pubkey.is_empty(),
        "a policy reference without a public key"
    );

    let start = now(libc::CLOCK_MONOTONIC);
    let n_shards = if p.pcrlock_policy.is_some() && !p.pubkey.is_empty() {
        2
    } else {
        1
    };
    if p.blobs.len() != n_shards {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Number of provided key blobs ({}) does not match policy requirements ({n_shards}).",
            p.blobs.len()
        ));
    }
    if !p.known_policy_hash.is_empty() && p.known_policy_hash.len() != n_shards {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Number of provided known policy hashes ({}) does not match policy requirements ({n_shards} or 0).",
            p.known_policy_hash.len()
        ));
    }

    let mut p = *p;
    if p.pcr_bank == u16::MAX {
        p.pcr_bank = tpm2_get_best_pcr_bank_legacy(c, p.hash_pcr_mask | p.pubkey_pcr_mask)?;
    }

    let primary_handle = match tpm2_deserialize(c, p.srk)? {
        Some(h) => h,
        None => {
            // Before version 250 there was only ECC.
            let alg = if p.primary_alg == 0 {
                TPM2_ALG_ECC
            } else {
                p.primary_alg
            };
            let template = tpm2_get_legacy_template(alg)
                .map_err(|e| log_debug_errno!(e, "Could not get legacy template"))?;
            tpm2_create_primary(c, None, TPM2_RH_OWNER, &template, None)?.1
        }
    };

    let mut public = None;
    let mut fp = Vec::new();
    if !p.pubkey.is_empty() {
        let k = tpm2_tpm2b_public_from_pem(p.pubkey)
            .map_err(|e| log_debug_errno!(e, "Could not create TPMT_PUBLIC"))?;
        fp = tpm2_tpm2b_public_to_fingerprint(&k)
            .map_err(|e| log_debug_errno!(e, "Could not get key fingerprint"))?;
        public = Some(k);
    }

    let mut tries_left = RETRY_UNSEAL_MAX;
    let secret = loop {
        match unseal_shards(c, &p, &primary_handle, public.as_ref(), &fp, tries_left)? {
            Attempt::Unsealed(secret) => break secret,
            Attempt::PcrChanged => {}
            Attempt::RetryWithDefaultExponent => {
                log_debug!("Policy hash mismatch, retrying with RSA pubkey exponent set to 0.");
                if let Some(TpmuPublicParms::Rsa { exponent, .. }) =
                    public.as_mut().map(|k| &mut k.parameters)
                {
                    *exponent = 0;
                }
            }
        }
        tries_left = tries_left.saturating_sub(1);
    };
    log_debug!(
        "Completed TPM2 key unsealing in {}.",
        format_timespan(now(libc::CLOCK_MONOTONIC) - start, 1)
    );
    Ok(secret)
}

fn unseal_shards(
    c: &Tpm2Context,
    p: &Tpm2UnsealParameters<'_>,
    primary_handle: &Tpm2Handle,
    pubkey: Option<&TpmtPublic>,
    fp: &[u8],
    tries_left: u32,
) -> Result<Attempt> {
    let pcr_changed = |doing: &str| {
        if tries_left == 0 {
            return Err(log_debug_synthetic!(
                Errno::EUCLEAN,
                "PCR values kept changing while {doing}, giving up after {} unsealing attempts.",
                RETRY_UNSEAL_MAX + 1
            ));
        }
        log_debug!(
            "A PCR value changed during the TPM2 policy session, restarting HMAC key unsealing ({tries_left} tries left)."
        );
        Ok(Attempt::PcrChanged)
    };

    let mut secret = Erased::default();
    for (shard, blob) in p.blobs.iter().enumerate() {
        let (public, mut private, seed) = tpm2_unmarshal_blob(blob)
            .map_err(|e| log_debug_errno!(e, "Could not extract parts from blob"))?;
        if !seed.is_empty() {
            // Not created by the TPM, so it has to be imported first.
            private = tpm2_import(
                c,
                primary_handle,
                None,
                &public,
                &private,
                &seed,
                &[],
                &TpmtSymDef::NULL,
            )?;
        }

        log_debug!("Loading HMAC key into TPM for shard {shard}.");
        let hmac_key = tpm2_load(c, primary_handle, None, &public, &private)?;

        // The session is bound to the object and its PIN, so that nobody on the bus can pretend to be the TPM: with
        // the SRK its name is verified, without it only the PIN protects from that.
        tpm2_set_auth(c, &hmac_key, p.pin)?;
        let encryption_session =
            tpm2_make_encryption_session(c, Some(primary_handle), Some(&hmac_key))?;
        let policy_session =
            tpm2_make_policy_session(c, Some(primary_handle), Some(&encryption_session))?;

        // With both a public key and pcrlock the first shard is for the key, the second for pcrlock.
        let first = shard == 0;
        let policy = SealingPolicy {
            hash_pcr_mask: p.hash_pcr_mask,
            pcr_bank: p.pcr_bank,
            public: pubkey.filter(|_| first),
            pubkey_policy_ref: p.pubkey_policy_ref.filter(|_| first),
            fp,
            pubkey_pcr_mask: if first { p.pubkey_pcr_mask } else { 0 },
            signature_json: p.signature,
            use_pin: p.pin.is_some(),
            pcrlock_policy: p.pcrlock_policy.filter(|_| !first || pubkey.is_none()),
        };
        let policy_digest = match tpm2_build_sealing_policy(c, &policy_session, &policy) {
            Err(Errno::EUCLEAN) => return pcr_changed("building the TPM2 policy"),
            r => r?,
        };

        // If it cannot work there is no need to ask the TPM, which might count it as an attack.
        if p.known_policy_hash
            .get(shard)
            .is_some_and(|known| *known != policy_digest)
        {
            let default_exponent = pubkey.is_some_and(|k| {
                matches!(
                    k.parameters,
                    TpmuPublicParms::Rsa {
                        exponent: TPM2_RSA_DEFAULT_EXPONENT,
                        ..
                    }
                )
            });
            if first && default_exponent {
                return Ok(Attempt::RetryWithDefaultExponent);
            }
            return Err(log_debug_synthetic!(
                Errno::EPERM,
                "Current policy digest does not match stored policy digest, cancelling TPM2 authentication attempt."
            ));
        }

        log_debug!("Unsealing HMAC key for shard {shard}.");
        let sessions = [
            Some(policy_session.tr()),
            Some(encryption_session.tr()),
            None,
        ];
        let unsealed = match c.esys().unseal(hmac_key.tr(), sessions) {
            Err(Tss2Rc(TPM2_RC_PCR_CHANGED)) => return pcr_changed("unsealing"),
            r => r.map_err(|rc| {
                log_debug_synthetic!(
                    Errno::ENOTRECOVERABLE,
                    "Failed to unseal HMAC key in TPM: {rc}"
                )
            })?,
        };
        secret = Erased::from([&*secret, &*unsealed].concat());
    }
    Ok(Attempt::Unsealed(secret))
}

/// The state of the PCRs is not what the policy wants.
pub fn errno_is_tpm2_unseal_bad_pcr(e: Errno) -> bool {
    matches!(e, Errno::EREMCHG | Errno::ENOANO | Errno::EPERM)
}

/// What has been sealed is for another state, key or TPM, but something else may still be for this one.
pub fn errno_is_tpm2_token_mismatch(e: Errno) -> bool {
    errno_is_tpm2_unseal_bad_pcr(e)
        || matches!(e, Errno::ENOSTR | Errno::EREMOTE | Errno::EADDRNOTAVAIL)
}

#[cfg(test)]
#[path = "../tests/seal.rs"]
mod tests;
