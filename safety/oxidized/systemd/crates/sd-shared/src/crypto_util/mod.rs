//! `src/shared/crypto-util.c`: keys, certificates, digests and key derivation. [`library`] has libcrypto do it, loaded at run
//! time, and `rust` crates. `$SYSTEMD_OPTION_CRYPTO` chooses one when this is compiled, and programs cannot tell which.

#[cfg(not(crypto_in_rust))]
pub use library::*;
#[cfg(crypto_in_rust)]
pub use rust::*;
use sd_basic::sha256::SHA256_DIGEST_SIZE;
use sd_basic::{Errno, Result};

use crate::log_error_synthetic;

#[cfg(test)]
mod comparison;
/// Also there if the crates are used, for what these cannot do.
pub mod library;
/// The tests compare both.
#[cfg(any(test, crypto_in_rust))]
pub mod rust;

pub const X509_FINGERPRINT_SIZE: usize = SHA256_DIGEST_SIZE;

/// The types of [`Pkey::base_id()`]
pub const EVP_PKEY_RSA: i32 = 6;
pub const EVP_PKEY_EC: i32 = 408;

pub(crate) const NID_UNDEF: i32 = 0;
pub const NID_X9_62_PRIME256V1: i32 = 415;
pub const NID_SECP384R1: i32 = 715;
pub const NID_SECP521R1: i32 = 716;
pub const NID_SM2: i32 = 1172;

/// How the digest is padded before a RSA key signs it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaPadding {
    Pkcs1,
    /// With a salt that is as long as the digest
    Pss,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Argon2IdParameters {
    pub memcost_bytes: u64,
    pub iterations: u32,
    pub lanes: u32,
}

/// Unlike [`Argon2IdParameters::default()`], which is all zeros, something to derive a key with
pub const ARGON2ID_PARAMETERS_DEFAULT: Argon2IdParameters = Argon2IdParameters {
    memcost_bytes: 64 * 1024 * 1024,
    iterations: 8,
    lanes: 4,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySourceType {
    File,
    Engine,
    Provider,
}

/// The argument of `--private-key-source=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeySource {
    pub kind: KeySourceType,
    /// The name of the engine or provider
    pub source: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificateSourceType {
    File,
    Provider,
}

/// The argument of `--certificate-source=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateSource {
    pub kind: CertificateSourceType,
    /// The name of the provider
    pub source: Option<String>,
}

impl Default for KeySource {
    fn default() -> Self {
        Self {
            kind: KeySourceType::File,
            source: None,
        }
    }
}

impl Default for CertificateSource {
    fn default() -> Self {
        Self {
            kind: CertificateSourceType::File,
            source: None,
        }
    }
}

pub fn parse_openssl_key_source_argument(argument: &str) -> Result<KeySource> {
    let (kind, source) = if argument == "file" {
        (KeySourceType::File, None)
    } else if let Some(e) = argument.strip_prefix("engine:") {
        (KeySourceType::Engine, Some(e))
    } else if let Some(e) = argument.strip_prefix("provider:") {
        (KeySourceType::Provider, Some(e))
    } else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid private key source '{argument}'"
        ));
    };
    Ok(KeySource {
        kind,
        source: source.map(str::to_owned),
    })
}

pub fn parse_openssl_certificate_source_argument(argument: &str) -> Result<CertificateSource> {
    let (kind, source) = if argument == "file" {
        (CertificateSourceType::File, None)
    } else if let Some(e) = argument.strip_prefix("provider:") {
        (CertificateSourceType::Provider, Some(e))
    } else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid certificate source '{argument}'"
        ));
    };
    Ok(CertificateSource {
        kind,
        source: source.map(str::to_owned),
    })
}
