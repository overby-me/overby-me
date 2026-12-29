//! `src/ecdh.c`, `src/aes256.c`, and `cbor_encode_pin_auth()`: the PIN/UV auth protocols 1 and 2 of CTAP 2.1, 6.5
//!
//! Protocol 1 has no initialization vector. That is how it was made, and we agree on another key for each command. With a token that
//! has both we use protocol 2.

use aes::Aes256;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use elliptic_curve::Generate;
use elliptic_curve::sec1::ToSec1Point;
use getrandom::SysRng;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use p256::{PublicKey, SecretKey};
use sd_basic::log_debug;
use sd_basic::memory_util::Erased;
use sha2::{Digest, Sha256};

use super::cbor::{Item, Value};
use crate::{Error, Result};

const BLOCK: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    One = 1,
    Two = 2,
}

/// "The COSEAlgorithmIdentifier used is -25 (ECDH-ES + HKDF-256) although this is NOT the algorithm actually used." (CTAP 2.1, 6.5.6)
const ALGORITHM: i64 = -25;

/// A key on P-256 as RFC 9052 and RFC 9053 have it: type and algorithm, then curve and coordinates
fn encode_key(key: &PublicKey) -> Value {
    let point = key.to_sec1_point(false);
    let (x, y) = point.as_bytes()[1..].split_at(32);
    Value::map([
        (1, Some(2.into())),
        (3, Some(ALGORITHM.into())),
        (-1, Some(1.into())),
        (-2, Some(x.into())),
        (-3, Some(y.into())),
    ])
}

/// The coordinates of such a key. One that is missing is 0.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Coordinates {
    x: [u8; 32],
    y: [u8; 32],
}

impl Coordinates {
    /// `es256_pk_decode()`, which does not look at anything else
    pub fn parse(key: Item<'_>) -> Option<Self> {
        let mut c = Self::default();
        for (k, v) in key.map()? {
            match k.negative_key() {
                Some(1) => c.x = v.bytes()?.try_into().ok()?,
                Some(2) => c.y = v.bytes()?.try_into().ok()?,
                _ => {}
            }
        }
        Some(c)
    }
}

/// What a token and we have agreed on, which nobody else at the bus knows
pub struct SharedSecret {
    protocol: Protocol,
    /// The first 32 bytes are for authentication and the last 32 for encryption. With protocol 1 these are the same.
    keys: Erased,
}

impl SharedSecret {
    /// Makes a key of ours, and returns it as the token wants to have it. `INTERNAL` as well if the key of the token is none.
    pub fn agree(protocol: Protocol, token: &Coordinates) -> Result<(Value, Self)> {
        let failed = |what: &dyn std::fmt::Display| {
            log_debug!("FIDO2: cannot agree on a key: {what}");
            Error::INTERNAL
        };
        let point = [&[4][..], &token.x, &token.y].concat();
        // Whether it is on the curve is checked here. Otherwise a token could find out our key, but that is used only once.
        let token = PublicKey::from_sec1_bytes(&point).map_err(|e| failed(&e))?;
        let ours = SecretKey::try_generate_from_rng(&mut SysRng).map_err(|e| failed(&e))?;
        let shared = p256::ecdh::diffie_hellman(ours.to_nonzero_scalar(), token.as_affine());
        let x = shared.raw_secret_bytes();
        let keys = match protocol {
            Protocol::One => Erased::from(Sha256::digest(x).to_vec()),
            Protocol::Two => {
                let mut keys = Erased::from(vec![0; 64]);
                let kdf = Hkdf::<Sha256>::new(Some(&[0; 32]), x);
                let (hmac, aes) = keys.split_at_mut(32);
                kdf.expand(b"CTAP2 HMAC key", hmac)
                    .map_err(|e| failed(&e))?;
                kdf.expand(b"CTAP2 AES key", aes).map_err(|e| failed(&e))?;
                keys
            }
        };
        Ok((encode_key(&ours.public_key()), Self { protocol, keys }))
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    fn encryption_key(&self) -> &[u8] {
        &self.keys[self.keys.len() - 32..]
    }

    /// `INTERNAL` if these are no whole blocks.
    pub fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        if data.is_empty() || !data.len().is_multiple_of(BLOCK) {
            return Err(Error::INTERNAL);
        }
        let mut iv = [0; BLOCK];
        if self.protocol == Protocol::Two {
            getrandom::fill(&mut iv).map_err(|_e| Error::INTERNAL)?;
        }
        let encrypted = cbc::Encryptor::<Aes256>::new_from_slices(self.encryption_key(), &iv)
            .map_err(|_wrong_length| Error::INTERNAL)?
            .encrypt_padded_vec::<NoPadding>(data);
        Ok(match self.protocol {
            Protocol::One => encrypted,
            Protocol::Two => [&iv[..], &encrypted].concat(),
        })
    }

    /// `None` if these are no whole blocks. Nothing tells whether it was damaged.
    pub fn decrypt(&self, data: &[u8]) -> Option<Erased> {
        let (iv, data) = match self.protocol {
            Protocol::One => (&[0; BLOCK], data),
            Protocol::Two => data.split_first_chunk::<BLOCK>()?,
        };
        if data.is_empty() || !data.len().is_multiple_of(BLOCK) {
            return None;
        }
        let mut out = Erased::from(data.to_vec());
        cbc::Decryptor::<Aes256>::new_from_slices(self.encryption_key(), iv)
            .ok()?
            .decrypt_padded::<NoPadding>(&mut out)
            .ok()?;
        Some(out)
    }

    /// The proof that something comes from us
    pub fn authenticate(&self, data: &[u8]) -> Vec<u8> {
        authenticate(self.protocol, &self.keys, data)
    }
}

/// The same with the token that we got for a PIN
pub fn authenticate(protocol: Protocol, key: &[u8], data: &[u8]) -> Vec<u8> {
    let (key, size) = match protocol {
        Protocol::One => (key, 16),
        Protocol::Two => (key.get(..32).unwrap_or(key), 32),
    };
    #[expect(clippy::expect_used, reason = "true for this algorithm")]
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("a key may have any length");
    mac.update(data);
    mac.finalize().into_bytes()[..size].to_vec()
}

/// What the token wants to know of a PIN
pub fn hash_pin(pin: &str) -> Erased {
    Erased::from(Sha256::digest(pin.as_bytes())[..16].to_vec())
}
