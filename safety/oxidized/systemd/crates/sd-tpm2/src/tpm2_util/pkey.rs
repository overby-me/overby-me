//! Public keys, as the TPM and as OpenSSL represents them.

use sd_basic::fileio::read_full_file;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_full_errno_field};
use sd_shared::crypto_util::*;
use sd_shared::log_error_synthetic;

use crate::log_debug_synthetic;
use crate::tss::mu::{Reader, unmarshal_2b};
use crate::tss::*;

const NID_X9_62_PRIME192V1: i32 = 409;
const NID_SECP224R1: i32 = 713;

const TPM2_OPENSSL_ECC_CURVE_TABLE: [(TPM2_ECC_CURVE, i32); 6] = [
    (TPM2_ECC_NIST_P192, NID_X9_62_PRIME192V1),
    (TPM2_ECC_NIST_P224, NID_SECP224R1),
    (TPM2_ECC_NIST_P256, NID_X9_62_PRIME256V1),
    (TPM2_ECC_NIST_P384, NID_SECP384R1),
    (TPM2_ECC_NIST_P521, NID_SECP521R1),
    (TPM2_ECC_SM2_P256, NID_SM2),
];

fn tpm2_ecc_curve_from_openssl_curve_id(id: i32) -> Result<TPM2_ECC_CURVE> {
    TPM2_OPENSSL_ECC_CURVE_TABLE
        .iter()
        .find_map(|(tpm2, openssl)| (*openssl == id).then_some(*tpm2))
        .ok_or_else(|| {
            log_debug_synthetic!(
                Errno::EOPNOTSUPP,
                "OpenSSL ECC curve id {id} not supported."
            )
        })
}

pub(crate) fn tpm2_ecc_curve_to_openssl_curve_id(id: TPM2_ECC_CURVE) -> Result<i32> {
    TPM2_OPENSSL_ECC_CURVE_TABLE
        .iter()
        .find_map(|(tpm2, openssl)| (*tpm2 == id).then_some(*openssl))
        .ok_or_else(|| {
            log_debug_synthetic!(Errno::EOPNOTSUPP, "TPM2 ECC curve {id} not supported.")
        })
}

pub(super) const TPM2_RSA_DEFAULT_EXPONENT: u32 = 0x10001;

pub fn tpm2_tpm2b_public_to_openssl_pkey(public: &TpmtPublic) -> Result<Pkey> {
    match (&public.parameters, &public.unique) {
        (TpmuPublicParms::Ecc { curve_id, .. }, TpmuPublicId::Ecc(point)) => {
            ecc_pkey_from_curve_x_y(
                tpm2_ecc_curve_to_openssl_curve_id(*curve_id)?,
                &point.x,
                &point.y,
            )
        }
        (TpmuPublicParms::Rsa { exponent, .. }, TpmuPublicId::Rsa(n)) => {
            let e = if *exponent == 0 {
                TPM2_RSA_DEFAULT_EXPONENT
            } else {
                *exponent
            };
            rsa_pkey_from_n_e(n, &e.to_be_bytes())
        }
        _ => Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM2 asymmetric algorithm 0x{:x} not supported.",
            public.type_()
        )),
    }
}

/// All fields are part of the name of the key, and that is part of the policies of what has been sealed. What this
/// returns for a key may therefore never change (upstream's issue 30546).
pub fn tpm2_tpm2b_public_from_openssl_pkey(pkey: &Pkey) -> Result<TpmtPublic> {
    let (symmetric, scheme) = (TpmtSymDef::NULL, TpmtScheme::NULL);
    let (parameters, unique) = match pkey.base_id() {
        EVP_PKEY_EC => {
            let (curve_id, x, y) = ecc_pkey_to_curve_x_y(pkey)
                .map_err(|e| log_debug_errno!(e, "Could not get ECC key curve/x/y"))?;
            let curve_id = tpm2_ecc_curve_from_openssl_curve_id(curve_id)?;
            for (name, v) in [("x", &x), ("y", &y)] {
                tpm2b_check_size(v.len(), TPM2B_ECC_PARAMETER_MAX, "TPM2B_ECC_PARAMETER").map_err(
                    |e| log_debug_errno!(e, "ECC key {name} size {} too large.", v.len()),
                )?;
            }
            (
                TpmuPublicParms::Ecc {
                    symmetric,
                    scheme,
                    curve_id,
                    kdf: TpmtScheme::NULL,
                },
                TpmuPublicId::Ecc(TpmsEccPoint { x, y }),
            )
        }
        EVP_PKEY_RSA => {
            let (n, e) = rsa_pkey_to_n_e(pkey)
                .map_err(|e| log_debug_errno!(e, "Could not get RSA key n/e"))?;
            tpm2b_check_size(n.len(), TPM2B_PUBLIC_KEY_RSA_MAX, "TPM2B_PUBLIC_KEY_RSA").map_err(
                |e| log_full_errno_field!(LOG_DEBUG, e, "RSA key n size {} too large.", n.len()),
            )?;
            if e.len() > size_of::<u32>() {
                return Err(log_debug_synthetic!(
                    Errno::EINVAL,
                    "RSA key e size {} too large.",
                    e.len()
                ));
            }
            // The default exponent can be written as 0 as well, but that would change the name.
            let exponent = e.iter().fold(0, |a, b| (a << 8) | u32::from(*b));
            let key_bits = (n.len() * 8) as u16;
            (
                TpmuPublicParms::Rsa {
                    symmetric,
                    scheme,
                    key_bits,
                    exponent,
                },
                TpmuPublicId::Rsa(n),
            )
        }
        id => {
            return Err(log_debug_synthetic!(
                Errno::EOPNOTSUPP,
                "EVP_PKEY type {id} not supported."
            ));
        }
    };
    Ok(TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: TPMA_OBJECT_DECRYPT
            | TPMA_OBJECT_SIGN_ENCRYPT
            | TPMA_OBJECT_USERWITHAUTH,
        auth_policy: Vec::new(),
        parameters,
        unique,
    })
}

/// Always with SHA256.
pub fn tpm2_tpm2b_public_to_fingerprint(public: &TpmtPublic) -> Result<Vec<u8>> {
    pubkey_fingerprint(&tpm2_tpm2b_public_to_openssl_pkey(public)?, "SHA256")
}

pub fn tpm2_tpm2b_public_from_pem(pem: &[u8]) -> Result<TpmtPublic> {
    tpm2_tpm2b_public_from_openssl_pkey(&openssl_pubkey_from_pem(pem)?)
}

/// A TPM2B_PUBLIC as `tpm2_readpublic` and `systemd-analyze srk` write it.
pub fn tpm2_load_public_key_file(path: &str) -> Result<TpmtPublic> {
    let data = read_full_file(path)
        .map_err(|e| log_error_errno!(e, "Failed to read device key from file '{path}'"))?;
    let mut r = Reader::new(&data);
    let public = unmarshal_2b(&mut r).map_err(|_rc| {
        log_error_synthetic!(Errno::EINVAL, "Could not unmarshal public key from file.")
    })?;
    if !r.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Found {} bytes of trailing garbage in public key file.",
            r.remaining().len()
        ));
    }
    Ok(public)
}

#[cfg(test)]
#[path = "../tests/pkey.rs"]
mod tests;
