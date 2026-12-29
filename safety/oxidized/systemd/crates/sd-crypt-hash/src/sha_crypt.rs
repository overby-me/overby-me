//! The methods that repeat a digest thousands of times: `lib/crypt-sha256.c`, `crypt-sha512.c`, `crypt-sm3.c`,
//! `crypt-md5.c` and `util-gensalt-sha.c` of libxcrypt.

use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::{Errno, Result};
use sha2::{Sha256, Sha512};

use crate::base64::{push_bytes, push_number};
use crate::hash::{Hash, digest};
use crate::md5::Md5;
use crate::sm3::Sm3;

const DEFAULT_ROUNDS: u64 = 5000;
const MIN_ROUNDS: u64 = 1000;
const MAX_ROUNDS: u64 = 999_999_999;

const MAX_SALT: usize = 16;
const MAX_SALT_MD5: usize = 8;

/// The order of the bytes of a digest in the text.
const ORDER_32: [[usize; 3]; 10] = [
    [20, 10, 0],
    [11, 1, 21],
    [2, 22, 12],
    [23, 13, 3],
    [14, 4, 24],
    [5, 25, 15],
    [26, 16, 6],
    [17, 7, 27],
    [8, 28, 18],
    [29, 19, 9],
];

const ORDER_64: [[usize; 3]; 21] = [
    [42, 21, 0],
    [1, 43, 22],
    [23, 2, 44],
    [45, 24, 3],
    [4, 46, 25],
    [26, 5, 47],
    [48, 27, 6],
    [7, 49, 28],
    [29, 8, 50],
    [51, 30, 9],
    [10, 52, 31],
    [32, 11, 53],
    [54, 33, 12],
    [13, 55, 34],
    [35, 14, 56],
    [57, 36, 15],
    [16, 58, 37],
    [38, 17, 59],
    [60, 39, 18],
    [19, 61, 40],
    [41, 20, 62],
];

const ORDER_16: [[usize; 3]; 5] = [[12, 6, 0], [13, 7, 1], [14, 8, 2], [15, 9, 3], [5, 10, 4]];

fn push_digest(out: &mut String, digest: &[u8], order: &[[usize; 3]], rest: &[usize]) {
    for group in order {
        push_bytes(out, &group.map(|i| digest[i]));
    }
    let mut last = [0; 3];
    for (byte, i) in last.iter_mut().zip(rest) {
        *byte = digest[*i];
    }
    push_bytes(out, &last[..rest.len()]);
}

pub fn crypt_sha256(password: &[u8], setting: &str) -> Result<String> {
    crypt::<Sha256>("$5$", password, setting, &ORDER_32, &[30, 31])
}

pub fn crypt_sm3(password: &[u8], setting: &str) -> Result<String> {
    crypt::<Sm3>("$sm3$", password, setting, &ORDER_32, &[30, 31])
}

pub fn crypt_sha512(password: &[u8], setting: &str) -> Result<String> {
    crypt::<Sha512>("$6$", password, setting, &ORDER_64, &[63])
}

/// The bytes over and over again, until there are `len`.
fn repeat<H: Hash>(hash: &mut H, bytes: &[u8], mut len: usize) {
    while len > bytes.len() {
        hash.update(bytes);
        len -= bytes.len();
    }
    hash.update(&bytes[..len]);
}

/// The rounds, if the setting names any, and what follows them.
fn parse_rounds(setting: &str) -> Result<(Option<u64>, &str)> {
    let Some(rest) = setting.strip_prefix("rounds=") else {
        return Ok((None, setting));
    };
    // No other spelling of the same number is allowed, since the number is a part of the result.
    let (number, rest) = rest.split_once('$').ok_or(Errno::EINVAL)?;
    if number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Errno::EINVAL);
    }
    number
        .parse()
        .ok()
        .filter(|rounds| (MIN_ROUNDS..=MAX_ROUNDS).contains(rounds))
        .map(|rounds| (Some(rounds), rest))
        .ok_or(Errno::EINVAL)
}

fn salt(setting: &str, max: usize) -> &str {
    let end = setting.find('$').unwrap_or(setting.len());
    &setting[..end.min(max)]
}

