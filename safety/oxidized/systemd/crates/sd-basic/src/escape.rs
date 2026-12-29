use crate::hexdecoct::{hexchar, octchar, unhexchar, unoctchar};
use crate::string_util::{WHITESPACE, char_is_cc, in_set, strextend_with_separator};
use crate::utf8::{
    into_string, unichar_is_valid, utf8_encode_unichar, utf8_encoded_valid_unichar,
    utf8_escape_non_printable_full, utf16_is_surrogate,
};
use crate::{Errno, Result};

pub const SHELL_NEED_ESCAPE: &str = "\"\\`$";
pub const SHELL_NEED_QUOTES: &str = "\"\\`$*?['()<>|&;!";
pub const SHELL_NEED_ESCAPE_POSIX: &str = "\\'";

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct UnescapeFlags: u32 {
        const RELAX = 1 << 0;
        const ACCEPT_NUL = 1 << 1;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ShellEscapeFlags: u32 {
        /// `$''` instead of plain double quotes.
        const POSIX = 1 << 1;
        /// Format empty arguments as `""`.
        const EMPTY = 1 << 2;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct XEscapeFlags: u32 {
        /// Let characters of 127 and above through.
        const EIGHT_BIT = 1 << 0;
        const FORCE_ELLIPSIS = 1 << 1;
    }
}

pub fn cescape_char(c: u8, out: &mut String) {
    let simple = match c {
        0x07 => 'a',
        0x08 => 'b',
        0x0c => 'f',
        b'\n' => 'n',
        b'\r' => 'r',
        b'\t' => 't',
        0x0b => 'v',
        b'\\' => '\\',
        b'"' => '"',
        b'\'' => '\'',
        b' '..127 => {
            out.push(c as char);
            return;
        }
        _ => {
            out.extend([
                '\\',
                octchar(c >> 6) as char,
                octchar(c >> 3) as char,
                octchar(c) as char,
            ]);
            return;
        }
    };
    out.extend(['\\', simple]);
}

pub fn cescape(s: impl AsRef<[u8]>) -> String {
    let s = s.as_ref();
    let mut out = String::with_capacity(s.len());
    for c in s {
        cescape_char(*c, &mut out);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unescaped {
    pub value: u32,
    /// The value is a literal byte, not a character to encode as UTF-8.
    pub eight_bit: bool,
    /// How much of the input was used.
    pub length: usize,
}

/// Decodes one escape sequence, the backslash not included.
pub fn cunescape_one(p: &[u8], accept_nul: bool) -> Result<Unescaped> {
    let byte = |value: u8| {
        Ok(Unescaped {
            value: value.into(),
            eight_bit: false,
            length: 1,
        })
    };
    let hex = |n: usize| -> Result<u32> {
        let digits = p.get(1..=n).ok_or(Errno::EINVAL)?;
        digits.iter().try_fold(0u32, |v, c| {
            Ok(v << 4 | u32::from(unhexchar(*c).ok_or(Errno::EINVAL)?))
        })
    };

    match p.first().ok_or(Errno::EINVAL)? {
        b'a' => byte(0x07),
        b'b' => byte(0x08),
        b'f' => byte(0x0c),
        b'n' => byte(b'\n'),
        b'r' => byte(b'\r'),
        b't' => byte(b'\t'),
        b'v' => byte(0x0b),
        c @ (b'\\' | b'"' | b'\'') => byte(*c),
        // An extension of the XDG syntax files.
        b's' => byte(b' '),
        b'x' => {
            let value = hex(2)?;
            if value == 0 && !accept_nul {
                return Err(Errno::EINVAL);
            }
            Ok(Unescaped {
                value,
                eight_bit: true,
                length: 3,
            })
        }
        b'u' => {
            let value = hex(4)?;
            // Noncharacters are let through on purpose, unlike for \U.
            if (value == 0 && !accept_nul) || utf16_is_surrogate(value) {
                return Err(Errno::EINVAL);
            }
            Ok(Unescaped {
                value,
                eight_bit: false,
                length: 5,
            })
        }
        b'U' => {
            let value = hex(8)?;
            if (value == 0 && !accept_nul) || !unichar_is_valid(value) {
                return Err(Errno::EINVAL);
            }
            Ok(Unescaped {
                value,
                eight_bit: false,
                length: 9,
            })
        }
        b'0'..=b'7' => {
            let digits = p.get(..3).ok_or(Errno::EINVAL)?;
            let value = digits.iter().try_fold(0u32, |v, c| -> Result<u32> {
                Ok(v << 3 | u32::from(unoctchar(*c).ok_or(Errno::EINVAL)?))
            })?;
            if (value == 0 && !accept_nul) || value > 255 {
                return Err(Errno::EINVAL);
            }
            Ok(Unescaped {
                value,
                eight_bit: true,
                length: 3,
            })
        }
        _ => Err(Errno::EINVAL),
    }
}

pub fn cunescape_bytes(s: impl AsRef<[u8]>, flags: UnescapeFlags) -> Result<Vec<u8>> {
    let s = s.as_ref();
    let mut out = Vec::with_capacity(s.len());
    let mut f = 0;
    while f < s.len() {
        if s[f] != b'\\' {
            out.push(s[f]);
            f += 1;
            continue;
        }
        if f + 1 == s.len() {
            if !flags.contains(UnescapeFlags::RELAX) {
                return Err(Errno::EINVAL);
            }
            out.push(b'\\');
            break;
        }
        match cunescape_one(&s[f + 1..], flags.contains(UnescapeFlags::ACCEPT_NUL)) {
            Ok(u) => {
                if u.eight_bit {
                    out.push(u.value as u8);
                } else {
                    utf8_encode_unichar(&mut out, u.value);
                }
                f += 1 + u.length;
            }
            Err(_) if flags.contains(UnescapeFlags::RELAX) => {
                out.push(b'\\');
                f += 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// A result that is not UTF-8 is `EILSEQ`.
pub fn cunescape(s: &str, flags: UnescapeFlags) -> Result<String> {
    String::from_utf8(cunescape_bytes(s, flags)?).map_err(|_e| Errno::EILSEQ)
}

/// `\xFF` style escaping of `bad`, backslashes and special characters, cut at `console_width`.
pub fn xescape_full(
    s: impl AsRef<[u8]>,
    bad: &str,
    console_width: usize,
    flags: XEscapeFlags,
) -> Vec<u8> {
    let s = s.as_ref();
    if console_width == 0 {
        return Vec::new();
    }
    let forced = if flags.contains(XEscapeFlags::FORCE_ELLIPSIS) {
        3
    } else {
        0
    };
    let mut limit = console_width.min(usize::MAX - 1);
    if limit > forced && s.len() <= (limit - forced) / 4 {
        limit = s.len() * 4 + forced;
    }

    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let (mut prev, mut prev2) = (0, 0);
    let mut complete = true;
    for c in s {
        let before = out.len();
        if *c < b' '
            || (!flags.contains(XEscapeFlags::EIGHT_BIT) && *c >= 127)
            || *c == b'\\'
            || in_set(bad, *c)
        {
            if before + 4 + forced > limit {
                complete = false;
                break;
            }
            out.extend([b'\\', b'x', hexchar(c >> 4), hexchar(*c)]);
        } else {
            if before + 1 + forced > limit {
                complete = false;
                break;
            }
            out.push(*c);
        }
        // Fitting three dots may need going back by two characters.
        prev2 = prev;
        prev = before;
    }
    if complete && forced == 0 {
        return out;
    }

    let c = limit.min(3);
    let off = [out.len(), prev, prev2]
        .into_iter()
        .find(|o| limit - c >= *o)
        .unwrap_or(limit - c);
    out.truncate(off);
    out.resize(off + c, b'.');
    out
}

pub fn xescape(s: impl AsRef<[u8]>, bad: &str) -> String {
    into_string(xescape_full(s, bad, usize::MAX, XEscapeFlags::empty()))
}

pub fn escape_non_printable_full(
    s: impl AsRef<[u8]>,
    console_width: usize,
    flags: XEscapeFlags,
) -> Vec<u8> {
    if flags.contains(XEscapeFlags::EIGHT_BIT) {
        xescape_full(s, "", console_width, flags)
    } else {
        utf8_escape_non_printable_full(
            s,
            console_width,
            flags.contains(XEscapeFlags::FORCE_ELLIPSIS),
        )
        .into_bytes()
    }
}

pub fn octescape_full(s: impl AsRef<[u8]>, bad: &str) -> String {
    let mut out = String::new();
    for u in s.as_ref() {
        if *u < b' ' || *u >= 127 || matches!(u, b'\\' | b'"') || in_set(bad, *u) {
            out += &format!("\\{u:03o}");
        } else {
            out.push(*u as char);
        }
    }
    out
}

pub fn octescape(s: impl AsRef<[u8]>) -> String {
    octescape_full(s, "")
}

pub fn decescape(s: impl AsRef<[u8]>, bad: &str) -> String {
    let mut out = String::new();
    for u in s.as_ref() {
        if *u < b' ' || *u >= 127 || matches!(u, b'\\' | b'"') || in_set(bad, *u) {
            out += &format!("\\{u:03}");
        } else {
            out.push(*u as char);
        }
    }
    out
}

fn strcpy_backslash_escaped(out: &mut Vec<u8>, mut s: &[u8], bad: &str) {
    while let Some(c) = s.first() {
        match utf8_encoded_valid_unichar(s) {
            Ok(1) if !char_is_cc(*c) => {
                if *c == b'\\' || in_set(bad, *c) {
                    out.push(b'\\');
                }
                out.push(*c);
                s = &s[1..];
            }
            Ok(l) if l > 1 => {
                out.extend_from_slice(&s[..l]);
                s = &s[l..];
            }
            _ => {
                let mut escaped = String::new();
                cescape_char(*c, &mut escaped);
                out.extend_from_slice(escaped.as_bytes());
                s = &s[1..];
            }
        }
    }
}

pub fn shell_escape(s: impl AsRef<[u8]>, bad: &str) -> String {
    let mut out = Vec::new();
    strcpy_backslash_escaped(&mut out, s.as_ref(), bad);
    into_string(out)
}

/// Quotes the string if a shell would not take it as one word otherwise.
pub fn shell_maybe_quote(s: impl AsRef<[u8]>, flags: ShellEscapeFlags) -> String {
    let s = s.as_ref();
    if s.is_empty() {
        return if flags.contains(ShellEscapeFlags::EMPTY) {
            "\"\"".into()
        } else {
            String::new()
        };
    }

    let mut p = 0;
    while p < s.len() {
        match utf8_encoded_valid_unichar(&s[p..]) {
            Ok(l)
                if !char_is_cc(s[p])
                    && !in_set(WHITESPACE, s[p])
                    && !in_set(SHELL_NEED_QUOTES, s[p]) =>
            {
                p += l
            }
            _ => break,
        }
    }
    if p == s.len() {
        return into_string(s.to_vec());
    }

    let posix = flags.contains(ShellEscapeFlags::POSIX);
    let mut out = if posix {
        b"$'".to_vec()
    } else {
        b"\"".to_vec()
    };
    out.extend_from_slice(&s[..p]);
    strcpy_backslash_escaped(
        &mut out,
        &s[p..],
        if posix {
            SHELL_NEED_ESCAPE_POSIX
        } else {
            SHELL_NEED_ESCAPE
        },
    );
    out.push(if posix { b'\'' } else { b'"' });
    into_string(out)
}

pub fn quote_command_line<T: AsRef<[u8]>>(argv: &[T], flags: ShellEscapeFlags) -> String {
    let mut out = String::new();
    for a in argv {
        strextend_with_separator(&mut out, " ", &shell_maybe_quote(a, flags));
    }
    out
}

#[cfg(test)]
#[path = "tests/escape.rs"]
mod tests;
