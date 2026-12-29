//! Hashed passwords: what systemd uses of libxcrypt, and `src/shared/libcrypt-util.c` on top of it.
//!
//! [`crypt()`] and [`gensalt()`] know yescrypt, its variants with the GOST and SM3 digests, scrypt, bcrypt (`$2a$`,
//! `$2b$`, `$2x$`, `$2y$`), SHA-512, SHA-256, SM3 and MD5. Missing are the methods that only turn up in very old
//! files or on other systems: DES, bigcrypt, BSDi, NT, SHA-1 and Sun's MD5. For those the result is `EINVAL`, as
//! with a libxcrypt that was built without them.
//!
//! Memory that has held a password or something derived from it is erased.

mod base64;
mod bcrypt;
mod blowfish;
mod hash;
mod libcrypt_util;
mod md5;
mod memory;
mod scrypt;
mod sha_crypt;
mod sm3;
mod streebog;
mod vector;
mod yescrypt;
mod yescrypt_kdf;

use sd_basic::memory_util::{Erased, explicit_bzero_safe};
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result};

pub use libcrypt_util::{
    hash_password, looks_like_hashed_password, make_salt, test_password_many, test_password_one,
};

/// The method for new passwords, as `crypt_preferred_method()` says.
pub const PREFERRED_METHOD: &str = "$y$";

/// `CRYPT_MAX_PASSPHRASE_SIZE`: shorter passwords only.
const MAX_PASSPHRASE_SIZE: usize = 512;

/// `CRYPT_OUTPUT_SIZE`, with the NUL at the end.
const OUTPUT_SIZE: usize = 384;

struct Method {
    prefix: &'static str,
    crypt: fn(&[u8], &str) -> Result<String>,
    gensalt: fn(u64, &[u8]) -> Result<String>,
    /// How many random bytes a salt takes.
    random_bytes: usize,
}

const METHODS: [Method; 12] = [
    Method {
        prefix: "$y$",
        crypt: yescrypt::crypt,
        gensalt: |count, random| yescrypt::gensalt("$y$", count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$gy$",
        crypt: yescrypt::crypt_gost,
        gensalt: |count, random| yescrypt::gensalt("$gy$", count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$sm3y$",
        crypt: yescrypt::crypt_sm3,
        gensalt: |count, random| yescrypt::gensalt("$sm3y$", count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$7$",
        crypt: scrypt::crypt,
        gensalt: scrypt::gensalt,
        random_bytes: 16,
    },
    Method {
        prefix: "$2b$",
        crypt: bcrypt::crypt,
        gensalt: |count, random| bcrypt::gensalt('b', count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$2y$",
        crypt: bcrypt::crypt,
        gensalt: |count, random| bcrypt::gensalt('y', count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$2a$",
        crypt: bcrypt::crypt,
        gensalt: |count, random| bcrypt::gensalt('a', count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$2x$",
        crypt: bcrypt::crypt,
        // Only there to verify hashes of an implementation with a bug.
        gensalt: |_, _| Err(Errno::EINVAL),
        random_bytes: 16,
    },
    Method {
        prefix: "$sm3$",
        crypt: sha_crypt::crypt_sm3,
        gensalt: |count, random| sha_crypt::gensalt("$sm3$", count, random),
        random_bytes: 16,
    },
    Method {
        prefix: "$6$",
        crypt: sha_crypt::crypt_sha512,
        gensalt: |count, random| sha_crypt::gensalt("$6$", count, random),
        random_bytes: 15,
    },
    Method {
        prefix: "$5$",
        crypt: sha_crypt::crypt_sha256,
        gensalt: |count, random| sha_crypt::gensalt("$5$", count, random),
        random_bytes: 15,
    },
    Method {
        prefix: "$1$",
        crypt: sha_crypt::crypt_md5,
        gensalt: sha_crypt::gensalt_md5,
        random_bytes: 9,
    },
];

fn method(setting: &str) -> Result<&'static Method> {
    METHODS
        .iter()
        .find(|m| setting.starts_with(m.prefix))
        .ok_or(Errno::EINVAL)
}

/// Overwrites what the callees of the caller have left on the stack.
#[inline(never)]
fn erase_stack() {
    let mut stack = [0; 32 * 1024];
    explicit_bzero_safe(&mut stack);
}

/// `crypt_ra()`: the hash of a password. `setting` is a salt or another hash, which says how to do it.
///
/// `EINVAL` for a setting that is damaged or belongs to an unknown method, `ERANGE` for a password or a setting that
/// is too long.
pub fn crypt(password: impl AsRef<[u8]>, setting: &str) -> Result<String> {
    let password = password.as_ref();
    if password.len() >= MAX_PASSPHRASE_SIZE {
        return Err(Errno::ERANGE);
    }
    // A string of C ends there, so two passwords would have the same hash.
    if password.contains(&0) {
        return Err(Errno::EINVAL);
    }
    if !setting
        .bytes()
        .all(|b| b.is_ascii_graphic() && !b"!*:;\\".contains(&b))
    {
        return Err(Errno::EINVAL);
    }
    let method = method(setting)?;
    let hash = (method.crypt)(password, setting);
    erase_stack();
    hash
}

/// `crypt_gensalt_ra()`: a new salt for the method with this prefix, with the default costs of the method.
pub fn gensalt(prefix: &str) -> Result<String> {
    let method = method(prefix)?;
    let mut random = Erased::from(vec![0; method.random_bytes]);
    crypto_random_bytes(&mut random)?;
    (method.gensalt)(0, &random)
}

/// [`gensalt()`] with chosen costs and random bytes. Zero stands for the default costs.
pub fn gensalt_with(prefix: &str, count: u64, random: &[u8]) -> Result<String> {
    (method(prefix)?.gensalt)(count, random)
}

#[cfg(test)]
#[path = "tests/crypt.rs"]
mod tests;
