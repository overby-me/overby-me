//! Text of any encoding as a `String`: UTF-8 as it is, and each byte that is not UTF-8 as a character of its own that stands for
//! it. What is not changed is written as it was read.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

/// The last characters of the last private plane, which nobody has given a meaning.
const RAW: u32 = 0x10FF00;

/// The character for a byte, as in `\xE9`.
pub fn raw_char(byte: u8) -> char {
    if byte < 0x80 {
        char::from(byte)
    } else {
        char::from_u32(RAW + u32::from(byte)).unwrap_or('\u{FFFD}')
    }
}

pub fn decode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(chunk.invalid().iter().map(|&byte| raw_char(byte)));
    }
    text
}

pub fn encode(text: &str) -> Vec<u8> {
    if !text.contains(|c: char| u32::from(c) > RAW) {
        return text.as_bytes().to_vec();
    }
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        match u32::from(c).checked_sub(RAW) {
            Some(byte) if byte >= 0x80 => bytes.push(byte as u8),
            _ => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    bytes
}

/// For names of files and commands.
pub fn to_os(text: &str) -> OsString {
    OsString::from_vec(encode(text))
}
