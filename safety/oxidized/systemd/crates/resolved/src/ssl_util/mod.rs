//! `src/shared/ssl-util.c`: the client side of TLS. [`library`] has libssl do it, loaded at run time, and `rust` rustls. As in
//! `sd_shared::crypto_util`, the option `CRYPTO` of the build chooses one.

#[cfg(not(crypto_in_rust))]
pub mod library;
#[cfg(any(test, crypto_in_rust))]
pub mod rust;

#[cfg(not(crypto_in_rust))]
pub use library::*;
#[cfg(crypto_in_rust)]
pub use rust::*;

pub const SSL_ERROR_SSL: i32 = 1;
pub const SSL_ERROR_WANT_READ: i32 = 2;
pub const SSL_ERROR_WANT_WRITE: i32 = 3;
pub const SSL_ERROR_SYSCALL: i32 = 5;
pub const SSL_ERROR_ZERO_RETURN: i32 = 6;

#[cfg(test)]
#[path = "../tests/ssl_util_comparison.rs"]
mod comparison;
