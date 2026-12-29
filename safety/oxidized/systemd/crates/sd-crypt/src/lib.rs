//! What systemd uses of libcryptsetup besides LUKS, in Rust. So far these are volumes of dm-verity and dm-integrity.
//!
//! [`CryptDevice`] has the interface of the binding to libcryptsetup in `sd_shared::cryptsetup_util`.
//!
//! # Where this comes from
//!
//! The core of libcryptsetup is GPL-2.0-or-later, and this is LGPL-2.1-or-later. What this was written from are those files of
//! libcryptsetup that are LGPL-2.1-or-later themselves, which the modules name that are translations of them, the kernel's documentation of
//! the device mapper and its targets, and what `veritysetup` and `integritysetup` do when one watches them. No source under the GPL was
//! opened, searched or fetched for it. A message that a user can see has the words of libcryptsetup only where a run of
//! tests/compare.rs has shown them, or one of the files above.
//!
//! # Cryptography
//!
//! The hashes are the crates of the RustCrypto project. All else is the kernel's work.

mod cookie;
pub mod device;
pub mod dm;
pub mod hash;
pub mod integrity;
pub mod keyring;
pub mod params;
pub mod table;
pub mod verity;
mod volume;

pub use params::*;
pub use volume::{CryptDevice, crypt_deactivate_by_name};
