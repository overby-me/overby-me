//! The methods `$y$`, `$gy$` and `$sm3y$`, and the settings of these and of `$7$`: `lib/alg-yescrypt-common.c`,
//! `crypt-yescrypt.c`, `crypt-gost-yescrypt.c` and `crypt-sm3-yescrypt.c` of libxcrypt.

use std::slice::Iter;

use sd_basic::{Errno, Result};

use crate::OUTPUT_SIZE;
use crate::base64::{bytes, digit, push_bytes, push_digit};
use crate::hash::{digest, hmac};
use crate::sm3::Sm3;
use crate::streebog::Streebog256;
use crate::yescrypt_kdf::{DEFAULT_FLAGS, Parameters, yescrypt_kdf};

/// The digits of a hash with the `$` before.
const HASH: usize = 1 + 43;

/// Salts are up to 64 bytes.
const MAX_SALT: usize = 64;

/// The numbers of the settings: small ones are one digit, and the first digit says how many follow.
struct Digits {
    /// Which first digits have this many further ones.
    start: u32,
    end: u32,
    further: u32,
}

impl Digits {
    const FIRST: Self = Self {
        start: 0,
        end: 47,
        further: 0,
    };

    /// How many numbers there are with these first digits.
    fn count(&self) -> u32 {
        (self.end + 1 - self.start) << (6 * self.further)
    }

    fn next(&self) -> Self {
        let start = self.end + 1;
        Self {
            start,
            end: start + (62 - self.end) / 2,
            further: self.further + 1,
        }
    }
}

fn push_uint32(out: &mut String, value: u32, min: u32) {
    let mut value = value - min;
    let mut digits = Digits::FIRST;
    while value >= digits.count() {
        value -= digits.count();
        digits = digits.next();
    }
    push_digit(out, digits.start + (value >> (6 * digits.further)));
    for i in (0..digits.further).rev() {
        push_digit(out, value >> (6 * i));
    }
}

fn uint32(text: &mut Iter<u8>, min: u32) -> Option<u32> {
    let mut next = || text.next().and_then(|c| digit(*c));
    let first = next()?;
    let mut value = min;
    let mut digits = Digits::FIRST;
    while first > digits.end {
        value = value.wrapping_add(digits.count());
        digits = digits.next();
    }
    value = value.wrapping_add((first - digits.start) << (6 * digits.further));
    for i in (0..digits.further).rev() {
        value = value.wrapping_add(next()? << (6 * i));
    }
    Some(value)
}

/// The lowest digit first.
fn uint30(text: &mut Iter<u8>) -> Option<u32> {
    (0..5).try_fold(0, |value, i| Some(value | digit(*text.next()?)? << (6 * i)))
}

fn power_of_two(log2: u32) -> Option<u64> {
    1u64.checked_shl(log2)
}

fn parse_scrypt(text: &mut Iter<u8>) -> Option<Parameters> {
    Some(Parameters {
        flags: 0,
        n: power_of_two(digit(*text.next()?)?).filter(|n| *n > 1)?,
        r: uint30(text)?,
        p: uint30(text)?,
        t: 0,
    })
}

/// Up to the `$` before the salt.
fn parse_yescrypt(text: &mut Iter<u8>) -> Option<Parameters> {
    let flavor = uint32(text, 0)?;
    let flags = match flavor {
        0 | 1 => flavor,
        2..=0x101 => 2 + ((flavor - 2) << 2),
        _ => return None,
    };
    let mut parameters = Parameters {
        flags,
        n: power_of_two(uint32(text, 1)?)?,
        r: uint32(text, 1)?,
        p: 1,
        t: 0,
    };
    if !text.as_slice().starts_with(b"$") {
        let have = uint32(text, 1)?;
        if have & 1 != 0 {
            parameters.p = uint32(text, 2)?;
        }
        if have & 2 != 0 {
            parameters.t = uint32(text, 1)?;
        }
        // The next two are upgraded hashes and a ROM, which nothing supports.
        if have & (4 | 8) != 0 {
            return None;
        }
    }
    text.next().filter(|c| **c == b'$')?;
    Some(parameters)
}

