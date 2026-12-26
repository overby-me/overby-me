//! Hex, base32hex and base64 with upstream's leniency: whitespace is skipped where C skips it.

use crate::string_util::WHITESPACE;
use crate::{Errno, Result};

pub fn octchar(x: u8) -> u8 {
    b'0' + (x & 7)
}

pub fn unoctchar(c: u8) -> Option<u8> {
    matches!(c, b'0'..=b'7').then(|| c - b'0')
}

pub fn decchar(x: u8) -> u8 {
    b'0' + (x % 10)
}

pub fn undecchar(c: u8) -> Option<u8> {
    c.is_ascii_digit().then(|| c - b'0')
}

pub fn hexchar(x: u8) -> u8 {
    b"0123456789abcdef"[usize::from(x & 15)]
}

pub fn unhexchar(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

pub fn hexmem(p: impl AsRef<[u8]>) -> String {
    p.as_ref()
        .iter()
        .flat_map(|b| [hexchar(b >> 4) as char, hexchar(*b) as char])
        .collect()
}

fn is_whitespace(c: u8) -> bool {
    // strchr() also finds the terminator, hence a NUL byte counts as whitespace.
    c == 0 || WHITESPACE.as_bytes().contains(&c)
}

/// The next character that is not whitespace, with whitespace after it consumed too.
fn next_char(p: &mut &[u8]) -> Option<u8> {
    while let Some((c, rest)) = p.split_first() {
        *p = rest;
        if is_whitespace(*c) {
            continue;
        }
        while p.first().is_some_and(|c| is_whitespace(*c)) {
            *p = &p[1..];
        }
        return Some(*c);
    }
    None
}

/// An odd number of digits is `EPIPE`.
pub fn unhexmem(p: impl AsRef<[u8]>) -> Result<Vec<u8>> {
    let mut p = p.as_ref();
    let mut out = Vec::with_capacity(p.len().div_ceil(2));
    while let Some(a) = next_char(&mut p) {
        let a = unhexchar(a).ok_or(Errno::EINVAL)?;
        let b = unhexchar(next_char(&mut p).ok_or(Errno::EPIPE)?).ok_or(Errno::EINVAL)?;
        out.push(a << 4 | b);
    }
    Ok(out)
}

pub fn base32hexchar(x: u8) -> u8 {
    b"0123456789ABCDEFGHIJKLMNOPQRSTUV"[usize::from(x & 31)]
}

pub fn unbase32hexchar(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'V' => Some(c - b'A' + 10),
        _ => None,
    }
}

pub fn base32hexmem(p: impl AsRef<[u8]>, padding: bool) -> String {
    let mut out = String::new();
    for chunk in p.as_ref().chunks(5) {
        let mut buf = [0u8; 8];
        buf[3..3 + chunk.len()].copy_from_slice(chunk);
        let v = u64::from_be_bytes(buf);
        let n = (chunk.len() * 8).div_ceil(5);
        for i in 0..n {
            out.push(base32hexchar((v >> (35 - 5 * i)) as u8) as char);
        }
        if padding {
            out.extend(std::iter::repeat_n('=', 8 - n));
        }
    }
    out
}

pub fn unbase32hexmem(p: impl AsRef<[u8]>, padding: bool) -> Result<Vec<u8>> {
    let mut p = p.as_ref();
    if padding {
        if p.len() % 8 != 0 {
            return Err(Errno::EINVAL);
        }
        let mut pad = 0;
        while pad < 7 && p.last() == Some(&b'=') {
            p = &p[..p.len() - 1];
            pad += 1;
        }
    }
    if matches!(p.len() % 8, 1 | 3 | 6) {
        return Err(Errno::EINVAL);
    }

    let mut out = Vec::with_capacity(p.len() / 8 * 5 + 5);
    for chunk in p.chunks(8) {
        let mut v = 0u64;
        for c in chunk {
            v = v << 5 | u64::from(unbase32hexchar(*c).ok_or(Errno::EINVAL)?);
        }
        let bits = chunk.len() * 5;
        let bytes = bits / 8;
        let spare = bits - bytes * 8;
        if v & ((1 << spare) - 1) != 0 {
            return Err(Errno::EINVAL);
        }
        v >>= spare;
        out.extend((0..bytes).rev().map(|i| (v >> (8 * i)) as u8));
    }
    Ok(out)
}

pub fn base64char(x: u8) -> u8 {
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"[usize::from(x & 63)]
}

pub fn urlsafe_base64char(x: u8) -> u8 {
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"[usize::from(x & 63)]
}

