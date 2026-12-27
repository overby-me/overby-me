//! What a TPM2 does for the credentials of `src/shared/creds-util.c`: sd-basic encrypts them, but cannot use this crate.
//! Programs that shall support credentials bound to a TPM2 call `install()` at the start.

use sd_basic::creds_util::{
    Tpm2Hook, Tpm2PublicKeyUse, Tpm2SealError, Tpm2SealRequest, Tpm2SealedKey, Tpm2UnsealRequest,
    install_tpm2_hook,
};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_shared::log_error_synthetic;

use crate::tpm2_util::*;
use crate::tss::*;

pub fn install() {
    install_tpm2_hook(Tpm2Hook {
        seal,
        unseal,
        load_pcr_signature: tpm2_load_pcr_signature,
    });
}

fn load_pubkey(r: &Tpm2SealRequest<'_>) -> Result<Vec<u8>> {
    if r.pubkey == Tpm2PublicKeyUse::No {
        return Ok(Vec::new());
    }
    match tpm2_load_pcr_public_key(r.pubkey_path) {
        Err(e @ Errno::ENOENT)
            if r.pubkey_path.is_none() && r.pubkey != Tpm2PublicKeyUse::Required =>
        {
            log_debug_errno!(e, "Failed to read TPM2 PCR public key, proceeding without");
            Ok(Vec::new())
        }
        k => k.map_err(|e| log_error_errno!(e, "Failed to read TPM PCR public key")),
    }
}

/// The TPM, the PCR bank, the policy, and the public key if there is one.
fn prepare(r: &Tpm2SealRequest<'_>) -> Result<(Tpm2Context, u16, Tpm2bDigest, Vec<u8>)> {
    let pubkey = load_pubkey(r)?;
    let pubkey_pcr_mask = if pubkey.is_empty() {
        0
    } else {
        r.pubkey_pcr_mask
    };

    let c = tpm2_context_new_or_warn(r.device)?;
    let pcr_bank = tpm2_get_best_pcr_bank(&c, r.hash_pcr_mask | pubkey_pcr_mask)
        .map_err(|e| log_error_errno!(e, "Could not find best pcr bank"))?;
    log_debug!(
        "Selected literal PCR mask: 0x{:x}, PK PCR mask: 0x{pubkey_pcr_mask:x}",
        r.hash_pcr_mask
    );

    let selection = tpm2_tpml_pcr_selection_from_mask(r.hash_pcr_mask, pcr_bank);
    let values = tpm2_pcr_read(&c, &selection)
        .map_err(|e| log_error_errno!(e, "Could not read PCR values"))?;
    let public = (!pubkey.is_empty())
        .then(|| tpm2_tpm2b_public_from_pem(&pubkey))
        .transpose()
        .map_err(|e| log_error_errno!(e, "Could not convert public key to TPM2B_PUBLIC"))?;

    let mut policy = vec![0; TPM2_SHA256_DIGEST_SIZE];
    tpm2_calculate_sealing_policy(&values, public.as_ref(), None, false, None, &mut policy)
        .map_err(|e| log_error_errno!(e, "Could not calculate sealing policy digest"))?;
    Ok((c, pcr_bank, policy, pubkey))
}

fn seal(r: &Tpm2SealRequest<'_>) -> std::result::Result<Tpm2SealedKey, Tpm2SealError> {
    let (c, pcr_bank, policy_hash, pubkey) = prepare(r).map_err(Tpm2SealError::Preparing)?;
    let policy = std::slice::from_ref(&policy_hash);
    let sealed = if r.pinned_srk {
        tpm2_seal(&c, 0, policy, None)
    } else {
        tpm2_seal_legacy(&c, policy, None)
    };
    let mut sealed = sealed.map_err(Tpm2SealError::Sealing)?;
    Ok(Tpm2SealedKey {
        blob: sealed.blobs.remove(0),
        key: sealed.secret,
        policy_hash,
        pcr_bank,
        primary_alg: sealed.primary_alg,
        pubkey,
        srk: sealed.srk,
    })
}

fn unseal(r: &Tpm2UnsealRequest<'_>) -> Result<Erased> {
    let c = tpm2_context_new(r.device)?;
    let parameters = Tpm2UnsealParameters {
        hash_pcr_mask: r.hash_pcr_mask,
        pcr_bank: r.pcr_bank,
        pubkey: r.pubkey,
        pubkey_pcr_mask: r.pubkey_pcr_mask,
        signature: r.signature,
        primary_alg: r.primary_alg,
        blobs: &[r.blob.to_vec()],
        known_policy_hash: &[r.policy_hash.to_vec()],
        srk: r.srk,
        ..Default::default()
    };
    tpm2_unseal(&c, &parameters).map_err(|e| match e {
        Errno::EREMOTE => log_error_synthetic!(
            e,
            "TPM key integrity check failed. Key most likely does not belong to this TPM."
        ),
        Errno::EADDRNOTAVAIL => log_error_synthetic!(
            e,
            "NV index referenced by key is missing, unwritten, or unusable, it could be for another system."
        ),
        Errno::EUCLEAN => log_error_synthetic!(
            e,
            "PCR values kept changing while unsealing the TPM2 secret, giving up. Something on this system extends a PCR continuously."
        ),
        e if errno_is_tpm2_unseal_bad_pcr(e) => log_error_errno!(
            e,
            "TPM policy does not match current system state. Either system has been tampered with or policy out-of-date"
        ),
        e => log_error_errno!(e, "Failed to unseal secret using TPM2"),
    })
}

#[cfg(test)]
#[path = "tests/creds_hook.rs"]
mod tests;
