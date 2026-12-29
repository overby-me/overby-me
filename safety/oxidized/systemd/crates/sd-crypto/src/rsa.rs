//! RSA: signatures with PKCS#1 v1.5, encryption with OAEP. Nothing here decrypts, and nothing should.

use std::ops::RangeInclusive;

use getrandom::SysRng;
use pkcs1::der::{Decode, Encode, SliceReader};
use pkcs1::{DecodeRsaPrivateKey, EncodeRsaPrivateKey, UintRef};
use rsa::pkcs1v15::Pkcs1v15Sign;
use rsa::traits::PublicKeyParts;
use rsa::{BoxedUint, Oaep};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

use crate::digest::{Digest, with_digest};

/// In bits. The largest is that of OpenSSL, and DNSSEC allows for keys of 512 bits.
const SIZES: RangeInclusive<usize> = 512..=16384;

fn failed(what: impl std::fmt::Display) -> Errno {
    log_debug!("{what}");
    Errno::ENOTRECOVERABLE
}

/// Highest byte first, without zeros in front
fn bytes(n: &BoxedUint) -> Vec<u8> {
    let bytes = n.to_be_bytes();
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    bytes[zeros..].to_vec()
}

fn number(bytes: &[u8]) -> Result<BoxedUint> {
    let bits = u32::try_from(bytes.len() * 8).map_err(failed)?;
    BoxedUint::from_be_slice(bytes, bits).map_err(failed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RsaPublicKey(rsa::PublicKey);

impl RsaPublicKey {
    /// Both numbers have the highest byte first. `ENOTRECOVERABLE` if this can be no key, or is one that nobody should use.
    pub fn from_n_e(n: &[u8], e: &[u8]) -> Result<Self> {
        let strip = |n: &'_ [u8]| n[n.iter().take_while(|b| **b == 0).count()..].to_vec();
        let (n, e) = (strip(n), strip(e));
        // Before anything is calculated with it.
        if n.len() * 8 > *SIZES.end() || e.len() > n.len() {
            return Err(failed("This RSA key is too large."));
        }
        rsa::PublicKey::new_with_size_limits(number(&n)?, number(&e)?, SIZES)
            .map(Self)
            .map_err(failed)
    }

    /// `RSAPublicKey` of PKCS#1
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let mut reader = SliceReader::new(der).map_err(failed)?;
        let key = pkcs1::RsaPublicKeyRef::decode(&mut reader).map_err(failed)?;
        Self::from_n_e(key.modulus.as_bytes(), key.public_exponent.as_bytes())
    }

    pub fn to_der(&self) -> Result<Vec<u8>> {
        let (n, e) = self.n_e();
        pkcs1::RsaPublicKeyRef {
            modulus: UintRef::new(&n).map_err(failed)?,
            public_exponent: UintRef::new(&e).map_err(failed)?,
        }
        .to_der()
        .map_err(failed)
    }

    /// Highest byte first, without zeros in front
    pub fn n_e(&self) -> (Vec<u8>, Vec<u8>) {
        (bytes(self.0.n()), bytes(self.0.e()))
    }

    /// Of the modulus
    pub fn bits(&self) -> usize {
        self.0.n().bit_width_vartime() as usize
    }

    /// Whether this is a signature of data with this digest.
    pub fn verify(&self, digest: Digest, hash: &[u8], signature: &[u8]) -> bool {
        with_digest!(digest, D => self.0.verify(Pkcs1v15Sign::new::<D>(), hash, signature).is_ok())
    }

    /// OAEP with this digest, for the mask as well. `ENOTRECOVERABLE` if there is not enough room for the data.
    pub fn encrypt_oaep(&self, digest: Digest, label: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        with_digest!(digest, D => self.0.encrypt(&mut SysRng, Oaep::<D>::new_with_label(label), data).map_err(failed))
    }
}

#[derive(Clone)]
pub struct RsaPrivateKey(Box<rsa::PrivateKey>);

impl RsaPrivateKey {
    /// `RSAPrivateKey` of PKCS#1, with 1024 to 8192 bits
    pub fn from_der(der: &[u8]) -> Result<Self> {
        rsa::PrivateKey::from_pkcs1_der(der)
            .map(|k| Self(Box::new(k)))
            .map_err(failed)
    }

    pub fn to_der(&self) -> Result<Erased> {
        let der = self.0.to_pkcs1_der().map_err(failed)?;
        Ok(Erased::from(der.as_bytes().to_vec()))
    }

    pub fn public_key(&self) -> RsaPublicKey {
        RsaPublicKey(self.0.to_public_key())
    }

    /// With PKCS#1 v1.5, and with blinding: a random number goes into the calculation, so that its time says less about the key.
    pub fn sign(&self, digest: Digest, hash: &[u8]) -> Result<Vec<u8>> {
        with_digest!(digest, D => self.0.sign_with_rng(&mut SysRng, Pkcs1v15Sign::new::<D>(), hash).map_err(failed))
    }
}
