//! What Python does with text, numbers and paths, as far as it can be seen in the output, in files and in what is accepted.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::error::{Error, Kind, Result};

/// `str.isspace()`
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `str.strip()`
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `str.rstrip()`
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// `str.split()`
pub fn split(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|w| !w.is_empty())
}

/// `str.splitlines()`: more than a newline ends a line. `keep` leaves the ends.
pub fn splitlines(s: &str, keep: bool) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let end = rest.char_indices().find(|(_, c)| {
            matches!(c, '\n'..='\r' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}')
        });
        let Some((at, c)) = end else {
            lines.push(rest);
            break;
        };
        let after = if rest[at..].starts_with("\r\n") {
            at + 2
        } else {
            at + c.len_utf8()
        };
        lines.push(&rest[..if keep { after } else { at }]);
        rest = &rest[after..];
    }
    lines
}

fn quotes(s: impl IntoIterator<Item = char>) -> char {
    let (mut single, mut double) = (false, false);
    for c in s {
        single |= c == '\'';
        double |= c == '"';
    }
    if single && !double { '"' } else { '\'' }
}

/// `str.isprintable()`, but for characters that Unicode has not assigned: controls, formats, private ones and spaces are not.
fn is_printable(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{a0}'
        | '\u{ad}'
        | '\u{600}'..='\u{605}'
        | '\u{61c}'
        | '\u{6dd}'
        | '\u{70f}'
        | '\u{890}'..='\u{891}'
        | '\u{8e2}'
        | '\u{1680}'
        | '\u{180e}'
        | '\u{2000}'..='\u{200f}'
        | '\u{2028}'..='\u{202f}'
        | '\u{205f}'..='\u{2064}'
        | '\u{2066}'..='\u{206f}'
        | '\u{3000}'
        | '\u{e000}'..='\u{f8ff}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{110bd}'
        | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}'
        | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0001}'
        | '\u{e0020}'..='\u{e007f}'
        | '\u{f0000}'..='\u{ffffd}'
        | '\u{100000}'..='\u{10fffd}'
        )
}

fn repr_char(out: &mut String, c: char, quote: char) {
    let _ = match c {
        '\\' => write!(out, "\\\\"),
        '\n' => write!(out, "\\n"),
        '\r' => write!(out, "\\r"),
        '\t' => write!(out, "\\t"),
        c if c == quote => write!(out, "\\{c}"),
        ' '..='~' => write!(out, "{c}"),
        c if is_printable(c) => write!(out, "{c}"),
        c if u32::from(c) < 0x100 => write!(out, "\\x{:02x}", u32::from(c)),
        c if u32::from(c) < 0x10000 => write!(out, "\\u{:04x}", u32::from(c)),
        c => write!(out, "\\U{:08x}", u32::from(c)),
    };
}

/// `repr()` of a string
pub fn repr(s: &str) -> String {
    let quote = quotes(s.chars());
    let mut out = String::from(quote);
    s.chars().for_each(|c| repr_char(&mut out, c, quote));
    out.push(quote);
    out
}

/// The same for what may not be UTF-8, whose bytes Python has as lone surrogates.
pub fn repr_os(s: &OsStr) -> String {
    let quote = quotes(s.as_bytes().iter().map(|b| char::from(*b)));
    let mut out = String::from(quote);
    for chunk in s.as_bytes().utf8_chunks() {
        chunk
            .valid()
            .chars()
            .for_each(|c| repr_char(&mut out, c, quote));
        for b in chunk.invalid() {
            let _ = write!(out, "\\udc{b:02x}");
        }
    }
    out.push(quote);
    out
}

