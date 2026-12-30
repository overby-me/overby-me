//! Hashes and key derivation. All of it is from the crates of the RustCrypto project, here are only the names.

use hmac::digest::common::{BlockSizeUser, OutputSizeUser};
use hmac::digest::consts::{U36, U64};
use hmac::digest::{self, Digest, FixedOutput, HashMarker, Output};
use hmac::{Hmac, KeyInit, Mac, SimpleHmac};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hash {
    /// Broken, as are the next two and SHA-1: only for volumes that somebody has made with them.
    Md4,
    Md5,
    Md5Sha1,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha512_224,
    Sha512_256,
    Sha3_224,
    Sha3_256,
    Sha3_384,
    Sha3_512,
    Keccak224,
    Keccak256,
    Keccak384,
    Keccak512,
    Ripemd160,
    Whirlpool,
    Blake2b512,
    Blake2s256,
    Streebog512,
    Sm3,
}

/// What OpenSSL has under the name MD5-SHA1: both, one after the other
#[derive(Clone, Default)]
struct Md5Sha1(md5::Md5, sha1::Sha1);

impl HashMarker for Md5Sha1 {}

impl OutputSizeUser for Md5Sha1 {
    type OutputSize = U36;
}

impl BlockSizeUser for Md5Sha1 {
    type BlockSize = U64;
}

impl digest::Update for Md5Sha1 {
    fn update(&mut self, data: &[u8]) {
        digest::Update::update(&mut self.0, data);
        digest::Update::update(&mut self.1, data);
    }
}

impl FixedOutput for Md5Sha1 {
    fn finalize_into(self, out: &mut Output<Self>) {
        let (md5, sha1) = out.split_at_mut(16);
        md5.copy_from_slice(&self.0.finalize());
        sha1.copy_from_slice(&self.1.finalize());
    }
}

/// Runs the expression with `$D` as the type that calculates the hash.
macro_rules! with_digest {
    ($hash:expr, $D:ident => $e:expr) => {
        match $hash {
            Hash::Md4 => with_digest!(@ md4::Md4, $D => $e),
            Hash::Md5Sha1 => with_digest!(@ Md5Sha1, $D => $e),
            Hash::Md5 => with_digest!(@ md5::Md5, $D => $e),
            Hash::Sha1 => with_digest!(@ sha1::Sha1, $D => $e),
            Hash::Sha224 => with_digest!(@ sha2::Sha224, $D => $e),
            Hash::Sha256 => with_digest!(@ sha2::Sha256, $D => $e),
            Hash::Sha384 => with_digest!(@ sha2::Sha384, $D => $e),
            Hash::Sha512 => with_digest!(@ sha2::Sha512, $D => $e),
            Hash::Sha512_224 => with_digest!(@ sha2::Sha512_224, $D => $e),
            Hash::Sha512_256 => with_digest!(@ sha2::Sha512_256, $D => $e),
            Hash::Sha3_224 => with_digest!(@ sha3::Sha3_224, $D => $e),
            Hash::Sha3_256 => with_digest!(@ sha3::Sha3_256, $D => $e),
            Hash::Sha3_384 => with_digest!(@ sha3::Sha3_384, $D => $e),
            Hash::Sha3_512 => with_digest!(@ sha3::Sha3_512, $D => $e),
            Hash::Keccak224 => with_digest!(@ sha3::Keccak224, $D => $e),
            Hash::Keccak256 => with_digest!(@ sha3::Keccak256, $D => $e),
            Hash::Keccak384 => with_digest!(@ sha3::Keccak384, $D => $e),
            Hash::Keccak512 => with_digest!(@ sha3::Keccak512, $D => $e),
            Hash::Ripemd160 => with_digest!(@ ripemd::Ripemd160, $D => $e),
            Hash::Whirlpool => with_digest!(@ whirlpool::Whirlpool, $D => $e),
            Hash::Blake2b512 => with_digest!(@ blake2::Blake2b512, $D => $e),
            Hash::Blake2s256 => with_digest!(@ blake2::Blake2s256, $D => $e),
            Hash::Streebog512 => with_digest!(@ streebog::Streebog512, $D => $e),
            Hash::Sm3 => with_digest!(@ sm3::Sm3, $D => $e),
        }
    };
    (@ $type:ty, $D:ident => $e:expr) => {{
        type $D = $type;
        $e
    }};
}

