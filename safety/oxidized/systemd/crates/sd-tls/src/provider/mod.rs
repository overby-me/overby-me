//! Who does the cryptography for rustls

use std::sync::{Arc, LazyLock};

use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};

#[cfg(any(test, crypto_in_rust))]
pub mod crates;

/// ring, whose arithmetic is C and assembly.
#[cfg(not(crypto_in_rust))]
pub mod ring {
    use rustls::crypto::CryptoProvider;

    // Later versions of rustls deprecate it for not having post-quantum algorithms, but the others are not made of
    // Rust at all, or not finished.
    #[allow(deprecated)]
    pub fn provider() -> CryptoProvider {
        rustls::crypto::ring::default_provider()
    }
}

pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
        #[cfg(not(crypto_in_rust))]
        let p = ring::provider();
        #[cfg(crypto_in_rust)]
        let p = crates::provider();
        Arc::new(p)
    });
    PROVIDER.clone()
}

/// With which signatures are checked, in certificates and in handshakes
pub fn algorithms() -> WebPkiSupportedAlgorithms {
    provider().signature_verification_algorithms
}

#[cfg(test)]
#[path = "../tests/provider.rs"]
pub mod tests;
