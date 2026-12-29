//! `src/resolve/resolved-dns-dnssec-crypto.h`: signatures and digests of raw keys and data. As in `sd_shared::crypto_util`, the option
//! `CRYPTO` of the build chooses who calculates.

use sd_basic::Errno;

#[cfg(not(crypto_in_rust))]
pub mod library;
#[cfg(any(test, crypto_in_rust))]
pub mod rust;

#[cfg(all(test, not(crypto_in_rust)))]
pub use library::tests as active_tests;
#[cfg(not(crypto_in_rust))]
pub use library::*;
#[cfg(all(test, crypto_in_rust))]
pub use rust::tests as active_tests;
#[cfg(crypto_in_rust)]
pub use rust::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Digest {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Digest {
    /// In bytes.
    pub fn size(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

/// `dnssec_verify_errno()`: callers take `EOPNOTSUPP` for an algorithm that is not supported, which makes an answer insecure but
/// not invalid. A failure of the library with an algorithm that is supported must not look like that.
pub fn dnssec_verify_errno(e: Errno) -> Errno {
    match e {
        Errno::EOPNOTSUPP => Errno::EIO,
        e => e,
    }
}

#[cfg(all(test, not(crypto_in_rust)))]
#[path = "../tests/dns_dnssec_crypto_comparison.rs"]
mod comparison;
