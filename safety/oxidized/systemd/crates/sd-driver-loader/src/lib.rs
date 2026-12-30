//! Loads drivers that others write in C: modules for PKCS#11, and `libtss2-tcti-*.so` for transports to a TPM. No other code here does, and nothing
//! refers to this crate but systemd-driver-host if `$SYSTEMD_OPTION_DRIVERS` is `process`.
//!
//! A driver can do whatever it wants in the process that loads it, no check helps against that.

pub mod pkcs11;
pub mod tcti;