/// Accepts both the regular and the URL safe alphabet.
pub fn unbase64char(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// With `line_break` a newline is inserted after that many characters, but never at the end.
pub fn base64mem_full(p: impl AsRef<[u8]>, line_break: Option<usize>) -> String {
    let p = p.as_ref();
    let mut out = String::with_capacity(p.len().div_ceil(3) * 4);
    let mut push = |c: u8| {
        if line_break.is_some_and(|n| out.len() % (n + 1) == n) {
            out.push('\n');
        }
        out.push(c as char);
    };
    for x in p.chunks(3) {
        let (b, c) = (x.get(1).copied(), x.get(2).copied());
        push(base64char(x[0] >> 2));
        push(base64char((x[0] & 3) << 4 | b.unwrap_or(0) >> 4));
        push(b.map_or(b'=', |b| base64char((b & 15) << 2 | c.unwrap_or(0) >> 6)));
        push(c.map_or(b'=', |c| base64char(c & 63)));
    }
    out
}

pub fn base64mem(p: impl AsRef<[u8]>) -> String {
    base64mem_full(p, None)
}

/// Appends base64 text to a line, wrapped at `width` and indented. If the line is too long already
/// the text starts on the next one.
pub fn base64_append(prefix: &mut String, p: impl AsRef<[u8]>, indent: usize, width: usize) {
    let plen = prefix.len();
    if plen > width / 2 || plen + indent > width {
        base64_append_width(prefix, '\n', indent, p.as_ref(), width - indent);
    } else {
        base64_append_width(prefix, ' ', plen + 1, p.as_ref(), width - plen - 1);
    }
}

fn base64_append_width(prefix: &mut String, sep: char, indent: usize, p: &[u8], width: usize) {
    let encoded = base64mem(p);
    for (i, line) in encoded.as_bytes().chunks(width).enumerate() {
        let sep = if i > 0 { '\n' } else { sep };
        if !prefix.is_empty() {
            prefix.push(sep);
            if sep == '\n' {
                prefix.extend(std::iter::repeat_n(' ', indent));
            }
        }
        prefix.extend(line.iter().map(|b| *b as char));
    }
}

/// Truncated input is `EPIPE`, text after the padding `ENAMETOOLONG`.
pub fn unbase64mem(p: impl AsRef<[u8]>) -> Result<Vec<u8>> {
    const PADDING: u8 = u8::MAX;
    let mut p = p.as_ref();
    let mut out = Vec::with_capacity(p.len() / 4 * 3 + 3);
    let next = |p: &mut &[u8]| match next_char(p) {
        None => Err(Errno::EPIPE),
        Some(b'=') => Ok(PADDING),
        Some(c) => unbase64char(c).ok_or(Errno::EINVAL),
    };

    loop {
        let a = match next(&mut p) {
            Err(Errno::EPIPE) => break,
            r => r?,
        };
        if a == PADDING {
            return Err(Errno::EINVAL);
        }
        let b = next(&mut p)?;
        if b == PADDING {
            return Err(Errno::EINVAL);
        }
        let c = next(&mut p)?;
        let d = next(&mut p)?;

        if c == PADDING {
            if d != PADDING || b & 15 != 0 {
                return Err(Errno::EINVAL);
            }
            if !p.is_empty() {
                return Err(Errno::ENAMETOOLONG);
            }
            out.push(a << 2 | b >> 4);
            break;
        }
        if d == PADDING {
            if c & 3 != 0 {
                return Err(Errno::EINVAL);
            }
            if !p.is_empty() {
                return Err(Errno::ENAMETOOLONG);
            }
            out.extend([a << 2 | b >> 4, b << 4 | c >> 2]);
            break;
        }
        out.extend([a << 2 | b >> 4, b << 4 | c >> 2, c << 6 | d]);
    }
    Ok(out)
}

pub fn hexdump(p: impl AsRef<[u8]>) -> String {
    let mut out = String::new();
    let p = p.as_ref();
    for (n, line) in p.chunks(16).enumerate() {
        out += &format!("{:04x}  ", n * 16);
        for i in 0..16 {
            match line.get(i) {
                Some(b) => out += &format!("{b:02x} "),
                None => out += "   ",
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push(' ');
        for i in 0..16 {
            out.push(match line.get(i) {
                Some(b) if (0x20..0x7f).contains(b) => *b as char,
                Some(_) => '.',
                None => ' ',
            });
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "tests/hexdecoct.rs"]
mod tests;
