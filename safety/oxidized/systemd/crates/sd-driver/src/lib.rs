//! The way to drivers in C that others write, when they run in a process of their own: systemd-driver-host, see "Drivers in a process of their own"
//! in docs/ARCHITECTURE.md. Nothing here loads one, `sd-driver-loader` does.
//!
//! - [`Connection`]: a program at the other end of a socket.
//! - [`host`]: starts systemd-driver-host.
//! - [`tcti`]: the protocol for transports to a TPM. The one for PKCS#11 is p11-kit's, in `sd-pkcs11`.

mod connection;
pub mod host;
pub mod tcti;

pub use connection::{Connection, Ending, Limit};
