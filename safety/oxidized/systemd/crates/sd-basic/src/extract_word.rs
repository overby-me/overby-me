use crate::escape::cunescape_one;
use crate::string_util::{WHITESPACE, in_set};
use crate::utf8::utf8_encode_unichar;
use crate::{Errno, Result};

bitflags::bitflags! {
    /// Without any flag a backslash is dropped and the character after it kept.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ExtractFlags: u32 {
        /// Allow unbalanced quotes and eat up a trailing backslash.
        const RELAX = 1 << 0;
        const CUNESCAPE = 1 << 1;
        /// Keep unknown escape sequences and a trailing backslash.
        const UNESCAPE_RELAX = 1 << 2;
        const UNESCAPE_SEPARATORS = 1 << 3;
        /// Quotes protect separators and stay in the output.
        const KEEP_QUOTE = 1 << 4;
        /// Quotes protect separators and are removed.
        const UNQUOTE = 1 << 5;
        const DONT_COALESCE_SEPARATORS = 1 << 6;
        /// A backslash is an ordinary character.
        const RETAIN_ESCAPE = 1 << 7;
        /// Leave the cursor at the separator instead of after it.
        const RETAIN_SEPARATORS = 1 << 8;
    }
}

/// Splits off the first word. `p` advances to the rest of the string and becomes `None` where
/// upstream leaves NULL, which differs from an empty rest: that yields one more, empty, word with
/// `DONT_COALESCE_SEPARATORS`. `separators` defaults to whitespace and must be ASCII. On `EINVAL`
/// (bad escape, unbalanced quotes) `p` points at the offending character.
pub fn extract_first_word_bytes(
    p: &mut Option<&str>,
    separators: Option<&str>,
    flags: ExtractFlags,
) -> Result<Option<Vec<u8>>> {
    use ExtractFlags as F;
    let Some(input) = *p else { return Ok(None) };
    let separators = separators.unwrap_or(WHITESPACE);
    let s = input.as_bytes();
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    // Every position the cursor stops at follows or is an ASCII character, except after an error,
    // where the nearest boundary will do.
    let rest = |i: usize| {
        let mut i = i.min(input.len());
        while !input.is_char_boundary(i) {
            i -= 1;
        }
        Some(&input[i..])
    };

    let mut i = 0;
    loop {
        let c = at(i);
        if c == 0 {
            *p = None;
            return Ok(flags.contains(F::DONT_COALESCE_SEPARATORS).then(Vec::new));
        }
        if !in_set(separators, c) {
            break;
        }
        if flags.contains(F::DONT_COALESCE_SEPARATORS) {
            *p = rest(if flags.contains(F::RETAIN_SEPARATORS) {
                i
            } else {
                i + 1
            });
            return Ok(Some(Vec::new()));
        }
        i += 1;
    }

    let mut out = Vec::new();
    let mut quote = 0u8;
    let mut backslash = false;
    loop {
        let c = at(i);
        if backslash {
            if c == 0 {
                if flags.contains(F::UNESCAPE_RELAX) && (quote == 0 || flags.contains(F::RELAX)) {
                    out.push(b'\\');
                } else if !flags.contains(F::RELAX) {
                    *p = rest(i);
                    return Err(Errno::EINVAL);
                }
                *p = None;
                return Ok(Some(out));
            }
            if flags.intersects(F::CUNESCAPE | F::UNESCAPE_SEPARATORS | F::UNESCAPE_RELAX) {
                let unescaped = if flags.contains(F::CUNESCAPE) {
                    cunescape_one(&s[i..], false).ok()
                } else {
                    None
                };
                if let Some(u) = unescaped {
                    i += u.length - 1;
                    if u.eight_bit {
                        out.push(u.value as u8);
                    } else {
                        utf8_encode_unichar(&mut out, u.value);
                    }
                } else if flags.contains(F::UNESCAPE_SEPARATORS)
                    && (in_set(separators, c) || c == b'\\')
                {
                    out.push(c);
                } else if flags.contains(F::UNESCAPE_RELAX) {
                    out.extend([b'\\', c]);
                } else {
                    *p = rest(i);
                    return Err(Errno::EINVAL);
                }
            } else {
                out.push(c);
            }
            backslash = false;
        } else if quote != 0 {
            if c == 0 {
                if flags.contains(F::RELAX) {
                    *p = None;
                    return Ok(Some(out));
                }
                *p = rest(i);
                return Err(Errno::EINVAL);
            } else if c == quote {
                quote = 0;
                if !flags.contains(F::UNQUOTE) {
                    out.push(c);
                }
            } else if c == b'\\' && !flags.contains(F::RETAIN_ESCAPE) {
                backslash = true;
            } else {
                out.push(c);
            }
        } else if c == 0 {
            *p = None;
            return Ok(Some(out));
        } else if matches!(c, b'\'' | b'"') && flags.intersects(F::KEEP_QUOTE | F::UNQUOTE) {
            quote = c;
            if !flags.contains(F::UNQUOTE) {
                out.push(c);
            }
        } else if c == b'\\' && !flags.contains(F::RETAIN_ESCAPE) {
            backslash = true;
        } else if in_set(separators, c) {
            if flags.contains(F::DONT_COALESCE_SEPARATORS) {
                *p = rest(if flags.contains(F::RETAIN_SEPARATORS) {
                    i
                } else {
                    i + 1
                });
                return Ok(Some(out));
            }
            if !flags.contains(F::RETAIN_SEPARATORS) {
                while at(i) != 0 && in_set(separators, at(i)) {
                    i += 1;
                }
                if at(i) == 0 {
                    *p = None;
                    return Ok(Some(out));
                }
            }
            *p = rest(i);
            return Ok(Some(out));
        } else {
            out.push(c);
        }
        i += 1;
    }
}

