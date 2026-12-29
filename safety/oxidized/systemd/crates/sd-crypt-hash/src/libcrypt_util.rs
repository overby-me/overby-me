//! `src/shared/libcrypt-util.c`

use sd_basic::env_util::secure_getenv;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use crate::{PREFERRED_METHOD, crypt, gensalt};

pub fn make_salt() -> Result<String> {
    let prefix = secure_getenv("SYSTEMD_CRYPT_PREFIX");
    let prefix = prefix.as_deref().unwrap_or(PREFERRED_METHOD);
    log_debug!("Generating salt for hash prefix: {prefix}");
    gensalt(prefix)
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt = make_salt().map_err(|e| log_debug_errno!(e, "Failed to generate salt"))?;
    crypt(password, &salt).map_err(|e| log_debug_errno!(e, "crypt_ra() failed"))
}

/// Takes as long whether the first character differs or the last.
fn same(a: &str, b: &str) -> bool {
    let difference = a
        .bytes()
        .zip(b.bytes())
        .fold(0, |all, (a, b)| all | (a ^ b));
    a.len() == b.len() && std::hint::black_box(difference) == 0
}

/// A method that is not known does not match.
pub fn test_password_one(hashed_password: &str, password: &str) -> Result<bool> {
    match crypt(password, hashed_password) {
        Ok(k) => Ok(same(&k, hashed_password)),
        Err(e @ Errno::ENOMEM) => Err(e),
        Err(_) => Ok(false),
    }
}

pub fn test_password_many<T: AsRef<str>>(hashed_password: &[T], password: &str) -> Result<bool> {
    for h in hashed_password {
        if test_password_one(h.as_ref(), password)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// False for what crypt(5) says is certainly something else. Locked passwords, which start with
/// exclamation marks, are fine, even the empty one.
pub fn looks_like_hashed_password(s: &str) -> bool {
    !matches!(s.trim_start_matches('!'), "x" | "*")
}

#[cfg(test)]
#[path = "tests/libcrypt_util.rs"]
mod tests;
