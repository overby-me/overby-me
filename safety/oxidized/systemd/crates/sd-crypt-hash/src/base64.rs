//! The alphabet of crypt(3), and numbers in it with the lowest bits first.

pub const ALPHABET: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

pub fn push_digit(out: &mut String, value: u32) {
    out.push(char::from(ALPHABET[value as usize & 0x3f]));
}

/// The lowest `6 * digits` bits.
pub fn push_number(out: &mut String, mut value: u32, digits: usize) {
    for _ in 0..digits {
        push_digit(out, value);
        value >>= 6;
    }
}

pub fn push_bytes(out: &mut String, bytes: &[u8]) {
    for group in bytes.chunks(3) {
        let value = group.iter().rfold(0, |value, b| value << 8 | u32::from(*b));
        push_number(out, value, (group.len() * 8).div_ceil(6));
    }
}

pub fn digit(c: u8) -> Option<u32> {
    let value = match c {
        b'.'..=b'9' => c - b'.',
        b'A'..=b'Z' => c - b'A' + 12,
        b'a'..=b'z' => c - b'a' + 38,
        _ => return None,
    };
    Some(value.into())
}

/// The inverse of [`push_bytes()`]. `None` if a character or the length is wrong, or if bits are set that belong to no
/// byte.
pub fn bytes(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    for group in text.chunks(4) {
        if group.len() == 1 {
            return None;
        }
        let mut value = 0;
        for (i, c) in group.iter().enumerate() {
            value |= digit(*c)? << (6 * i);
        }
        let n = group.len() * 6 / 8;
        if value >> (8 * n) != 0 {
            return None;
        }
        out.extend_from_slice(&value.to_le_bytes()[..n]);
    }
    Some(out)
}

#[cfg(test)]
#[path = "tests/base64.rs"]
mod tests;
