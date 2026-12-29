//! The same functions made of crates in pure Rust, without anything of OpenSSL. docs/ARCHITECTURE.md has a table of these crates and of
//! what is wrong with them.

use sd_basic::hexdecoct::hexmem;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug};
use sd_crypto::digest::{Digest, Hasher};
use sd_crypto::kdf;

// Until this module has all functions.
use super::Argon2IdParameters;
pub use super::library::*;

/// There is always something to work with.
pub fn dlopen_libcrypto(_log_level: i32) -> Result {
    Ok(())
}

pub fn dlopen_libcrypto_has_argon2id() -> bool {
    true
}

fn fetch_digest(digest_alg: &str) -> Result<Digest> {
    Digest::from_name(digest_alg).ok_or_else(|| {
        log_debug!("Digest algorithm '{digest_alg}' not supported.");
        Errno::EOPNOTSUPP
    })
}

/// How many bytes the digest has, `EOPNOTSUPP` if the algorithm is not known. Not for algorithms whose
/// size varies, like shake128.
pub fn openssl_digest_size(digest_alg: &str) -> Result<usize> {
    fetch_digest(digest_alg).map(Digest::size)
}

/// For the digest of data that comes in pieces
pub struct DigestContext(Hasher);

impl DigestContext {
    /// `EOPNOTSUPP` if the algorithm is not known.
    pub fn new(digest_alg: &str) -> Result<Self> {
        fetch_digest(digest_alg).map(|d| Self(Hasher::new(d)))
    }

    pub fn update(&mut self, data: &[u8]) -> Result {
        self.0.update(data);
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<u8>> {
        Ok(self.0.finish())
    }
}

/// The digest of all of `data`, one after the other, `EOPNOTSUPP` if the algorithm is not known.
pub fn openssl_digest_many(digest_alg: &str, data: &[&[u8]]) -> Result<Vec<u8>> {
    fetch_digest(digest_alg).map(|d| d.digest(data))
}

pub fn openssl_digest(digest_alg: &str, data: &[u8]) -> Result<Vec<u8>> {
    openssl_digest_many(digest_alg, &[data])
}

pub fn string_hashsum(s: impl AsRef<[u8]>, md_algorithm: &str) -> Result<String> {
    openssl_digest(md_algorithm, s.as_ref()).map(hexmem)
}

pub fn string_hashsum_sha224(s: impl AsRef<[u8]>) -> Result<String> {
    string_hashsum(s, "SHA224")
}

pub fn string_hashsum_sha256(s: impl AsRef<[u8]>) -> Result<String> {
    string_hashsum(s, "SHA256")
}

/// The HMAC of all of `data`, one after the other, `EOPNOTSUPP` if the digest algorithm is not known.
pub fn openssl_hmac_many(digest_alg: &str, key: &[u8], data: &[&[u8]]) -> Result<Erased> {
    let d = fetch_digest(digest_alg)?;
    Ok(d.hmac(key, data))
}

pub fn openssl_hmac(digest_alg: &str, key: &[u8], data: &[u8]) -> Result<Erased> {
    openssl_hmac_many(digest_alg, key, &[data])
}

pub fn openssl_pbkdf2_hmac(
    digest_alg: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    size: usize,
) -> Result<Erased> {
    let d = fetch_digest(digest_alg)?;
    kdf::pbkdf2(d, password, salt, iterations, size)
}

/// Argon2id. An empty password or salt is refused.
///
/// # Panics
/// If `size` or one of the parameters is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_argon2id_derive(
    pass: &[u8],
    salt: &[u8],
    params: &Argon2IdParameters,
    size: usize,
) -> Result<Erased> {
    assert!(size > 0, "there is something to derive");
    assert!(
        params.memcost_bytes > 0 && params.iterations > 0 && params.lanes > 0,
        "all parameters are set"
    );
    let Ok(memory_kb) = u32::try_from(params.memcost_bytes / 1024) else {
        log_debug!(
            "Argon2id memory cost too large: {} bytes",
            params.memcost_bytes
        );
        return Err(Errno::EINVAL);
    };
    kdf::argon2id(pass, salt, memory_kb, params.iterations, params.lanes, size)
}

/// HKDF (RFC 5869) with the key as input keying material, which must not be empty, while salt and info may
/// be. The size is at most 255 times that of the digest.
///
/// # Panics
/// If `key` is empty, or `size` is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_hkdf_derive(
    digest: &str,
    key: &[u8],
    salt: &[u8],
    info: &[u8],
    size: usize,
) -> Result<Erased> {
    assert!(!key.is_empty(), "there is something to derive from");
    assert!(size > 0, "there is something to derive");
    let d = fetch_digest(digest)?;
    kdf::hkdf(d, key, salt, info, size)
}

pub fn kdf_hkdf_sha256(key: &[u8], salt: &[u8], info: &[u8], size: usize) -> Result<Erased> {
    kdf_hkdf_derive("SHA256", key, salt, info, size)
}

#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    reason = "the other way has to pass the same tests"
)]
#[path = "../tests/crypto_util.rs"]
mod interface_tests;
