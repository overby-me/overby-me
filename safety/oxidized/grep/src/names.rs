//! Names of files as `String`, although they can have any bytes: one that is not UTF-8 becomes a character of its own that stands
//! for it. The ports of grep, gzip, xz and tar have the same copy of this file.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::OnceLock;

/// The last characters of the last private plane, which nobody has given a meaning.
const RAW: u32 = 0x10_FF00;

pub fn decode(bytes: &[u8]) -> String {
    // Only characters that start with this byte can be from the last plane.
    if let Ok(text) = str::from_utf8(bytes)
        && !bytes.contains(&0xf4)
    {
        return text.to_string();
    }
    let stand_in = |byte: &u8| char::from_u32(RAW + u32::from(*byte));
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            if u32::from(c) < RAW {
                text.push(c);
            } else {
                // Written by somebody after all, so it has to be told from a stand-in.
                let bytes = c.encode_utf8(&mut [0; 4]).as_bytes().to_vec();
                text.extend(bytes.iter().filter_map(stand_in));
            }
        }
        text.extend(chunk.invalid().iter().filter_map(stand_in));
    }
    text
}

/// The same for the content of a file: in a locale without UTF-8 each byte beyond ASCII is a character by itself.
#[allow(dead_code, reason = "not all ports need it")]
pub fn decode_content(bytes: &[u8]) -> String {
    if is_utf8_locale() || bytes.is_ascii() {
        return decode(bytes);
    }
    let stand_in = |byte: &u8| match *byte {
        byte @ 0..0x80 => Some(char::from(byte)),
        byte => char::from_u32(RAW + u32::from(byte)),
    };
    bytes.iter().filter_map(stand_in).collect()
}

pub fn encode(text: &str) -> Vec<u8> {
    if !text.as_bytes().contains(&0xf4) {
        return text.as_bytes().to_vec();
    }
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        match u32::from(c).checked_sub(RAW) {
            Some(byte @ 0x80..=0xff) => bytes.push(byte as u8),
            _ => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    bytes
}

pub fn to_path(name: &str) -> PathBuf {
    OsString::from_vec(encode(name)).into()
}

pub fn from_os(name: impl AsRef<OsStr>) -> String {
    decode(name.as_ref().as_bytes())
}

/// For messages and lists: a `?` for what would not show, or do something to the terminal.
#[allow(dead_code, reason = "not all ports need it")]
pub fn printable(name: &str) -> String {
    let is_shown = |c: char| !c.is_control() && u32::from(c) < RAW;
    name.chars()
        .map(|c| if is_shown(c) { c } else { '?' })
        .collect()
}

/// Whether it was something else than UTF-8.
#[allow(dead_code, reason = "not all ports need it")]
pub fn has_raw_bytes(text: &str) -> bool {
    text.as_bytes().contains(&0xf4) && text.chars().any(|c| u32::from(c) >= RAW)
}

/// By the variable that decides, which is the first of these three with a value.
#[allow(dead_code, reason = "not all ports need it")]
pub fn is_utf8_locale() -> bool {
    static IS_UTF8: OnceLock<bool> = OnceLock::new();
    *IS_UTF8.get_or_init(|| {
        let mut values = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .filter_map(std::env::var_os);
        values.find(|value| !value.is_empty()).is_some_and(|value| {
            let value = value.to_string_lossy().to_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
    })
}

/// The arguments of the program.
pub fn arguments() -> impl Iterator<Item = String> {
    std::env::args_os().map(from_os)
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn keeps_any_bytes() {
        let bytes: Vec<u8> = (0..=255).chain("é\u{10FFFD}".bytes()).collect();
        assert_eq!(encode(&decode(&bytes)), bytes);
        assert_eq!(decode("é".as_bytes()), "é");
    }
}
