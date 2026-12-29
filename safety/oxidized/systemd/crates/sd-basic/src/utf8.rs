//! Validation is stricter than Rust's: noncharacters and embedded NUL bytes are refused too.

use crate::hexdecoct::hexchar;
use crate::{Errno, Result};

pub const UTF8_REPLACEMENT_CHARACTER: &str = "\u{fffd}";
pub const UTF8_BYTE_ORDER_MARK: &str = "\u{feff}";

pub fn unichar_is_valid(ch: u32) -> bool {
    ch < 0x110000
        && ch & 0xFFFF_F800 != 0xD800
        && !(0xFDD0..=0xFDEF).contains(&ch)
        && ch & 0xFFFE != 0xFFFE
}

fn unichar_is_control(ch: u32) -> bool {
    (ch < 0x20 && ch != 0x09 && ch != 0x0a) || (0x7F..=0x9F).contains(&ch)
}

fn utf8_encoded_expected_len(c: u8) -> usize {
    match c {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        0xf8..=0xfb => 5,
        0xfc..=0xfd => 6,
        _ => 0,
    }
}

/// Decodes the first character, returning it with its encoded length. Accepts overlong forms.
pub fn utf8_encoded_to_unichar(s: &[u8]) -> Result<(u32, usize)> {
    let first = u32::from(*s.first().unwrap_or(&0));
    let len = utf8_encoded_expected_len(first as u8);
    let mut c = match len {
        1 => return Ok((first, 1)),
        2 => first & 0x1f,
        3 => first & 0x0f,
        4 => first & 0x07,
        5 => first & 0x03,
        6 => first & 0x01,
        _ => return Err(Errno::EINVAL),
    };
    for i in 1..len {
        let b = u32::from(*s.get(i).unwrap_or(&0));
        if b & 0xc0 != 0x80 {
            return Err(Errno::EINVAL);
        }
        c = c << 6 | b & 0x3f;
    }
    Ok((c, len))
}

fn utf8_unichar_to_encoded_len(c: u32) -> usize {
    match c {
        0..0x80 => 1,
        0x80..0x800 => 2,
        0x800..0x10000 => 3,
        0x10000..0x200000 => 4,
        0x200000..0x4000000 => 5,
        _ => 6,
    }
}

/// Validates the first character and returns its encoded length. An empty slice is `EINVAL`.
pub fn utf8_encoded_valid_unichar(s: &[u8]) -> Result<usize> {
    let len = utf8_encoded_expected_len(*s.first().ok_or(Errno::EINVAL)?);
    if len == 0 || len > s.len() {
        return Err(Errno::EINVAL);
    }
    if len == 1 {
        return Ok(1);
    }
    if s[..len].iter().any(|b| b & 0x80 != 0x80) {
        return Err(Errno::EINVAL);
    }
    let (c, _) = utf8_encoded_to_unichar(s)?;
    if utf8_unichar_to_encoded_len(c) != len || !unichar_is_valid(c) {
        return Err(Errno::EINVAL);
    }
    Ok(len)
}

pub fn utf8_is_printable_newline(s: impl AsRef<[u8]>, allow_newline: bool) -> bool {
    let mut p = s.as_ref();
    while !p.is_empty() {
        let Ok(len) = utf8_encoded_valid_unichar(p) else {
            return false;
        };
        let Ok((c, _)) = utf8_encoded_to_unichar(p) else {
            return false;
        };
        if unichar_is_control(c) || (!allow_newline && c == 0x0a) {
            return false;
        }
        p = &p[len..];
    }
    true
}

pub fn utf8_is_printable(s: impl AsRef<[u8]>) -> bool {
    utf8_is_printable_newline(s, true)
}

/// False for embedded NUL bytes and noncharacters, even if the input is a `&str`.
pub fn utf8_is_valid(s: impl AsRef<[u8]>) -> bool {
    let mut p = s.as_ref();
    while !p.is_empty() {
        if p[0] == 0 {
            return false;
        }
        match utf8_encoded_valid_unichar(p) {
            Ok(len) => p = &p[len..],
            Err(_) => return false,
        }
    }
    true
}

pub fn ascii_is_valid(s: impl AsRef<[u8]>) -> bool {
    s.as_ref().iter().all(|b| (1..128).contains(b))
}

