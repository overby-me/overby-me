//! LUKS1, LUKS2 and plain volumes for `sd-crypt`: [`CryptDevice`] is the one from there with these in addition.
//!
//! # Licence
//!
//! This is a translation of libcryptsetup 2.8.8, as far as systemd uses it. Its code for LUKS is GPL-2.0-or-later, and so is this crate, unlike
//! `sd-crypt`, into which nothing from here may go. **Whatever has this crate in it is GPL-2.0-or-later as a whole.** `libsystemd.so.0`,
//! `libudev.so.1` and the modules for PAM and NSS must not have it: `tools/check-pure.nu` looks for that.
//!
//! The files that it comes from carry these notices:
//!
//! - Copyright (C) 2004 Jana Saout \<jana@saout.de\>
//! - Copyright (C) 2004-2007 Clemens Fruhwirth \<clemens@endorphin.org\>
//! - Copyright (C) 2009-2026 Red Hat, Inc. All rights reserved.
//! - Copyright (C) 2009-2026 Milan Broz
//! - Copyright (C) 2015-2026 Ondrej Kozina
//! - Copyright (C) 2016-2020 Ondrej Mosnacek
//!
//! # Cryptography
//!
//! What `sd-crypt` has, and in addition these crates, with RustSec's database of 2026-12-29:
//!
//! | Crate | For | Audits | Advisories, all fixed before |
//! |-|-|-|-|
//! | `xts-mode` 0.6.0, pinned | AES-XTS of key slots, and nothing else | **never audited**, not of the RustCrypto project | none |
//! | `argon2` 0.6.0 | passphrases | none known | none |
//! | `rayon` 1.12.0 (`crossbeam-epoch` 0.9.21) | the threads of Argon2 | none known | RUSTSEC-2026-0204 |
//!
//! **A review should begin with `xts-mode`** and [`sectors::AesXts`] around it. We have looked at this much: it has no `unsafe`, about 250
//! lines, and does not branch on bits of the tweak, neither in its source nor in what the compiler makes of it for x86-64. The vectors of
//! IEEE 1619 and of NIST's CAVP, and OpenSSL with random input, are in the tests.

pub mod af;
mod argon;
pub mod cipher;
mod device;
pub mod json;
pub mod lock;
mod luks1;
pub mod luks2;
pub mod pbkdf;
mod plain;
pub mod sectors;
pub mod storage;
pub mod token;
mod volume;

pub use sd_crypt::crypt_deactivate_by_name;
pub use sd_crypt::params::*;
pub use volume::CryptDevice;

/// The device mapper and the files of cryptsetup are for root, and tests only touch them in a machine that is there for that.
#[cfg(test)]
fn is_root_in_vm() -> bool {
    nix::unistd::geteuid().is_root() && std::env::var("SYSTEMD_CRYPTSETUP_TEST_VM").is_ok()
}

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
