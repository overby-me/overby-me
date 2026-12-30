//! LUKS for `sd-crypt`: [`CryptDevice`] is the one from there with LUKS2 in addition.
//!
//! # Where this comes from
//!
//! libcryptsetup's own code for LUKS is GPL-2.0-or-later, this is LGPL-2.1-or-later. Its sources were not opened, searched or fetched for
//! this crate. That is not the same as not knowing them: the first version of this crate was found to have about fifty messages in the
//! words of libcryptsetup, and some constants and one rule, that came from memory and from nothing that was at hand. All that was found has
//! been taken out or replaced, and since then each part has to name its source below. Whoever reviews this should not take the list for
//! complete only because it is long.
//!
//! D1 is "LUKS1 On-Disk Format Specification", 1.2.3, and D2 "LUKS2 On-Disk Format Specification", 1.1.4. R is a run of `cryptsetup` or of
//! a program with the library, with its output, its header, `dmsetup table` or `strace`: tests/compare.rs does the same again. "Own" is a
//! decision that was made here and may differ from libcryptsetup's.
//!
//! | Part | Source |
//! |-|-|
//! | `af`: splitter and `H1` | D1 2.4, 2.4.1; that LUKS2 has the same, D2 3.2.4 |
//! | `argon`: version 1.3, output of any size | D2 3.2.5 and 4.6, and the crate; that the version is 1.3, R (slots of either side open with the other) |
//! | `pbkdf`: limits, measurement | `lib/crypto_backend/pbkdf_check.c` (LGPL) |
//! | `pbkdf`: defaults of 2 s, 1 GiB, 4 threads, `argon2id`, and that threads and memory are fitted to the machine | R, `cryptsetup --debug luksFormat` |
//! | `pbkdf`: hashes for new slots | D2 4.6, and what systemd asks for |
//! | `lock`: what is locked, order | `docs/LUKS2-locking.txt` |
//! | `lock`: directory, names, modes, removal | R, `strace` of `cryptsetup token add` and `open --serialize-memory-hard-pbkdf` |
//! | `luks2::header`: binary part, offsets, checksum, sizes | D2 2.1, figure 2, table 1 |
//! | `luks2::header`: which copy counts, new salt after a repair | D2 2.1 (`seqid`, `salt`), 4.5 |
//! | `luks2::header`: no repair over a foreign signature | D2 4.5 for the warning, R for when; the list of signatures is own |
//! | `luks2::header`: order of writing | D2 4 (one copy always valid), R, `strace`; a checksum of zeros first, R |
//! | `luks2::metadata`: fields, their types, what may not be missing | D2 3.1 to 3.6 |
//! | `luks2::metadata`: areas inside of the slot area | D2 2.3; that they do not overlap, own |
//! | `luks2::metadata`: segments without gaps, backups last, one digest for each slot | D2 3.3, 3.4 |
//! | `luks2::metadata`: 32 slots | D2 footnote 5; 32 tokens, R (what the library returns for `CRYPT_LUKS2`) |
//! | `luks2::metadata`: that no type or salt is empty, that `reencrypt` needs its requirement | R, comparison `luks2_metadata` |
//! | `luks2::keyslot`: opening, storing | D2 4.2, 4.3, D1 4.1 |
//! | `luks2::keyslot`: sectors of 512 bytes, areas aligned to 4096, salts of 32 bytes, first free place | R, header dumps |
//! | `luks2::keyslot`: wiping before the header forgets the slot | D2 4.4; the number of passes on a rotating disk is own |
//! | `luks2::keyslot`: no passphrase for a slot without encryption | R, `cipher_null` |
//! | `luks2`: priorities | D2 3.2; that ignored slots are only used on request, the same |
//! | `luks2`: flags | D2 3.5; `high_priority`, R |
//! | `luks2`: requirements | D2 3.5; which error, R, images of cryptsetup's tests |
//! | `luks2`: that the volume key goes through a keyring as `logon` key | `docs/Keyring.txt`; its name and that of the keyring, R |
//! | `luks2`: tables, tags | the kernel's `dm-crypt.rst` and `dm-integrity.rst`, R |
//! | `luks2`: data at 16 MiB, metadata of 16 KiB | R; all else about the layout, the size of sectors and the time for digests is own |
//! | `luks2`: AES-XTS with 512 bits for a slot if the volume's key is longer than that | R; also if its cipher makes tags or is none, own |
//! | `sectors`, `storage`: initialization vectors, a device of dm-crypt for ciphers that user space does not have | `lib/crypto_backend/crypto_storage.c`, `lib/utils_storage_wrappers.c` (LGPL) |
//! | `token`: `luks2-keyring`, reserved names | D2 3.6 |
//! | `token`, `plugin_api`: functions, their names and versions | systemd's plugins `cryptsetup-token-*.c` (LGPL) |
//! | `token`: which token is tried, which error counts | R, comparison `luks2_tokens` |
//! | [`CryptDevice`]: errors, order of checks | R, comparisons `luks2_open` and `luks2_format` |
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
//!
//! The comparison `luks2_format` still has 40 of 52 cases that differ, and nobody has looked into most of them.
//!
//! `luks1.rs` and `plain.rs` are not part of the crate yet. D1 is the source of the first, the kernel's `dm-crypt.rst` that of the second.
//! How libcryptsetup makes a key for a plain volume that is longer than the hash is in no document, so such keys are refused.

pub mod af;
mod argon;
pub mod lock;
pub mod luks2;
pub mod pbkdf;
pub mod plugin_api;
pub mod sectors;
pub mod storage;
pub mod token;
mod volume;

pub use sd_crypt::crypt_deactivate_by_name;
pub use sd_crypt::params::*;
pub use volume::CryptDevice;

/// Whether it is known where to look for plugins.
pub fn crypt_token_has_external_path() -> bool {
    true
}
