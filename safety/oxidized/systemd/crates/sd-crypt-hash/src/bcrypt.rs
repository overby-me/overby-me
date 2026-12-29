//! bcrypt, after `lib/crypt-bcrypt.c` of libxcrypt, which is in the public domain.

use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::{Errno, Result};

use crate::blowfish::{P, S};
use crate::memory::erase;

const ALPHABET: &[u8; 64] = b"./ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// "OrpheanBeholderScryDoubt"
const TEXT: [[u32; 2]; 3] = [
    [0x4f727068, 0x65616e42],
    [0x65686f6c, 0x64657253],
    [0x63727944, 0x6f756274],
];

/// Costs, twice a digit.
const COSTS: std::ops::Range<usize> = 4..6;
/// The salt starts after the costs, and the hash after the salt.
const SALT: usize = 7;
const HASH: usize = SALT + 22;

/// Digits of 6 bits with the highest bits first.
fn encode(out: &mut String, bytes: &[u8]) {
    for group in bytes.chunks(3) {
        let mut padded = [0; 4];
        padded[1..=group.len()].copy_from_slice(group);
        let value = u32::from_be_bytes(padded);
        for i in 0..=group.len() {
            let digit = value >> (18 - 6 * i) & 0x3f;
            out.push(char::from(ALPHABET[digit as usize]));
        }
    }
}

/// The salt, and its last digit without the bits that belong to no byte.
fn decode_salt(text: &[u8; HASH - SALT]) -> Option<([u32; 4], char)> {
    let (mut value, mut last) = (0u128, 0);
    for (i, c) in text.iter().enumerate() {
        last = ALPHABET.iter().position(|a| a == c)?;
        if i < text.len() - 1 {
            value = value << 6 | last as u128;
        }
    }
    value = value << 2 | (last as u128 >> 4);
    let words = [96, 64, 32, 0].map(|shift| (value >> shift) as u32);
    Some((words, char::from(ALPHABET[last & 0x30])))
}

struct Blowfish {
    p: [u32; 18],
    s: Box<[[u32; 256]; 4]>,
}

impl Blowfish {
    fn encrypt(&self, [mut l, mut r]: [u32; 2]) -> [u32; 2] {
        let f = |x: u32| {
            let [a, b, c, d] = x.to_be_bytes().map(usize::from);
            (self.s[0][a].wrapping_add(self.s[1][b]) ^ self.s[2][c]).wrapping_add(self.s[3][d])
        };
        for [even, odd] in self.p[..16].as_chunks().0 {
            l ^= even;
            r ^= f(l) ^ odd;
            l ^= f(r);
        }
        [r ^ self.p[17], l ^ self.p[16]]
    }

    /// Replaces all subkeys by what comes out of the encryption of the ones before.
    fn expand(&mut self, salt: Option<&[u32; 4]>) {
        let mut text = [0; 2];
        for i in 0..self.p.len() / 2 {
            if let Some(salt) = salt {
                text = [text[0] ^ salt[i % 2 * 2], text[1] ^ salt[i % 2 * 2 + 1]];
            }
            text = self.encrypt(text);
            self.p[2 * i..2 * i + 2].copy_from_slice(&text);
        }
        for i in 0..self.s.len() {
            for j in 0..self.s[i].len() / 2 {
                if let Some(salt) = salt {
                    // There are nine pairs of `p`.
                    let k = (j + 1) % 2 * 2;
                    text = [text[0] ^ salt[k], text[1] ^ salt[k + 1]];
                }
                text = self.encrypt(text);
                self.s[i][2 * j..2 * j + 2].copy_from_slice(&text);
            }
        }
    }

    fn mix(&mut self, words: &[u32]) {
        for (p, word) in self.p.iter_mut().zip(words.iter().cycle()) {
            *p ^= word;
        }
    }
}

impl Drop for Blowfish {
    fn drop(&mut self) {
        erase(self.s.as_mut_slice());
    }
}

/// The key, and a mask for the first subkey.
///
/// An old implementation has sign-extended the characters, which `$2x$` repeats. With it several passwords have the
/// hash that another password has with the right method. `$2a$` can come from both, so it differs from the right
/// method for these passwords, and none of the others matches.
fn expand_key(password: &[u8], variant: u8) -> ([u32; 18], u32) {
    let mut bytes = password.iter().chain(&[0]).cycle();
    let (mut right, mut wrong) = ([0; 18], [0; 18]);
    // No branches on the password.
    let (mut sign, mut difference) = (0, 0);
    for (right, wrong) in right.iter_mut().zip(&mut wrong) {
        for j in 0..4 {
            let byte = bytes.next().copied().unwrap_or(0);
            *right = *right << 8 | u32::from(byte);
            *wrong = *wrong << 8 | byte.cast_signed() as u32;
            // Nothing is overwritten by the first character of a word.
            if j > 0 {
                sign |= *wrong & 0x80;
            }
        }
        difference |= *right ^ *wrong;
    }
    let same = u32::from(difference == 0);
    let mask = (u32::from(variant == b'a') & same & sign >> 7) << 16;
    (if variant == b'x' { wrong } else { right }, mask)
}

pub fn crypt(password: &[u8], setting: &str) -> Result<String> {
    let bytes = setting.as_bytes();
    let (Some(costs), Some(b'$'), Some(salt)) = (
        setting.get(COSTS),
        bytes.get(COSTS.end),
        bytes.get(SALT..HASH).and_then(<[u8]>::as_array),
    ) else {
        return Err(Errno::EINVAL);
    };
    // Exactly two digits, and no sign.
    let costs: u32 = costs.parse().map_err(|_e| Errno::EINVAL)?;
    if !bytes[COSTS.start].is_ascii_digit() || !(4..=31).contains(&costs) {
        return Err(Errno::EINVAL);
    }
    let (salt, last) = decode_salt(salt).ok_or(Errno::EINVAL)?;

    let (key, mask) = expand_key(password, bytes[2]);
    let mut blowfish = Blowfish {
        p: P,
        s: Box::new(S),
    };
    blowfish.mix(&key);
    blowfish.p[0] ^= mask;
    blowfish.expand(Some(&salt));
    for _ in 0..1u32 << costs {
        blowfish.mix(&key);
        blowfish.expand(None);
        blowfish.mix(&salt);
        blowfish.expand(None);
    }

    let mut result = [0; 24];
    for (bytes, text) in result.as_chunks_mut::<8>().0.iter_mut().zip(TEXT) {
        let [l, r] = (0..64).fold(text, |text, _| blowfish.encrypt(text));
        *bytes = (u64::from(l) << 32 | u64::from(r)).to_be_bytes();
    }
    let mut out = String::from(&setting[..HASH - 1]);
    out.push(last);
    // The first implementation has left out the last byte.
    encode(&mut out, &result[..23]);
    explicit_bzero_safe(&mut result);
    Ok(out)
}

pub fn gensalt(variant: char, count: u64, random: &[u8]) -> Result<String> {
    let costs = if count == 0 { 5 } else { count };
    let random = random.get(..16).ok_or(Errno::EINVAL)?;
    if !(4..=31).contains(&costs) {
        return Err(Errno::EINVAL);
    }
    let mut out = format!("$2{variant}${costs:02}$");
    encode(&mut out, random);
    Ok(out)
}

#[cfg(test)]
#[path = "tests/bcrypt.rs"]
mod tests;
