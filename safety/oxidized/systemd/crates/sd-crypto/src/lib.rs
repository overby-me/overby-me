//! What systemd uses of libcrypto, with the algorithms of crates in pure Rust. Here is only what lies between these and systemd: the
//! names and the behavior of OpenSSL, and the structures in DER that no crate has for us. Never put an algorithm here.
//!
//! `EOPNOTSUPP` always means that something is fine but not supported. Then `sd_shared::crypto_util` asks libcrypto.
//!
//! docs/ARCHITECTURE.md says which crates these are, what is known about them, and what is missing.

#[macro_use]
extern crate sd_basic;

pub mod cipher;
pub mod digest;
pub mod ec;
pub mod eddsa;
pub mod kdf;
pub mod key;
pub mod pem;
pub mod pkcs7;
pub mod rsa;
pub mod x509;
