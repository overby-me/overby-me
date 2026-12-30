//! What systemd uses of libcryptsetup besides LUKS, in Rust: volumes of dm-verity and dm-integrity, BitLocker, TrueCrypt and VeraCrypt, and
//! what all volumes of dm-crypt have in common.
//!
//! [`CryptDevice`] has the interface of the binding to libcryptsetup in `sd_shared::cryptsetup_util`. It is without LUKS.
//!
//! # Where this comes from
//!
//! The core of libcryptsetup is GPL-2.0-or-later, and this is LGPL-2.1-or-later. What this was written from are those files of
//! libcryptsetup that are LGPL-2.1-or-later themselves, which the modules name that are translations of them, the kernel's documentation of
//! the device mapper, its targets and `AF_ALG`, and what `cryptsetup`, `veritysetup` and `integritysetup` do when one watches them. No
//! source under the GPL was opened, searched or fetched for it.
//!
//! That does not mean that nothing came from memory. The first version had messages in the words of the core and three version numbers of
//! the kernel's targets that nothing at hand had said. Since then every message that a user can see was compared with a record of what
//! libcryptsetup has said in the runs of tests/compare.rs and with the files above, and is in words of our own if it was in neither. The
//! version numbers are gone.
//!
//! Whoever wrote `sd-luks` has read files under the GPL and has also changed this crate since: functions that the other one needs of it, and what
//! comparisons with the library had shown to be different.
//!
//! # What is not here
//!
//! What systemd does not ask for: checking the hashes of a verity volume in user space, making parity data for one, making integrity
//! volumes that are not below LUKS2, making or changing BitLocker and TrueCrypt volumes, loop-AES, FileVault, hardware encryption (OPAL),
//! and wrapped keys.
//!
//! # Cryptography
//!
//! Nothing here is of our own making, except for what the formats themselves are made of: the key derivation of BitLocker and the chains
//! and whitening of TrueCrypt. The volumes are the kernel's work. What happens in user space, for headers, comes from these crates, none of
//! which has an open advisory in RustSec's database on 2026-12-29:
//!
//! | Crate | For | Audits | Advisories, all fixed before |
//! |-|-|-|-|
//! | `ccm` 0.6.1, pinned (`ctr` 0.10.1, `aead` 0.6.1) | keys of BitLocker | **never audited**, says its README | none |
//! | `aes` 0.9.4 | the same | NCC Group in 2020, of an older version, no significant findings | none |
//! | `pbkdf2` 0.13.0, `hmac` 0.13.0 | passphrases | none known | none |
//! | `sha2` 0.11.3 | nearly everything | none known | RUSTSEC-2021-0100: wrong results with AVX2 |
//! | `sha1` 0.11.0, `ripemd` 0.2.0, `whirlpool` 0.11.0 | old volumes, TrueCrypt | none known | none |
//! | `sha3` 0.11.0 (`keccak` 0.2.4), `blake2` 0.11.0, `streebog` 0.11.0 | verity, VeraCrypt | none known | RUSTSEC-2026-0012, -2019-0019, -2019-0030 |
//! | `md4` 0.11.0, `md-5` 0.11.0, `sm3` 0.5.0 | volumes with these hashes | none known | none |
//! | `subtle` 2.6.1, `ctutils` 0.4.9 | comparisons of secrets | the first by Quarkslab in 2019, as part of dalek | none |
//!
//! All are MIT, or Apache-2.0 or MIT, `subtle` is BSD-3-Clause. A program has some of them twice: `aes` 0.8, `aead` 0.5, `ctr` 0.9 and
//! `cipher` 0.4 come with the `aes-gcm` 0.10 of `sd-basic`, and `sd-tpm2` uses this `aes` too. `sha2` 0.10 and `digest` 0.10 are there
//! because of `sd-boot-shared`.
//!
//! **A review should begin with `ccm`** and `aes_ccm.rs` around it. We have looked at this much: it has no `unsafe`, compares the tag in constant
//! time, and overwrites what it has decrypted if the tag is wrong. The vectors of SP 800-38C and of NIST's CAVP, and OpenSSL with random
//! input, are in the tests.
//!
//! `aes` finds out when it runs whether the processor has instructions for AES: AES-NI or VAES on x86, the Cryptography Extensions of
//! ARMv8. Without them it takes a software version that is made of bit operations ("fixslicing"), with no tables. Its time does not depend
//! on the key or the data in any of these.

mod aes_ccm;
pub mod bitlk;
pub mod cipher;
mod cookie;
mod crc32;
pub mod crypt;
pub mod device;
pub mod dm;
pub mod hash;
pub mod integrity;
pub mod keyring;
pub mod params;
pub mod table;
pub mod tcrypt;
pub mod verity;
mod volume;

pub use params::*;
pub use volume::{CryptDevice, crypt_deactivate_by_name};