pub fn utf8_escape_invalid(s: impl AsRef<[u8]>) -> String {
    let mut p = s.as_ref();
    let mut out = Vec::with_capacity(p.len());
    while !p.is_empty() {
        match utf8_encoded_valid_unichar(p) {
            Ok(len) => {
                out.extend_from_slice(&p[..len]);
                p = &p[len..];
            }
            Err(_) => {
                out.extend_from_slice(UTF8_REPLACEMENT_CHARACTER.as_bytes());
                p = &p[1..];
            }
        }
    }
    into_string(out)
}

/// For output assembled from validated pieces.
pub(crate) fn into_string(v: Vec<u8>) -> String {
    String::from_utf8(v).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `usize::MAX` columns means unlimited.
pub fn utf8_escape_non_printable_full(
    s: impl AsRef<[u8]>,
    console_width: usize,
    force_ellipsis: bool,
) -> String {
    if console_width == 0 {
        return String::new();
    }

    let mut p = s.as_ref();
    let mut out: Vec<u8> = Vec::with_capacity(p.len());
    let mut n = 0;
    let mut prev = 0;

    let truncated = 'scan: loop {
        let saved = out.len();
        if p.is_empty() {
            break 'scan force_ellipsis;
        }
        match utf8_encoded_valid_unichar(p) {
            Ok(len) if utf8_is_printable(&p[..len]) => {
                let w = utf8_char_console_width(p).unwrap_or(1);
                if n + w > console_width {
                    break 'scan true;
                }
                out.extend_from_slice(&p[..len]);
                p = &p[len..];
                n += w;
            }
            Ok(len) => {
                for b in &p[..len] {
                    if n + 4 > console_width {
                        break 'scan true;
                    }
                    out.extend_from_slice(b"\\x");
                    out.push(hexchar(b >> 4));
                    out.push(hexchar(*b));
                    n += 4;
                }
                p = &p[len..];
            }
            Err(_) => {
                if n + 1 > console_width {
                    break 'scan true;
                }
                out.extend_from_slice(UTF8_REPLACEMENT_CHARACTER.as_bytes());
                p = &p[1..];
                n += 1;
            }
        }
        prev = saved;
    };

    if truncated {
        if n + 1 > console_width {
            out.truncate(prev);
        }
        out.extend_from_slice("…".as_bytes());
    }
    into_string(out)
}

pub fn utf8_escape_non_printable(s: impl AsRef<[u8]>) -> String {
    utf8_escape_non_printable_full(s, usize::MAX, false)
}

pub fn utf8_to_ascii(s: impl AsRef<[u8]>, replacement: char) -> Result<String> {
    let mut p = s.as_ref();
    let mut out = String::with_capacity(p.len());
    while !p.is_empty() {
        let len = utf8_encoded_valid_unichar(p)?;
        out.push(if len == 1 { p[0] as char } else { replacement });
        p = &p[len..];
    }
    Ok(out)
}

/// Encodes without validating, i.e. surrogates and noncharacters too. Nothing beyond 21 bits.
pub fn utf8_encode_unichar(out: &mut Vec<u8>, g: u32) -> usize {
    match g {
        0..0x80 => {
            out.push(g as u8);
            1
        }
        0x80..0x800 => {
            out.extend([0xc0 | (g >> 6) as u8, 0x80 | (g & 0x3f) as u8]);
            2
        }
        0x800..0x10000 => {
            out.extend([
                0xe0 | (g >> 12) as u8,
                0x80 | (g >> 6 & 0x3f) as u8,
                0x80 | (g & 0x3f) as u8,
            ]);
            3
        }
        0x10000..0x200000 => {
            out.extend([
                0xf0 | (g >> 18) as u8,
                0x80 | (g >> 12 & 0x3f) as u8,
                0x80 | (g >> 6 & 0x3f) as u8,
                0x80 | (g & 0x3f) as u8,
            ]);
            4
        }
        _ => 0,
    }
}

pub fn utf16_is_surrogate(c: u32) -> bool {
    (0xd800..=0xdfff).contains(&c)
}

pub fn utf16_is_trailing_surrogate(c: u32) -> bool {
    (0xdc00..=0xdfff).contains(&c)
}

