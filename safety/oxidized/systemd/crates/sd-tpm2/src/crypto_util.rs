//! The asymmetric cryptography that sessions and sealing need, with the key types of a TPM.

use std::ffi::CStr;

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sd_shared::crypto_util::{
    ecc_ecdh, ecc_pkey_from_curve_x_y, ecc_pkey_new, ecc_pkey_to_curve_x_y, rsa_oaep_encrypt_bytes,
    rsa_pkey_from_n_e,
};

use crate::tpm2_util::{tpm2_ecc_curve_to_openssl_curve_id, tpm2_hash_alg_to_string};
use crate::tss::*;

/// An ephemeral key for the curve of `peer`: its public point, and the x coordinate of the shared point.
pub fn ecc_ecdh_ephemeral(
    curve_id: TPM2_ECC_CURVE,
    peer: &TpmsEccPoint,
) -> Result<(TpmsEccPoint, Erased)> {
    let nid = tpm2_ecc_curve_to_openssl_curve_id(curve_id)?;
    let peer = ecc_pkey_from_curve_x_y(nid, &peer.x, &peer.y)?;
    let ephemeral = ecc_pkey_new(nid)?;
    let z = ecc_ecdh(&ephemeral, &peer)?;
    let (_, x, y) = ecc_pkey_to_curve_x_y(&ephemeral)?;
    Ok((TpmsEccPoint { x, y }, z))
}

/// `label` includes the NUL at its end that the TPM specification wants.
pub fn rsa_oaep_encrypt(
    n: &[u8],
    e: u32,
    hash: TPM2_ALG_ID,
    label: &[u8],
    data: &[u8],
) -> Result<Vec<u8>> {
    let label = CStr::from_bytes_with_nul(label)
        .ok()
        .and_then(|l| l.to_str().ok())
        .ok_or(Errno::EINVAL)?;
    let pkey = rsa_pkey_from_n_e(n, &e.to_be_bytes())?;
    let digest = tpm2_hash_alg_to_string(hash).ok_or(Errno::EOPNOTSUPP)?;
    rsa_oaep_encrypt_bytes(&pkey, digest, Some(label), data)
}
