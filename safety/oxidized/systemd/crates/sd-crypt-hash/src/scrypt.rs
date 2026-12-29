//! The method `$7$`, after `lib/crypt-scrypt.c` of libxcrypt.

use sd_basic::{Errno, Result};

use crate::base64::{push_bytes, push_number};
use crate::yescrypt;

/// The prefix and the parameters: a digit and two numbers of five digits.
const PARAMETERS: usize = 3 + 1 + 5 * 2;

/// Whatever follows a `$` in the salt may be anything.
fn salt_is_valid(setting: &str) -> bool {
    let bytes = setting.as_bytes();
    bytes
        .iter()
        .enumerate()
        .skip(PARAMETERS)
        .find(|(_, c)| !matches!(c, b'.'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'$'))
        .is_none_or(|(i, _)| bytes[i - 1] == b'$')
}

pub fn crypt(password: &[u8], setting: &str) -> Result<String> {
    yescrypt::check_length(setting)?;
    if !salt_is_valid(setting) {
        return Err(Errno::EINVAL);
    }
    yescrypt::crypt(password, setting)
}

pub fn gensalt(count: u64, random: &[u8]) -> Result<String> {
    let random = &random[..random.len().min(64)];
    if !matches!(count, 0 | 6..=11) || random.len() < 16 {
        return Err(Errno::EINVAL);
    }
    // 32 KiB for the blocks times 2^14 are 64 MiB.
    let n_log2 = if count == 0 { 7 } else { count } + 7;
    let (r, p) = (32, 1);
    let mut out = String::from("$7$");
    push_number(&mut out, n_log2 as u32, 1);
    push_number(&mut out, r, 5);
    push_number(&mut out, p, 5);
    push_bytes(&mut out, random);
    Ok(out)
}
