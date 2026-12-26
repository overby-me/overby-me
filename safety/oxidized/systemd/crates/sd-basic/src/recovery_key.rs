//! `src/shared/recovery-key.c`: random keys in "modified hexadecimal", whose letters are at the same
//! place on most keyboard layouts.

use crate::errno::{Errno, Result};
use crate::memory_util::explicit_bzero_safe;
use crate::random_util::crypto_random_bytes;

/// 256 bit, in bytes.
pub const RECOVERY_KEY_MODHEX_RAW_LENGTH: usize = 32;
/// 64 characters with a dash after every 8, except for the last ones.
pub const RECOVERY_KEY_MODHEX_FORMATTED_LENGTH: usize =
    RECOVERY_KEY_MODHEX_RAW_LENGTH * 2 / 8 * 9 - 1;

pub const MODHEX_ALPHABET: &[u8; 16] = b"cbdefghijklnrtuv";

/// Accepts upper case, too.
pub fn decode_modhex_char(x: u8) -> Option<u8> {
    MODHEX_ALPHABET
        .iter()
        .position(|c| *c == x || c.to_ascii_uppercase() == x)
        .map(|i| i as u8)
}

fn format_recovery_key(key: &[u8]) -> String {
    let mut formatted = String::with_capacity(RECOVERY_KEY_MODHEX_FORMATTED_LENGTH);
    for (i, b) in key.iter().enumerate() {
        if i > 0 && i % 4 == 0 {
            formatted.push('-');
        }
        formatted.push(MODHEX_ALPHABET[usize::from(b >> 4)].into());
        formatted.push(MODHEX_ALPHABET[usize::from(b & 0xf)].into());
    }
    formatted
}

/// The key in lower case and with dashes, all or none of which may be missing in `password`.
/// `EINVAL` if it is not a recovery key. The caller erases it after use.
pub fn normalize_recovery_key(password: &str) -> Result<String> {
    let password = password.as_bytes();
    let dashes = match password.len() {
        l if l == RECOVERY_KEY_MODHEX_RAW_LENGTH * 2 => false,
        RECOVERY_KEY_MODHEX_FORMATTED_LENGTH => true,
        _ => return Err(Errno::EINVAL),
    };

    let mut key = [0; RECOVERY_KEY_MODHEX_RAW_LENGTH];
    let mut decode = || {
        for (i, b) in key.iter_mut().enumerate() {
            let mut k = i * 2;
            if dashes {
                k += i / 4;
                if i > 0 && i % 4 == 0 && password[k - 1] != b'-' {
                    return None;
                }
            }
            *b = decode_modhex_char(password[k])? << 4 | decode_modhex_char(password[k + 1])?;
        }
        Some(())
    };
    let r = decode()
        .ok_or(Errno::EINVAL)
        .map(|()| format_recovery_key(&key));
    explicit_bzero_safe(&mut key);
    r
}

/// A new random key, formatted. The caller erases it after use.
pub fn make_recovery_key() -> Result<String> {
    let mut key = [0; RECOVERY_KEY_MODHEX_RAW_LENGTH];
    crypto_random_bytes(&mut key)?;
    let formatted = format_recovery_key(&key);
    explicit_bzero_safe(&mut key);
    Ok(formatted)
}

#[cfg(test)]
#[path = "tests/recovery_key.rs"]
mod tests;
