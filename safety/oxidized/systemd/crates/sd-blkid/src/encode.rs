//! Text: from the encodings of file systems to UTF-8, and into forms that are safe in file names and in output.

use crate::bytes::{is_space, until_nul};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    Utf16Le,
    Utf16Be,
    Latin1,
}

/// `ul_encode_to_utf8()`, which stops at the first NUL and at `max` bytes with the terminator. A surrogate without its other half
/// stays one, so the result is not always UTF-8.
pub(crate) fn to_utf8(encoding: Encoding, src: &[u8], max: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let unit = |i: usize| -> Option<u32> {
        let pair = src.get(i..i + 2)?;
        let (a, b) = (u32::from(pair[0]), u32::from(pair[1]));
        Some(if encoding == Encoding::Utf16Le {
            b << 8 | a
        } else {
            a << 8 | b
        })
    };
    let mut i = 0;
    while i < src.len() {
        let mut c = if encoding == Encoding::Latin1 {
            i += 1;
            src[i - 1].into()
        } else {
            let Some(c) = unit(i) else { break };
            i += 2;
            c
        };
        if encoding != Encoding::Latin1
            && (0xd800..=0xdbff).contains(&c)
            && let Some(low @ 0xdc00..=0xdfff) = unit(i)
        {
            c = 0x10000 + ((c - 0xd800) << 10) + (low - 0xdc00);
            i += 2;
        }
        if c == 0 {
            break;
        }
        let tail = |shift: u32| 0x80 | (c >> shift & 0x3f) as u8;
        let (bytes, n) = match c {
            0..0x80 => ([c as u8, 0, 0, 0], 1),
            0x80..0x800 => ([0xc0 | (c >> 6) as u8, tail(0), 0, 0], 2),
            0x800..0x10000 => ([0xe0 | (c >> 12) as u8, tail(6), tail(0), 0], 3),
            _ => ([0xf0 | (c >> 18) as u8, tail(12), tail(6), tail(0)], 4),
        };
        if out.len() + n >= max {
            break;
        }
        out.extend_from_slice(&bytes[..n]);
    }
    out
}

/// The length of the character that `s` starts with. `None` if it is not valid, among others if Unicode has no character there.
fn valid_char(s: &[u8]) -> Option<usize> {
    let first = *s.first()?;
    let len = match first {
        0..0x80 => return Some(1),
        0xc0..0xe0 => 2,
        0xe0..0xf0 => 3,
        0xf0..0xf8 => 4,
        _ => return None,
    };
    let c = str::from_utf8(s.get(..len)?).ok()?.chars().next()?;
    let c = u32::from(c);
    // Of the noncharacters libblkid only knows these.
    let refused = (0xfdd0..0xfdf0).contains(&c) || c & 0xffff == 0xffff;
    (!refused).then_some(len)
}

/// `blkid_encode_string()`: what may be in a file name stays, everything else becomes `\x20` and the like. If that does not fit into
/// `size` bytes with the terminator the rest is cut off.
pub fn encode_string(s: &[u8], size: usize) -> String {
    let mut out = Vec::new();
    let mut rest = until_nul(s);
    while let Some(b) = rest.first()
        && out.len() + 3 < size
    {
        let n = valid_char(rest).unwrap_or(1);
        if n > 1 || b.is_ascii_alphanumeric() || b"#+-.:=@_".contains(b) {
            out.extend_from_slice(&rest[..n]);
        } else {
            out.extend_from_slice(format!("\\x{b:02x}").as_bytes());
        }
        rest = &rest[n..];
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `blkid_safe_string()`: whitespace and what cannot be printed becomes `_`, in at most `size` bytes with the terminator.
pub fn safe_string(s: &[u8], size: usize) -> String {
    let mut out: Vec<u8> = Vec::new();
    for b in until_nul(&s[..s.len().min(size)]) {
        if out.len() + 1 >= size {
            break;
        }
        // One space for each run of them, and none at the start.
        if !is_space(*b) {
            out.push(*b);
        } else if out.last().is_some_and(|last| *last != b' ') {
            out.push(b' ');
        }
    }
    if out.last() == Some(&b' ') {
        out.pop();
    }
    let mut i = 0;
    while i < out.len() {
        // Control characters are valid characters to libblkid, and stay.
        i += match (out[i], valid_char(&out[i..])) {
            (b'\\', _) if out.get(i + 1) == Some(&b'x') => 2,
            (b' ', _) | (_, None) => {
                out[i] = b'_';
                1
            }
            (_, Some(n)) => n,
        };
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_for_file_names_and_people() {
        assert_eq!(
            encode_string("a b/ü\\".as_bytes(), 256),
            "a\\x20b\\x2fü\\x5c"
        );
        assert_eq!(encode_string(b"\xff\xc3x", 256), "\\xff\\xc3x");
        assert_eq!(encode_string(b"abcdefgh", 8), "abcde");
        assert_eq!(safe_string(b"  a \t b\n", 256), "a_b");
        assert_eq!(safe_string("ü\u{fdd0}".as_bytes(), 256), "ü___");
        assert_eq!(safe_string(b"abc def", 5), "abc");
    }

    #[test]
    fn text_becomes_utf8() {
        assert_eq!(to_utf8(Encoding::Latin1, b"\xfcb\0c", 99), "üb".as_bytes());
        assert_eq!(
            to_utf8(Encoding::Utf16Le, b"\x3d\xd8\0\xdea", 99),
            "😀".as_bytes()
        );
        assert_eq!(to_utf8(Encoding::Utf16Be, b"\0a\0b\0c", 3), b"ab");
        assert_eq!(
            to_utf8(Encoding::Utf16Le, b"\0\xd8a\0", 99),
            b"\xed\xa0\x80a"
        );
    }
}
