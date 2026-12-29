//! The same functions made of crates in pure Rust. docs/ARCHITECTURE.md has a table of these, of what is known about them, and of
//! what has none that is good enough.

// What this module has no function of its own for is left to libcrypto, and fails with EOPNOTSUPP without it.
pub use super::library::*;

#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    reason = "the other way has to pass the same tests"
)]
#[path = "../tests/crypto_util.rs"]
mod interface_tests;