/// See [`extract_first_word_bytes`]. A word that is not UTF-8 after unescaping is `EILSEQ`.
pub fn extract_first_word(
    p: &mut Option<&str>,
    separators: Option<&str>,
    flags: ExtractFlags,
) -> Result<Option<String>> {
    extract_first_word_bytes(p, separators, flags)?
        .map(|w| String::from_utf8(w).map_err(|_e| Errno::EILSEQ))
        .transpose()
}

/// What `extract_first_word_and_warn()` would log; the caller knows unit, file and line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractWarning {
    /// A syslog priority.
    pub level: i32,
    pub error: Errno,
    pub message: String,
}

/// Like [`extract_first_word`], but falls back to keeping unknown escape sequences verbatim.
/// `rvalue` is the whole assignment, for the message.
pub fn extract_first_word_and_warn(
    p: &mut Option<&str>,
    separators: Option<&str>,
    flags: ExtractFlags,
    rvalue: &str,
    warn: &mut dyn FnMut(ExtractWarning),
) -> Result<Option<String>> {
    let save = *p;
    let mut r = extract_first_word(p, separators, flags);
    if r.is_ok() {
        return r;
    }
    if r == Err(Errno::EINVAL) && !flags.contains(ExtractFlags::UNESCAPE_RELAX) {
        *p = save;
        r = extract_first_word(p, separators, flags | ExtractFlags::UNESCAPE_RELAX);
        match &r {
            Ok(word) => {
                let word = word.as_deref().unwrap_or("(null)");
                warn(ExtractWarning {
                    level: libc::LOG_WARNING,
                    error: Errno::EINVAL,
                    message: format!("Ignoring unknown escape sequences: \"{word}\""),
                });
                return r;
            }
            Err(Errno::EINVAL) => {
                warn(ExtractWarning {
                    level: libc::LOG_ERR,
                    error: Errno::EINVAL,
                    message: format!("Unbalanced quoting, ignoring: \"{rvalue}\""),
                });
                return r;
            }
            Err(_) => {}
        }
    }
    if let Err(e) = r {
        warn(ExtractWarning {
            level: libc::LOG_ERR,
            error: e,
            message: format!(
                "Unable to decode word \"{rvalue}\", ignoring: {}",
                crate::errno::strerror(e)
            ),
        });
    }
    r
}

/// Up to `N` words, `None` for the missing ones. The rest of the string stays in `p`.
pub fn extract_many_words<const N: usize>(
    p: &mut Option<&str>,
    separators: Option<&str>,
    flags: ExtractFlags,
) -> Result<[Option<String>; N]> {
    let mut words = [const { None }; N];
    for w in &mut words {
        *w = extract_first_word(p, separators, flags)?;
        if w.is_none() {
            break;
        }
    }
    Ok(words)
}

#[cfg(test)]
#[path = "tests/extract_word.rs"]
mod tests;