fn crypt<H: Hash>(
    prefix: &str,
    password: &[u8],
    setting: &str,
    order: &[[usize; 3]],
    rest: &[usize],
) -> Result<String> {
    let setting = setting.strip_prefix(prefix).ok_or(Errno::EINVAL)?;
    let (rounds, setting) = parse_rounds(setting)?;
    let salt = salt(setting, MAX_SALT);

    let mut result = digest::<H>(&[password, salt.as_bytes(), password]);
    let mut hash = H::default();
    hash.update(password);
    hash.update(salt.as_bytes());
    repeat(&mut hash, result.as_ref(), password.len());
    let mut bits = password.len();
    while bits > 0 {
        hash.update(if bits & 1 != 0 {
            result.as_ref()
        } else {
            password
        });
        bits >>= 1;
    }
    result = hash.finish();

    let mut hash = H::default();
    for _ in 0..password.len() {
        hash.update(password);
    }
    let password_digest = hash.finish();
    let mut hash = H::default();
    for _ in 0..16 + usize::from(result.as_ref()[0]) {
        hash.update(salt.as_bytes());
    }
    let salt_digest = hash.finish();

    // Whole sequences, so that every round only has to copy them.
    let mut password_sequence = sequence(password_digest.as_ref(), password.len());
    let salt_sequence = sequence(salt_digest.as_ref(), salt.len());
    for i in 0..rounds.unwrap_or(DEFAULT_ROUNDS) {
        result = round::<H>(i, result.as_ref(), &password_sequence, &salt_sequence);
    }
    explicit_bzero_safe(&mut password_sequence);

    let mut out = String::from(prefix);
    if let Some(rounds) = rounds {
        out += &format!("rounds={rounds}$");
    }
    out += salt;
    out.push('$');
    push_digest(&mut out, result.as_ref(), order, rest);
    Ok(out)
}

fn sequence(bytes: &[u8], len: usize) -> Vec<u8> {
    bytes.iter().copied().cycle().take(len).collect()
}

fn round<H: Hash>(i: u64, result: &[u8], password: &[u8], salt: &[u8]) -> H::Output {
    let (first, last) = if i & 1 != 0 {
        (password, result)
    } else {
        (result, password)
    };
    let salt = if i.is_multiple_of(3) { &[] } else { salt };
    let password = if i.is_multiple_of(7) { &[] } else { password };
    digest::<H>(&[first, salt, password, last])
}

pub fn crypt_md5(password: &[u8], setting: &str) -> Result<String> {
    const PREFIX: &str = "$1$";
    let setting = setting.strip_prefix(PREFIX).ok_or(Errno::EINVAL)?;
    let salt = salt(setting, MAX_SALT_MD5);

    let mut result = digest::<Md5>(&[password, salt.as_bytes(), password]);
    let mut hash = Md5::default();
    hash.update(password);
    hash.update(PREFIX.as_bytes());
    hash.update(salt.as_bytes());
    repeat(&mut hash, &result, password.len());
    // The first implementation has done it like this, probably by mistake.
    let mut bits = password.len();
    while bits > 0 {
        hash.update(if bits & 1 != 0 { &[0] } else { &password[..1] });
        bits >>= 1;
    }
    result = Hash::finish(hash);
    for i in 0..1000 {
        result = round::<Md5>(i, &result, password, salt.as_bytes());
    }

    let mut out = format!("{PREFIX}{salt}$");
    push_digest(&mut out, &result, &ORDER_16, &[11]);
    Ok(out)
}

pub fn gensalt(prefix: &str, count: u64, random: &[u8]) -> Result<String> {
    let mut out = String::from(prefix);
    let rounds = if count == 0 {
        DEFAULT_ROUNDS
    } else {
        count.clamp(MIN_ROUNDS, MAX_ROUNDS)
    };
    if rounds != DEFAULT_ROUNDS {
        out += &format!("rounds={rounds}$");
    }
    push_salt(out, random, MAX_SALT)
}

pub fn gensalt_md5(count: u64, random: &[u8]) -> Result<String> {
    if count != 0 {
        return Err(Errno::EINVAL);
    }
    push_salt("$1$".into(), random, MAX_SALT_MD5)
}

fn push_salt(mut out: String, random: &[u8], max: usize) -> Result<String> {
    if random.len() < 3 {
        return Err(Errno::EINVAL);
    }
    // libxcrypt leaves out the group that ends with the last byte.
    let usable = &random[..random.len() - 1];
    for group in usable.as_chunks::<3>().0.iter().take(max / 4) {
        let [a, b, c] = group.map(u32::from);
        push_number(&mut out, a | b << 8 | c << 16, 4);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "tests/sha_crypt.rs"]
mod tests;