/// A setting without the hash that may follow the last `$`.
struct Setting<'a> {
    text: &'a str,
    parameters: Parameters,
    salt: Vec<u8>,
}

impl<'a> Setting<'a> {
    fn parse(setting: &'a str) -> Option<Self> {
        let body = setting.strip_prefix('$')?;
        let (method, body) = body.split_once('$')?;
        let mut text = body.as_bytes().iter();
        let parameters = if method == "7" {
            parse_scrypt(&mut text)?
        } else {
            parse_yescrypt(&mut text)?
        };
        let start = setting.len() - text.as_slice().len();
        let salt = text.as_slice();
        let salt = salt
            .iter()
            .rposition(|c| *c == b'$')
            .map_or(salt, |end| &salt[..end]);
        Some(Self {
            text: &setting[..start + salt.len()],
            parameters,
            salt: if method == "7" {
                salt.into()
            } else {
                bytes(salt).filter(|salt| salt.len() <= MAX_SALT)?
            },
        })
    }

    fn hash(&self, password: &[u8]) -> Result<[u8; 32]> {
        // The same error if there is not enough memory, as in libxcrypt.
        yescrypt_kdf(password, &self.salt, &self.parameters).map_err(|_e| Errno::EINVAL)
    }

    fn with(&self, hash: &[u8; 32]) -> String {
        let mut out = format!("{}$", self.text);
        push_bytes(&mut out, hash);
        out
    }
}

/// `ERANGE` if there would be no room for the hash in the buffer of libxcrypt.
pub fn check_length(setting: &str) -> Result {
    if setting.len() + HASH < OUTPUT_SIZE {
        Ok(())
    } else {
        Err(Errno::ERANGE)
    }
}

/// Also for `$7$`.
pub fn crypt(password: &[u8], setting: &str) -> Result<String> {
    check_length(setting)?;
    let setting = Setting::parse(setting).ok_or(Errno::EINVAL)?;
    Ok(setting.with(&setting.hash(password)?))
}

// An HMAC of what yescrypt gives, so that the hash is as strong as the stronger one of both.

pub fn crypt_gost(password: &[u8], text: &str) -> Result<String> {
    check_length(text)?;
    let setting = Setting::parse(text).ok_or(Errno::EINVAL)?;
    let key = digest::<Streebog256>(&[password]);
    let key = hmac::<Streebog256>(&key, setting.text.as_bytes());
    Ok(setting.with(&hmac::<Streebog256>(&key, &setting.hash(password)?)))
}

pub fn crypt_sm3(password: &[u8], text: &str) -> Result<String> {
    check_length(text)?;
    let setting = Setting::parse(text).ok_or(Errno::EINVAL)?;
    // libxcrypt gives the arguments of the HMAC in the wrong order, so key and message are swapped, and it
    // forgets that the prefix is longer than `$gy$`.
    let signed = &setting.text.as_bytes()[..setting.text.len() - 2];
    let message = hmac::<Sm3>(signed, &digest::<Sm3>(&[password]));
    Ok(setting.with(&hmac::<Sm3>(&setting.hash(password)?, &message)))
}

pub fn gensalt(prefix: &str, count: u64, random: &[u8]) -> Result<String> {
    let random = &random[..random.len().min(MAX_SALT)];
    if random.len() < 16 {
        return Err(Errno::EINVAL);
    }
    // Blocks of 1 KiB up to 2 MiB, and of 4 KiB above. The default needs 16 MiB.
    let (r, n_log2) = match count {
        0 => (32, 12),
        1 | 2 => (8, count + 9),
        3..=11 => (32, count + 7),
        _ => return Err(Errno::EINVAL),
    };
    let mut out = String::from(prefix);
    push_uint32(&mut out, 2 + (DEFAULT_FLAGS >> 2), 0);
    push_uint32(&mut out, n_log2 as u32, 1);
    push_uint32(&mut out, r, 1);
    out.push('$');
    push_bytes(&mut out, random);
    Ok(out)
}

#[cfg(test)]
#[path = "tests/yescrypt.rs"]
mod tests;
