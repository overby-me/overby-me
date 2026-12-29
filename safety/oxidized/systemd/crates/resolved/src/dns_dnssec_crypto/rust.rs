//! The same functions made of crates in pure Rust, see docs/ARCHITECTURE.md, "Cryptography".

use std::ffi::CStr;

use sd_basic::{Errno, Result, log_debug};
use sd_crypto::ec::{Curve, EcPublicKey};
use sd_crypto::eddsa::{EdCurve, EdPublicKey};
use sd_crypto::rsa::RsaPublicKey;

use super::Digest;

/// There is nothing to load.
pub fn dlopen_libcrypto() -> Result {
    Ok(())
}

impl From<Digest> for sd_crypto::digest::Digest {
    fn from(d: Digest) -> Self {
        match d {
            Digest::Sha1 => Self::Sha1,
            Digest::Sha256 => Self::Sha256,
            Digest::Sha384 => Self::Sha384,
            Digest::Sha512 => Self::Sha512,
        }
    }
}

/// The digest of all of `data`, one after the other
pub fn digest(algorithm: Digest, data: &[&[u8]]) -> Result<Vec<u8>> {
    Ok(sd_crypto::digest::Digest::from(algorithm).digest(data))
}

/// Whether the signature is valid. The numbers have the highest byte first. `EINVAL` if the signature has not the size of the key.
pub fn dnssec_rsa_verify_raw(
    hash_algorithm: Digest,
    signature: &[u8],
    hash: &[u8],
    exponent: &[u8],
    modulus: &[u8],
) -> Result<bool> {
    let size = modulus.len() - modulus.iter().take_while(|b| **b == 0).count();
    if signature.len() != size {
        return Err(Errno::EINVAL);
    }
    // What can be no key has made no signature.
    Ok(RsaPublicKey::from_n_e(modulus, exponent)
        .is_ok_and(|k| k.verify(hash_algorithm.into(), hash, signature)))
}

/// Whether the signature is valid. `curve` is the name that OpenSSL has for it, and `key` an uncompressed point of it:
/// `ENOTRECOVERABLE` if it is none.
pub fn dnssec_ecdsa_verify_raw(
    _hash_algorithm: Digest,
    curve: &CStr,
    signature_r: &[u8],
    signature_s: &[u8],
    hash: &[u8],
    key: &[u8],
) -> Result<bool> {
    let curve = match curve.to_bytes() {
        b"prime256v1" => Curve::P256,
        b"secp384r1" => Curve::P384,
        _ => {
            log_debug!("There is no such curve for DNSSEC: {curve:?}");
            return Err(Errno::ENOTRECOVERABLE);
        }
    };
    Ok(EcPublicKey::from_point(curve, key)?.verify_r_s(hash, signature_r, signature_s))
}

/// Whether the Ed25519 signature of `data` itself is valid.
pub fn dnssec_eddsa_verify_raw(signature: &[u8], data: &[u8], key: &[u8]) -> Result<bool> {
    let key =
        EdPublicKey::from_bytes(EdCurve::Ed25519, key).map_err(|_e| Errno::ENOTRECOVERABLE)?;
    Ok(key.verify(data, signature))
}

#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    reason = "the other way has to pass the same tests"
)]
#[path = "../tests/dns_dnssec_crypto.rs"]
pub mod tests;