/// `repr()` of `bytes`
pub fn repr_bytes(s: &[u8]) -> String {
    let quote = quotes(s.iter().map(|b| char::from(*b)));
    let mut out = format!("b{quote}");
    for b in s {
        if b.is_ascii() && *b != 0x7f {
            repr_char(&mut out, char::from(*b), quote);
        } else {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out.push(quote);
    out
}

/// `bytes.decode()`
pub fn decode(data: &[u8]) -> Result<&str> {
    std::str::from_utf8(data).map_err(|e| {
        let start = e.valid_up_to();
        let end = e.error_len().map_or(data.len(), |n| start + n);
        let reason = match (e.error_len(), data.get(start)) {
            (None, _) => "unexpected end of data",
            (_, Some(0x80..0xc2 | 0xf5..)) => "invalid start byte",
            _ => "invalid continuation byte",
        };
        let what = if end - start == 1 {
            format!(
                "byte 0x{:02x} in position {start}",
                data.get(start).copied().unwrap_or_default()
            )
        } else {
            format!("bytes in position {start}-{}", end - 1)
        };
        Error::new(
            Kind::Value,
            "UnicodeDecodeError",
            format!("'utf-8' codec can't decode {what}: {reason}"),
        )
    })
}

/// Text from the command line, where it goes into a file.
pub fn encode(s: &OsStr) -> Result<&str> {
    s.to_str().ok_or_else(|| {
        let valid = s.as_bytes().utf8_chunks().next().map_or("", |c| c.valid());
        let bad = s.as_bytes().get(valid.len()).copied().unwrap_or_default();
        Error::new(
            Kind::Value,
            "UnicodeEncodeError",
            format!(
                "'utf-8' codec can't encode character '\\udc{bad:02x}' in position {}: surrogates not allowed",
                valid.chars().count()
            ),
        )
    })
}

/// `shlex.quote()`
fn quote(s: &OsStr) -> String {
    let s = s.to_string_lossy();
    let harmless = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !s.is_empty() && s.chars().all(harmless) {
        return s.into_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn shell_join(cmd: &[OsString]) -> String {
    let words: Vec<_> = cmd.iter().map(|w| quote(w)).collect();
    words.join(" ")
}

/// `int(s)` in a range that is large enough for whoever calls this. None if Python fails or the number is larger.
pub fn int(s: &str, base: u32) -> Option<i64> {
    let s = strip(s);
    let (sign, digits) = match s.strip_prefix(['+', '-']) {
        Some(rest) => (if s.starts_with('-') { -1 } else { 1 }, rest),
        None => (1, s),
    };
    if digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let digits = digits.replace('_', "");
    // The standard library would take another sign.
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(base)) {
        return None;
    }
    Some(sign * i64::from_str_radix(&digits, base).ok()?)
}

/// `pathlib.Path(s)`, which leaves out what changes nothing.
pub fn path(s: impl AsRef<OsStr>) -> PathBuf {
    let s = s.as_ref().as_bytes();
    // POSIX has two slashes mean something else, and only two.
    let slashes = s.iter().take_while(|b| **b == b'/').count();
    let root: &[u8] = match slashes {
        0 => b"",
        2 => b"//",
        _ => b"/",
    };
    let parts: Vec<&[u8]> = s
        .split(|b| *b == b'/')
        .filter(|p| !p.is_empty() && *p != b".")
        .collect();
    let path = [root, &parts.join(&b'/')].concat();
    PathBuf::from(OsString::from_vec(if path.is_empty() {
        b".".to_vec()
    } else {
        path
    }))
}

/// `path / name`
pub fn join(directory: &Path, name: &str) -> PathBuf {
    if directory == Path::new(".") {
        path(name)
    } else {
        path(directory.join(name))
    }
}

/// `path.read_bytes()`
pub fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|e| Error::io(&e, path))
}

/// `path.read_text()`, for which all ends of lines are the same.
pub fn read_text(path: &Path) -> Result<String> {
    let data = read_bytes(path)?;
    Ok(decode(&data)?.replace("\r\n", "\n").replace('\r', "\n"))
}

/// `repr()` of a number with a fraction or an exponent
#[expect(
    clippy::float_cmp,
    reason = "whether the shortest digits have a fraction is exact"
)]
pub fn repr_float(d: f64) -> String {
    let exponent = format!("{d:e}");
    let (digits, power) = exponent.split_once('e').unwrap_or((&exponent, "0"));
    let power: i32 = power.parse().unwrap_or_default();
    if (-4..16).contains(&power) {
        if d == d.trunc() {
            format!("{d:.1}")
        } else {
            format!("{d}")
        }
    } else {
        let sign = if power < 0 { '-' } else { '+' };
        format!("{digits}e{sign}{:02}", power.abs())
    }
}

#[cfg(test)]
#[path = "tests/python.rs"]
mod tests;
