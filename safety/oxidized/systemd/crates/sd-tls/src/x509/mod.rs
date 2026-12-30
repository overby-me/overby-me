//! Whose certificate is good, and for whom. `library` asks libcrypto, `rust` is ours. As in `sd_shared::crypto_util` the option `CRYPTO` of the
//! build chooses one, and whoever asks does not see which. By default ours is not even compiled, so nothing can fall back to it.

#[cfg(not(crypto_in_rust))]
pub mod library;
mod names;
/// The feature is for tests that compare the two. It does not change which one is asked.
#[cfg(any(test, crypto_in_rust, feature = "own-certificates"))]
pub mod rust;

#[cfg(not(crypto_in_rust))]
pub use library::*;
#[cfg(crypto_in_rust)]
pub use rust::*;
use rustls::pki_types::SignatureVerificationAlgorithm;

/// Whose idea of a good certificate counts: the one that the program uses in C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Library {
    /// Of libmicrohttpd: the servers.
    GnuTls,
    /// Of libcurl: the clients.
    OpenSsl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Rsa,
    /// Only for signatures with this padding.
    RsaPss,
    P224,
    P256,
    P384,
    P521,
    Ed25519,
    Ed448,
    Other,
}

impl KeyKind {
    /// By the contents of an algorithm identifier
    fn of(algorithm: &[u8]) -> Self {
        match algorithm {
            [6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 1, ..] => Self::Rsa,
            [6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 10, ..] => Self::RsaPss,
            [6, 7, 0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1, curve @ ..] => match curve {
                [6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7] => Self::P256,
                [6, 5, 0x2b, 0x81, 4, 0, 0x21] => Self::P224,
                [6, 5, 0x2b, 0x81, 4, 0, 0x22] => Self::P384,
                [6, 5, 0x2b, 0x81, 4, 0, 0x23] => Self::P521,
                _ => Self::Other,
            },
            [6, 3, 0x2b, 0x65, 0x70] => Self::Ed25519,
            [6, 3, 0x2b, 0x65, 0x71] => Self::Ed448,
            _ => Self::Other,
        }
    }
}

/// Whether a key has signed the message, by one of the algorithms that suit it.
fn verify_signature(
    key_algorithm: &[u8],
    key: &[u8],
    algorithms: &[&'static dyn SignatureVerificationAlgorithm],
    message: &[u8],
    signature: &[u8],
) -> bool {
    algorithms
        .iter()
        .filter(|a| a.public_key_alg_id().as_ref() == key_algorithm)
        .any(|a| a.verify_signature(key, message, signature).is_ok())
}
