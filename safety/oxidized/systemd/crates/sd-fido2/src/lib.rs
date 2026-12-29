//! FIDO2 security tokens: what systemd uses of libfido2. [`library`] loads it at run time, and `rust` is a translation of its sources.
//! `$SYSTEMD_OPTION_CRYPTO` chooses one when this is compiled, as in `sd_shared::crypto_util`, and the caller cannot tell which.
//!
//! **A token is not trusted.** Whatever it answers, there is an error or a result.

mod error;
#[cfg(any(test, not(crypto_in_rust)))]
pub mod library;
#[cfg(any(test, crypto_in_rust))]
pub mod rust;
mod types;

pub use error::{Error, Result};
#[cfg(not(crypto_in_rust))]
pub use library::{Device, devices, dlopen_libfido2};
#[cfg(crypto_in_rust)]
pub use rust::{Device, devices, dlopen_libfido2};
pub use types::{Algorithm, Assertion, Credential, DeviceInfo, Info};

#[cfg(test)]
mod tests;
