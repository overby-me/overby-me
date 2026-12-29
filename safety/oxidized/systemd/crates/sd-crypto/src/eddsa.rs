//! Ed25519 and Ed448

use der::asn1::ObjectIdentifier;
use ed25519_dalek::{Signer, Verifier};
use getrandom::SysRng;
use getrandom::rand_core::TryRng;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdCurve {
    Ed25519,
    Ed448,
}

impl EdCurve {
    pub const fn oid(self) -> ObjectIdentifier {
        ObjectIdentifier::new_unwrap(match self {
            Self::Ed25519 => "1.3.101.112",
            Self::Ed448 => "1.3.101.113",
        })
    }

    /// Of a key, public or private
    pub fn key_size(self) -> usize {
        match self {
            Self::Ed25519 => 32,
            Self::Ed448 => 57,
        }
    }
}

/// These bytes need not be a point: then no signature is right, as with OpenSSL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdPublicKey {
    curve: EdCurve,
    bytes: Vec<u8>,
}

impl EdPublicKey {
    /// `EINVAL` if it has another size.
    pub fn from_bytes(curve: EdCurve, bytes: &[u8]) -> Result<Self> {
        if bytes.len() != curve.key_size() {
            return Err(Errno::EINVAL);
        }
        let bytes = bytes.to_vec();
        Ok(Self { curve, bytes })
    }

    pub fn curve(&self) -> EdCurve {
        self.curve
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether this is a signature of the data itself.
    pub fn verify(&self, data: &[u8], signature: &[u8]) -> bool {
        match self.curve {
            EdCurve::Ed25519 => {
                let Ok(bytes) = self.bytes[..].try_into() else {
                    return false;
                };
                ed25519_dalek::VerifyingKey::from_bytes(&bytes).is_ok_and(|key| {
                    ed25519_dalek::Signature::from_slice(signature)
                        .is_ok_and(|s| key.verify(data, &s).is_ok())
                })
            }
            EdCurve::Ed448 => {
                let Ok(bytes) = self.bytes[..].try_into() else {
                    return false;
                };
                // The last byte of a point only has the sign of x, and that of the number is 0 (RFC 8032, 5.2.2 and 5.2.6). The crate
                // ignores what else is there, and so would take a signature that somebody has changed.
                if self.bytes[56] & 0x7f != 0
                    || signature.len() != 114
                    || signature[56] & 0x7f != 0
                    || signature[113] != 0
                {
                    return false;
                }
                ed448_goldilocks::VerifyingKey::from_bytes(&bytes).is_ok_and(|key| {
                    ed448_goldilocks::Signature::from_slice(signature)
                        .is_ok_and(|s| key.verify_raw(&s, data).is_ok())
                })
            }
        }
    }
}

/// What RFC 8032 calls the private key: random bytes from which the numbers are made
#[derive(Clone)]
pub struct EdPrivateKey {
    curve: EdCurve,
    seed: Erased,
}

impl EdPrivateKey {
    pub fn generate(curve: EdCurve) -> Result<Self> {
        let mut seed = Erased::from(vec![0; curve.key_size()]);
        SysRng.try_fill_bytes(&mut seed).map_err(|e| {
            log_debug!("Failed to generate a key: {e}");
            Errno::ENOTRECOVERABLE
        })?;
        Ok(Self { curve, seed })
    }

    /// `EINVAL` if it has another size.
    pub fn from_seed(curve: EdCurve, seed: &[u8]) -> Result<Self> {
        if seed.len() != curve.key_size() {
            return Err(Errno::EINVAL);
        }
        let seed = Erased::from(seed.to_vec());
        Ok(Self { curve, seed })
    }

    pub fn curve(&self) -> EdCurve {
        self.curve
    }

    pub fn seed(&self) -> &[u8] {
        &self.seed
    }

    fn ed25519(&self) -> Result<ed25519_dalek::SigningKey> {
        self.seed[..].try_into().map_err(|e| {
            log_debug!("This is no key for Ed25519: {e}");
            Errno::EINVAL
        })
    }

    fn ed448(&self) -> Result<ed448_goldilocks::SigningKey> {
        self.seed[..].try_into().map_err(|e| {
            log_debug!("This is no key for Ed448: {e}");
            Errno::EINVAL
        })
    }

    pub fn public_key(&self) -> Result<EdPublicKey> {
        let bytes = match self.curve {
            EdCurve::Ed25519 => self.ed25519()?.verifying_key().to_bytes().to_vec(),
            EdCurve::Ed448 => self.ed448()?.verifying_key().to_bytes().to_vec(),
        };
        EdPublicKey::from_bytes(self.curve, &bytes)
    }

    /// Signs the data itself.
    pub fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        Ok(match self.curve {
            EdCurve::Ed25519 => self.ed25519()?.sign(data).to_vec(),
            EdCurve::Ed448 => self.ed448()?.sign_raw(data).to_bytes().to_vec(),
        })
    }
}
