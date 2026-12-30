//! TLS with rustls, for clients and servers that behave like those of OpenSSL, libcurl and libmicrohttpd (GnuTLS). rustls-webpki is not
//! asked about certificates, since it refuses many that these accept.
//!
//! The option `CRYPTO` of the build chooses who does the cryptography, [`provider`], and who judges certificates, [`x509`]: ring and libcrypto,
//! or crates in pure Rust and our own code.

pub use rustls;

#[cfg(any(test, crypto_in_rust, feature = "own-certificates"))]
pub mod client;
pub mod provider;
#[doc(hidden)]
pub mod testing;
pub mod tls;
mod tls_libcrypto;
pub mod x509;

#[cfg(test)]
#[path = "tests/judge.rs"]
mod judge;
#[cfg(test)]
#[path = "tests/limbo.rs"]
mod limbo;
#[cfg(test)]
#[path = "tests/recipes.rs"]
mod recipes;
#[cfg(test)]
#[path = "tests/references.rs"]
mod references;