impl Hash {
    /// By the names of the kernel and of libcryptsetup, and by those of OpenSSL: a header has the one that somebody has once given to
    /// `cryptsetup --hash`, which takes all of them.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "md4" => Self::Md4,
            "md5-sha1" => Self::Md5Sha1,
            "md5" | "ssl3-md5" => Self::Md5,
            "sha1" | "sha-1" | "ssl3-sha1" => Self::Sha1,
            "sha224" | "sha-224" | "sha2-224" => Self::Sha224,
            "sha256" | "sha-256" | "sha2-256" => Self::Sha256,
            "sha384" | "sha-384" | "sha2-384" => Self::Sha384,
            "sha512" | "sha-512" | "sha2-512" => Self::Sha512,
            "sha512-224" | "sha-512/224" | "sha2-512/224" => Self::Sha512_224,
            "sha512-256" | "sha-512/256" | "sha2-512/256" => Self::Sha512_256,
            "sha3-224" => Self::Sha3_224,
            "sha3-256" => Self::Sha3_256,
            "sha3-384" => Self::Sha3_384,
            "sha3-512" => Self::Sha3_512,
            "keccak-224" => Self::Keccak224,
            "keccak-256" => Self::Keccak256,
            "keccak-384" => Self::Keccak384,
            "keccak-512" => Self::Keccak512,
            "ripemd160" | "ripemd-160" | "ripemd" | "rmd160" => Self::Ripemd160,
            "whirlpool" => Self::Whirlpool,
            "blake2b-512" | "blake2b512" => Self::Blake2b512,
            "blake2s-256" | "blake2s256" => Self::Blake2s256,
            "sm3" => Self::Sm3,
            "stribog512" => Self::Streebog512,
            _ => return None,
        })
    }

    /// Of the result, in bytes
    pub fn size(self) -> usize {
        with_digest!(self, D => <D as Digest>::output_size())
    }

    /// Of all parts, one after the other
    pub fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
        with_digest!(self, D => {
            let mut h = D::new();
            for p in parts {
                h.update(p);
            }
            h.finalize().to_vec()
        })
    }

    /// `EINVAL` for a key that the algorithm does not take, which none of these does.
    pub fn hmac(self, key: &[u8], parts: &[&[u8]]) -> Result<Erased> {
        with_digest!(self, D => {
            let mut h = SimpleHmac::<D>::new_from_slice(key).map_err(|_e| Errno::EINVAL)?;
            for p in parts {
                h.update(p);
            }
            Ok(Erased::from(h.finalize().into_bytes().to_vec()))
        })
    }

    pub fn pbkdf2(
        self,
        password: &[u8],
        salt: &[u8],
        iterations: u32,
        size: usize,
    ) -> Result<Erased> {
        /// With the state of the padded key prepared, which halves the work
        macro_rules! eager {
            ($type:ty, $key:expr) => {
                pbkdf2::pbkdf2::<Hmac<$type>>(password, salt, iterations, $key)
            };
        }
        let mut key = Erased::from(vec![0; size]);
        let r = match self {
            Self::Md4 => eager!(md4::Md4, &mut key),
            Self::Md5 => eager!(md5::Md5, &mut key),
            Self::Sha1 => eager!(sha1::Sha1, &mut key),
            Self::Sha224 => eager!(sha2::Sha224, &mut key),
            Self::Sha256 => eager!(sha2::Sha256, &mut key),
            Self::Sha384 => eager!(sha2::Sha384, &mut key),
            Self::Sha512 => eager!(sha2::Sha512, &mut key),
            Self::Ripemd160 => eager!(ripemd::Ripemd160, &mut key),
            Self::Whirlpool => eager!(whirlpool::Whirlpool, &mut key),
            Self::Streebog512 => eager!(streebog::Streebog512, &mut key),
            Self::Sm3 => eager!(sm3::Sm3, &mut key),
            other => with_digest!(other, D => {
                pbkdf2::pbkdf2::<SimpleHmac<D>>(password, salt, iterations, &mut key)
            }),
        };
        r.map_err(|_e| Errno::EINVAL)?;
        Ok(key)
    }
}

/// Whether both are the same, in a time that does not depend on where they differ.
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.ct_eq(b).into()
}

#[cfg(test)]
#[path = "tests/hash.rs"]
mod tests;