/// Little-endian input. Unpaired surrogates and a trailing odd byte are dropped.
pub fn utf16_to_utf8(s: &[u8]) -> String {
    let unit = |i: usize| u32::from(u16::from_le_bytes([s[i], s[i + 1]]));
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i + 1 < s.len() {
        let w1 = unit(i);
        i += 2;
        if !utf16_is_surrogate(w1) {
            utf8_encode_unichar(&mut out, w1);
            continue;
        }
        if utf16_is_trailing_surrogate(w1) {
            continue;
        }
        if i + 1 >= s.len() {
            break;
        }
        let w2 = unit(i);
        if !utf16_is_trailing_surrogate(w2) {
            continue;
        }
        i += 2;
        utf8_encode_unichar(&mut out, ((w1 - 0xd800) << 10) + (w2 - 0xdc00) + 0x10000);
    }
    into_string(out)
}

/// Bytes that are not valid UTF-8 are copied as one unit each, extended like a `char` in C: 0xff becomes 0xffff on x86.
pub fn utf8_to_utf16(s: impl AsRef<[u8]>) -> Vec<u16> {
    let s = s.as_ref();
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let e = utf8_encoded_expected_len(s[i]);
        if e > 1
            && i + e <= s.len()
            && let Ok((c, _)) = utf8_encoded_to_unichar(&s[i..])
        {
            match c {
                0..=0xd7ff | 0xe000..=0xffff => out.push(c as u16),
                0x10000..=0x10ffff => {
                    let c = c - 0x10000;
                    out.push((c >> 10) as u16 + 0xd800);
                    out.push((c & 0x3ff) as u16 + 0xdc00);
                }
                _ => {}
            }
            i += e;
            continue;
        }
        out.push(s[i] as std::ffi::c_char as u16);
        i += 1;
    }
    out
}

/// `None` if the string is not valid UTF-8.
pub fn utf8_n_codepoints(s: impl AsRef<[u8]>) -> Option<usize> {
    let mut p = s.as_ref();
    let mut n = 0;
    while !p.is_empty() {
        p = &p[utf8_encoded_valid_unichar(p).ok()?..];
        n += 1;
    }
    Some(n)
}

/// Sorted intervals of the characters that take two cells, as of Unicode 6.0 like upstream.
const WIDE: &[(u32, u32)] = &[
    (0x1100, 0x115F),
    (0x2329, 0x232A),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x2FFB),
    (0x3000, 0x303E),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x312D),
    (0x3131, 0x318E),
    (0x3190, 0x31BA),
    (0x31C0, 0x31E3),
    (0x31F0, 0x321E),
    (0x3220, 0x3247),
    (0x3250, 0x32FE),
    (0x3300, 0x4DBF),
    (0x4E00, 0xA48C),
    (0xA490, 0xA4C6),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE52),
    (0xFE54, 0xFE66),
    (0xFE68, 0xFE6B),
    (0xFF01, 0xFF60),
    (0xFFE0, 0xFFE6),
    (0x1B000, 0x1B001),
    (0x1F200, 0x1F202),
    (0x1F210, 0x1F23A),
    (0x1F240, 0x1F248),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F567),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

pub fn unichar_iswide(c: u32) -> bool {
    let i = WIDE.partition_point(|(_, end)| *end < c);
    WIDE.get(i).is_some_and(|(start, _)| *start <= c)
}

pub fn unichar_console_width(c: u32) -> usize {
    if c == 0x09 {
        8
    } else if unichar_iswide(c) {
        2
    } else {
        1
    }
}

/// The width of the first character.
pub fn utf8_char_console_width(s: &[u8]) -> Result<usize> {
    utf8_encoded_valid_unichar(s)?;
    Ok(unichar_console_width(utf8_encoded_to_unichar(s)?.0))
}

/// `None` if the string is not valid UTF-8.
pub fn utf8_console_width(s: impl AsRef<[u8]>) -> Option<usize> {
    let mut p = s.as_ref();
    let mut n = 0;
    while !p.is_empty() {
        let len = utf8_encoded_valid_unichar(p).ok()?;
        n += unichar_console_width(utf8_encoded_to_unichar(p).ok()?.0);
        p = &p[len..];
    }
    Some(n)
}

/// The length in bytes of the last character; an invalid byte counts as one.
pub fn utf8_last_length(s: impl AsRef<[u8]>) -> usize {
    let mut p = s.as_ref();
    let mut last = 0;
    while !p.is_empty() {
        last = utf8_encoded_valid_unichar(p).unwrap_or(1);
        p = &p[last..];
    }
    last
}

#[cfg(test)]
#[path = "tests/utf8.rs"]
mod tests;
