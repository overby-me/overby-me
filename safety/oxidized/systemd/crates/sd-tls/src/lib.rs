//! TLS with rustls, for clients and servers that behave like those of OpenSSL, libcurl and libmicrohttpd (GnuTLS). rustls-webpki is not
//! asked about certificates, since it refuses many that these accept.
//!
//! [`provider`] is who does the cryptography: ring, or with the option `CRYPTO` of the build crates in pure Rust.

pub use rustls;

pub mod client;
pub mod provider;
#[doc(hidden)]
pub mod testing;
pub mod tls;
mod tls_libcrypto;
pub mod x509;

#[cfg(test)]
#[path = "tests/limbo.rs"]
mod limbo;
#[cfg(test)]
#[path = "tests/recipes.rs"]
mod recipes;
#[cfg(test)]
#[path = "tests/references.rs"]
mod references;
