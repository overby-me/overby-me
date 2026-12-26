use crate::escape::cescape_char;
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::glyph_util::{Glyph, glyph_full};
use crate::locale_util::is_locale_utf8;
use crate::utf8::{
    ascii_is_valid, into_string, unichar_console_width, utf8_encoded_to_unichar,
    utf8_encoded_valid_unichar, utf8_is_valid,
};
use crate::{Errno, Result};
use std::cmp::Ordering;

pub const WHITESPACE: &str = " \t\n\r";
pub const NEWLINE: &str = "\n\r";
pub const QUOTES: &str = "\"'";
pub const COMMENTS: &str = "#;";
pub const GLOB_CHARS: &str = "*?[";
pub const DIGITS: &str = "0123456789";
pub const LOWERCASE_LETTERS: &str = "abcdefghijklmnopqrstuvwxyz";
pub const UPPERCASE_LETTERS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
pub const LETTERS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
pub const ALPHANUMERICAL: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
pub const HEXDIGITS: &str = "0123456789abcdefABCDEF";
pub const LOWERCASE_HEXDIGITS: &str = "0123456789abcdef";
pub const URI_RESERVED: &str = ":/?#[]@!$&'()*+;=";
pub const URI_UNRESERVED: &str =
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~";

pub fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

pub fn true_false(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

pub fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

pub fn one_zero(b: bool) -> &'static str {
    if b { "1" } else { "0" }
}

pub fn plus_minus(b: bool) -> &'static str {
    if b { "+" } else { "-" }
}

pub fn enable_disable(b: bool) -> &'static str {
    if b { "enable" } else { "disable" }
}

pub fn enabled_disabled(b: bool) -> &'static str {
    if b { "enabled" } else { "disabled" }
}

pub fn comparison_operator(o: Ordering) -> &'static str {
    match o {
        Ordering::Less => "<",
        Ordering::Greater => ">",
        Ordering::Equal => "==",
    }
}

pub fn strna(s: Option<&str>) -> &str {
    s.unwrap_or("n/a")
}

pub fn strnull(s: Option<&str>) -> &str {
    s.unwrap_or("(null)")
}

pub fn empty_to_na(s: Option<&str>) -> &str {
    empty_to_null(s).unwrap_or("n/a")
}

pub fn empty_to_dash(s: Option<&str>) -> &str {
    empty_to_null(s).unwrap_or("-")
}

pub fn empty_or_dash(s: &str) -> bool {
    matches!(s, "" | "-")
}

pub fn empty_to_null(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// `None` and the empty string are the same thing to much of upstream.
pub fn isempty(s: Option<&str>) -> bool {
    s.is_none_or(str::is_empty)
}

/// strchr() semantics on a set of ASCII characters.
pub(crate) fn in_set(set: &str, b: u8) -> bool {
    set.as_bytes().contains(&b)
}

pub fn strspn(s: &str, accept: &str) -> usize {
    s.bytes().take_while(|b| in_set(accept, *b)).count()
}

pub fn strcspn(s: &str, reject: &str) -> usize {
    s.bytes().take_while(|b| !in_set(reject, *b)).count()
}

pub fn strspn_from_end(s: &str, accept: &str) -> usize {
    s.bytes().rev().take_while(|b| in_set(accept, *b)).count()
}

pub fn in_charset(s: &str, charset: &str) -> bool {
    s.bytes().all(|b| in_set(charset, b))
}

pub fn chars_intersect(a: &str, b: &str) -> bool {
    a.bytes().any(|c| in_set(b, c))
}

pub fn skip_leading_chars<'a>(s: &'a str, bad: &str) -> &'a str {
    &s[strspn(s, bad)..]
}

pub fn delete_trailing_chars<'a>(s: &'a str, bad: &str) -> &'a str {
    &s[..s.len() - strspn_from_end(s, bad)]
}

/// Strips upstream's idea of whitespace, which is narrower than `str::trim()`'s.
pub fn strstrip(s: &str) -> &str {
    delete_trailing_chars(skip_leading_chars(s, WHITESPACE), WHITESPACE)
}

pub fn delete_chars(s: &str, bad: &str) -> String {
    s.chars()
        .filter(|c| !c.is_ascii() || !in_set(bad, *c as u8))
        .collect()
}

pub fn truncate_nl(s: &str) -> &str {
    &s[..strcspn(s, NEWLINE)]
}

/// The rest of the string after `word`, which must be followed by whitespace or the end.
pub fn first_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    if word.is_empty() {
        return Some(s);
    }
    let p = s.strip_prefix(word)?;
    let rest = skip_leading_chars(p, WHITESPACE);
    (p.is_empty() || rest.len() < p.len()).then_some(rest)
}

pub fn startswith_no_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix.as_bytes()) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

pub fn endswith_no_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let n = s.len().checked_sub(suffix.len())?;
    if s.as_bytes()[n..].eq_ignore_ascii_case(suffix.as_bytes()) {
        s.get(..n)
    } else {
        None
    }
}

/// The rest of the string after the first of `prefixes` that matches.
pub fn startswith_set<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|p| s.strip_prefix(p))
}

/// The string before the first of `suffixes` that matches.
pub fn endswith_set<'a>(s: &'a str, suffixes: &[&str]) -> Option<&'a str> {
    suffixes.iter().find_map(|p| s.strip_suffix(p))
}

pub fn ascii_strcasecmp(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

/// `STRCASE_IN_SET()`.
pub fn strv_case_in(s: &str, set: &[&str]) -> bool {
    set.iter().any(|x| x.eq_ignore_ascii_case(s))
}

pub fn char_is_cc(b: u8) -> bool {
    b < b' ' || b == 127
}

pub fn string_has_cc(s: &str, ok: &str) -> bool {
    s.bytes().any(|b| char_is_cc(b) && !in_set(ok, b))
}

pub fn osc_char_is_valid(b: u8) -> bool {
    (32..127).contains(&b)
}

/// The length of the escape sequence the text starts with, 0 if there is none.
fn ansi_sequence_length(s: &[u8]) -> usize {
    if s.len() < 2 || s[0] != 0x1b {
        return 0;
    }
    match s[1] {
        0x5b => {
            let mut i = 2;
            while s.get(i).is_some_and(|b| (0x30..=0x3f).contains(b)) {
                i += 1;
            }
            while s.get(i).is_some_and(|b| (0x20..=0x2f).contains(b)) {
                i += 1;
            }
            if s.get(i).is_some_and(|b| (0x40..=0x7e).contains(b)) {
                i + 1
            } else {
                0
            }
        }
        0x40..=0x5f => 2,
        _ => 0,
    }
}

/// Start and length of the last escape sequence.
fn previous_ansi_sequence(s: &[u8]) -> Option<(usize, usize)> {
    (0..s.len().saturating_sub(1)).rev().find_map(|i| {
        let l = ansi_sequence_length(&s[i..]);
        (l > 0).then_some((i, l))
    })
}

fn ascii_ellipsize(s: &str, new_length: usize, percent: usize) -> String {
    if s.len() <= new_length {
        return s.into();
    }
    let utf8 = is_locale_utf8();
    match new_length {
        0 => return String::new(),
        1 => return if utf8 { "…" } else { "." }.into(),
        2 if !utf8 => return "..".into(),
        _ => {}
    }
    let need_space = if utf8 { 1 } else { 3 };
    let x = ((new_length - need_space) * percent + 50) / 100;
    let suffix = new_length - x - need_space;
    format!(
        "{}{}{}",
        &s[..x],
        glyph_full(Glyph::Ellipsis, false),
        &s[s.len() - suffix..]
    )
}

/// The start of the last character between `start` and `end`, and the character.
fn find_previous_unichar(s: &[u8], start: usize, end: usize) -> Option<(usize, u32)> {
    let p = (start..end)
        .rev()
        .find(|i| s[*i] & 0xc0 != 0x80)
        .unwrap_or(start);
    let len = utf8_encoded_valid_unichar(&s[p..end]).ok()?;
    if p + len != end {
        return None;
    }
    Some((p, utf8_encoded_to_unichar(&s[p..]).ok()?.0))
}

/// Shortens to `new_length` columns, with the ellipsis at `percent` of the width. `usize::MAX`
/// columns means unlimited. `None` if the string contains characters upstream calls invalid.
pub fn ellipsize(string: &str, new_length: usize, percent: usize) -> Option<String> {
    if new_length == usize::MAX {
        return Some(string.into());
    }
    if new_length == 0 {
        return Some(String::new());
    }

    let s = string.as_bytes();
    let has_ansi_seq = (0..s.len()).any(|i| ansi_sequence_length(&s[i..]) > 0);

    if !has_ansi_seq && ascii_is_valid(s) && !s.contains(&b'\t') {
        return Some(ascii_ellipsize(string, new_length, percent));
    }

    let x = (new_length - 1) * percent / 100;
    let mut k = 0;
    let mut i = 0;
    while i < s.len() {
        let slen = if has_ansi_seq {
            ansi_sequence_length(&s[i..])
        } else {
            0
        };
        if slen > 0 {
            i += slen;
            continue;
        }
        let r = utf8_encoded_valid_unichar(&s[i..]).ok()?;
        let w = unichar_console_width(utf8_encoded_to_unichar(&s[i..]).ok()?.0);
        if k + w > x {
            break;
        }
        k += w;
        i += r;
    }

    let mut ansi = (s.len(), 0);
    let mut t = s.len();
    let mut j = t;
    while t > i && k < new_length {
        if has_ansi_seq && ansi.0 >= t {
            ansi = previous_ansi_sequence(&s[..t]).unwrap_or((0, 0));
        }
        if has_ansi_seq && ansi.1 > 0 && ansi.0 + ansi.1 == t {
            t = ansi.0;
            continue;
        }
        let (tt, c) = find_previous_unichar(s, i, t)?;
        let w = unichar_console_width(c);
        if k + w > new_length {
            break;
        }
        k += w;
        t = tt;
        j = tt;
    }

    if i >= j {
        return Some(string.into());
    }

    if k >= new_length {
        if j < s.len() {
            j += utf8_encoded_valid_unichar(&s[j..]).ok()?;
        } else if i > 0 {
            i = find_previous_unichar(s, 0, i)?.0;
        }
    }

    let mut out = s[..i].to_vec();
    out.extend_from_slice(glyph_full(Glyph::Ellipsis, true).as_bytes());
    if has_ansi_seq {
        let mut p = i;
        while p < j {
            let slen = ansi_sequence_length(&s[p..j]);
            if slen > 0 {
                out.extend_from_slice(&s[p..p + slen]);
                p += slen;
            } else {
                p += utf8_encoded_valid_unichar(&s[p..]).unwrap_or(1);
            }
        }
    }
    out.extend_from_slice(&s[j..]);
    Some(into_string(out))
}

pub const CELLESCAPE_DEFAULT_LENGTH: usize = 64;

/// Escapes into at most `len - 1` characters, for logging what should have been plain ASCII.
pub fn cellescape(s: impl AsRef<[u8]>, len: usize) -> String {
    let mut out = String::new();
    let mut widths: Vec<usize> = Vec::new();
    let mut fits = true;
    for b in s.as_ref() {
        let mut four = String::new();
        cescape_char(*b, &mut four);
        if out.len() + four.len() + 1 > len {
            fits = false;
            break;
        }
        widths.push(four.len());
        out += &four;
    }
    if fits {
        return out;
    }
    for w in widths.iter().rev().take(4) {
        if out.len() + 4 <= len {
            break;
        }
        out.truncate(out.len() - w);
    }
    out += match len.saturating_sub(out.len()) {
        0 | 1 => "",
        2 => ".",
        3 => "..",
        _ => glyph_full(Glyph::Ellipsis, false),
    };
    out
}

/// Expands tabs, drops colour and OSC sequences and trailing carriage returns. `highlight` is a
/// byte range that is moved along.
pub fn strip_tab_ansi(input: &str, highlight: Option<&mut [usize; 2]>) -> String {
    into_string(strip_tab_ansi_bytes(input.as_bytes(), highlight))
}

/// [`strip_tab_ansi`] for text that need not be UTF-8.
pub fn strip_tab_ansi_bytes(s: &[u8], highlight: Option<&mut [usize; 2]>) -> Vec<u8> {
    #[derive(PartialEq)]
    enum State {
        Other,
        Escape,
        Csi,
        Osc,
        OscClosing,
    }
    let offsets = highlight.as_deref().copied().unwrap_or([0, 0]);
    let mut shift = [0usize; 2];
    let mut advance = |at: usize, by: usize| {
        for (shift, offset) in shift.iter_mut().zip(offsets) {
            if at < offset {
                *shift += by;
            }
        }
    };

    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut state = State::Other;
    let mut begin = 0;
    let mut n_carriage_returns = 0;
    let mut i = 0;
    while i <= s.len() {
        let c = s.get(i).copied();
        match state {
            State::Other => match c {
                None => {}
                Some(b'\r') => n_carriage_returns += 1,
                Some(c) => {
                    if c == b'\n' {
                        n_carriage_returns = 0;
                    }
                    out.extend(std::iter::repeat_n(b'\r', n_carriage_returns));
                    n_carriage_returns = 0;
                    match c {
                        0x1b => state = State::Escape,
                        b'\t' => {
                            out.extend_from_slice(b"        ");
                            advance(i, 7);
                        }
                        _ => out.push(c),
                    }
                }
            },
            State::Escape => match c {
                None => {
                    out.push(0x1b);
                    advance(i, 1);
                }
                Some(b'[') => {
                    state = State::Csi;
                    begin = i + 1;
                }
                Some(b']') => {
                    state = State::Osc;
                    begin = i + 1;
                }
                Some(c) => {
                    out.extend([0x1b, c]);
                    advance(i, 1);
                    state = State::Other;
                }
            },
            State::Csi => match c {
                Some(b'm') => state = State::Other,
                Some(b'0'..=b'9' | b';' | b':') => {}
                _ => {
                    out.extend_from_slice(b"\x1b[");
                    advance(i, 2);
                    state = State::Other;
                    i = begin;
                    continue;
                }
            },
            // 0x9c terminates an OSC too, but it is also part of valid UTF-8.
            State::Osc => match c {
                Some(0x07) => state = State::Other,
                Some(0x1b) => state = State::OscClosing,
                Some(c) if osc_char_is_valid(c) => {}
                _ => {
                    out.extend_from_slice(b"\x1b]");
                    advance(i, 2);
                    state = State::Other;
                    i = begin;
                    continue;
                }
            },
            State::OscClosing => match c {
                Some(0x5c) => state = State::Other,
                _ => {
                    out.extend_from_slice(b"\x1b]");
                    advance(i, 2);
                    state = State::Other;
                    i = begin;
                    continue;
                }
            },
        }
        i += 1;
    }
    if let Some(h) = highlight {
        h[0] += shift[0];
        h[1] += shift[1];
    }
    out
}

/// Appends with a separator in between, unless one side is missing.
pub fn strextend_with_separator(x: &mut String, separator: &str, s: &str) {
    if !x.is_empty() {
        x.push_str(separator);
    }
    x.push_str(s);
}

pub fn split_pair<'a>(s: &'a str, sep: &str) -> Result<(&'a str, &'a str)> {
    if sep.is_empty() {
        return Err(Errno::EINVAL);
    }
    s.split_once(sep).ok_or(Errno::EINVAL)
}

/// Stores the value and reports whether it was a different one.
pub fn free_and_strdup(p: &mut Option<String>, s: Option<&str>) -> bool {
    if p.as_deref() == s {
        return false;
    }
    *p = s.map(String::from);
    true
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct StringSafeFlags: u32 {
        const ASCII = 1 << 0;
        const ALLOW_EMPTY = 1 << 1;
        const ALLOW_NEWLINES = 1 << 2;
        const ALLOW_BACKSLASHES = 1 << 3;
        const ALLOW_QUOTES = 1 << 4;
        const ALLOW_GLOBS = 1 << 5;
        const FILENAME = 1 << 6;
        const FILENAME_PART = 1 << 7;
        const DISALLOW_WHITESPACE = 1 << 8;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct VersionFlags: u32 {
        const ALLOW_EMPTY = 1 << 0;
        const ALLOW_UNDERSCORE = 1 << 1;
        const ALLOW_PLUS = 1 << 2;
    }
}

pub fn string_is_safe(p: &str, flags: StringSafeFlags) -> bool {
    use StringSafeFlags as F;
    if p.is_empty() && !flags.contains(F::ALLOW_EMPTY) {
        return false;
    }
    if !flags.contains(F::ASCII) && !utf8_is_valid(p) {
        return false;
    }
    for t in p.bytes() {
        if (t < b' ' && t != b'\n')
            || t == 0x7f
            || (!flags.contains(F::ALLOW_NEWLINES) && t == b'\n')
            || (!flags.contains(F::ALLOW_BACKSLASHES) && t == b'\\')
            || (!flags.contains(F::ALLOW_QUOTES) && in_set(QUOTES, t))
            || (!flags.contains(F::ALLOW_GLOBS) && in_set(GLOB_CHARS, t))
            || (flags.contains(F::DISALLOW_WHITESPACE) && in_set(WHITESPACE, t))
            || (flags.contains(F::ASCII) && t >= 0x80)
        {
            return false;
        }
    }
    if flags.contains(F::FILENAME) && !crate::path_util::filename_is_valid(p) {
        return false;
    }
    !flags.contains(F::FILENAME_PART) || crate::path_util::filename_part_is_valid(p)
}

pub fn version_is_valid(s: &str, flags: VersionFlags) -> bool {
    if s.is_empty() && !flags.contains(VersionFlags::ALLOW_EMPTY) {
        return false;
    }
    crate::path_util::filename_part_is_valid(s)
        && s.bytes().all(|b| {
            in_set(ALPHANUMERICAL, b)
                || in_set(".-~^", b)
                || (b == b'_' && flags.contains(VersionFlags::ALLOW_UNDERSCORE))
                || (b == b'+' && flags.contains(VersionFlags::ALLOW_PLUS))
        })
}

/// Overwrites the memory of a passphrase before dropping it.
pub fn string_erase(x: &mut String) {
    // SAFETY: only zero bytes are written, which are valid UTF-8.
    let v = unsafe { x.as_bytes_mut() };
    // SAFETY: exactly the memory of the slice, which nobody else has.
    unsafe { libc::explicit_bzero(v.as_mut_ptr().cast(), v.len()) };
    x.clear();
}

/// The first `n_lines` lines, and whether something other than newlines was cut.
pub fn string_truncate_lines(s: &str, n_lines: usize) -> (String, bool) {
    let mut p = 0;
    let mut e = 0;
    let mut n = 0;
    loop {
        let k = strcspn(&s[p..], "\n");
        if p + k == s.len() {
            if k > 0 && n < n_lines {
                e = p + k;
            }
            break;
        }
        if n >= n_lines {
            break;
        }
        if k > 0 {
            e = p + k;
        }
        p += k + 1;
        n += 1;
    }
    (s[..e].into(), !in_charset(&s[e..], "\n"))
}

/// The i'th line, empty if there are fewer, and whether more follow.
pub fn string_extract_line(s: &str, i: usize) -> (&str, bool) {
    let mut p = s;
    for _ in 0..i {
        match p.split_once('\n') {
            Some((_, rest)) => p = rest,
            None => return ("", false),
        }
    }
    match p.split_once('\n') {
        Some((line, rest)) => (line, !rest.is_empty()),
        None => (p, false),
    }
}

/// The first of `words` that occurs in the string. Without separators it is split at runs of
/// whitespace, with them every single separator counts.
pub fn string_contains_word_strv<'a>(
    string: &str,
    separators: Option<&str>,
    words: &'a [&'a str],
) -> Result<Option<&'a str>> {
    let flags = if separators.is_some() {
        ExtractFlags::DONT_COALESCE_SEPARATORS
    } else {
        ExtractFlags::empty()
    };
    let mut p = Some(string);
    while let Some(w) = extract_first_word(&mut p, separators, flags)? {
        if let Some(found) = words.iter().find(|x| **x == w) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

pub fn string_contains_word(string: &str, separators: Option<&str>, word: &str) -> Result<bool> {
    Ok(string_contains_word_strv(string, separators, &[word])?.is_some())
}

pub fn streq_skip_trailing_chars(a: &str, b: &str, ok: &str) -> bool {
    let n = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
    a.bytes()
        .skip(n)
        .chain(b.bytes().skip(n))
        .all(|c| in_set(ok, c))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MakeCStringMode {
    RefuseTrailingNul,
    AllowTrailingNul,
    RequireTrailingNul,
}

pub fn make_cstring(s: &[u8], mode: MakeCStringMode) -> Result<&[u8]> {
    match s.iter().position(|b| *b == 0) {
        None if mode == MakeCStringMode::RequireTrailingNul => Err(Errno::EINVAL),
        None => Ok(s),
        Some(i) if i + 1 < s.len() || mode == MakeCStringMode::RefuseTrailingNul => {
            Err(Errno::EINVAL)
        }
        Some(i) => Ok(&s[..i]),
    }
}

/// What follows `needle` in the first line that starts with it.
pub fn find_line_startswith<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    let mut at = haystack.find(needle)?;
    while at > 0 && haystack.as_bytes()[at - 1] != b'\n' {
        let mut next = at + 1;
        while !haystack.is_char_boundary(next) {
            next += 1;
        }
        at = next + haystack[next..].find(needle)?;
    }
    Some(&haystack[at + needle.len()..])
}

/// The text from the first line equal to `needle` on.
pub fn find_line<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    let p = find_line_startswith(haystack, needle)?;
    (p.is_empty() || in_set(NEWLINE, p.as_bytes()[0]))
        .then(|| &haystack[haystack.len() - p.len() - needle.len()..])
}

/// The text after the first line equal to `needle`.
pub fn find_line_after<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    let p = find_line_startswith(haystack, needle)?;
    match p.as_bytes().first() {
        None => Some(p),
        Some(b) if in_set(NEWLINE, *b) => Some(&p[1..]),
        Some(_) => None,
    }
}

/// Damerau-Levenshtein distance over bytes.
pub fn strlevenshtein(x: &str, y: &str) -> usize {
    let (x, y) = (x.as_bytes(), y.as_bytes());
    let mut t0 = vec![0; y.len() + 1];
    let mut t1: Vec<usize> = (0..=y.len()).collect();
    let mut t2 = vec![0; y.len() + 1];
    for i in 0..x.len() {
        t2[0] = i + 1;
        for j in 0..y.len() {
            t2[j + 1] = t1[j] + usize::from(x[i] != y[j]);
            if i > 0 && j > 0 && x[i - 1] == y[j] && x[i] == y[j - 1] {
                t2[j + 1] = t2[j + 1].min(t0[j - 1] + 1);
            }
            t2[j + 1] = t2[j + 1].min(t1[j + 1] + 1).min(t2[j] + 1);
        }
        std::mem::swap(&mut t0, &mut t1);
        std::mem::swap(&mut t1, &mut t2);
    }
    t1[y.len()]
}

/// The text from the last occurrence on, ignoring ASCII case.
pub fn strrstr_no_case<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    haystack
        .char_indices()
        .map(|(i, _)| i)
        .chain([haystack.len()])
        .rev()
        .map(|i| &haystack[i..])
        .find(|p| startswith_no_case(p, needle).is_some())
}

/// `None` if the strings are identical.
pub fn str_common_prefix(a: &str, b: &str) -> Option<usize> {
    (a != b).then(|| a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count())
}

fn is_valid_version_char(a: u8) -> bool {
    a.is_ascii_alphanumeric() || matches!(a, b'~' | b'-' | b'^' | b'.')
}

/// Version comparison according to UAPI.10.
pub fn strverscmp_improved(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    let first = |s: &[u8]| s.first().copied().unwrap_or(0);
    let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
    let alphas = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_alphabetic()).count();

    loop {
        a = &a[a.iter().take_while(|c| !is_valid_version_char(**c)).count()..];
        b = &b[b.iter().take_while(|c| !is_valid_version_char(**c)).count()..];

        // The order of these checks is what orders 1~rc1 < 1 < 1-1 < 1^post1 < 1.1.
        for (i, sep) in b"~-^.".iter().copied().enumerate() {
            if i == 1 && (a.is_empty() || b.is_empty()) {
                return first(a).cmp(&first(b));
            }
            if first(a) == sep || first(b) == sep {
                let r = (first(a) != sep).cmp(&(first(b) != sep));
                if r.is_ne() {
                    return r;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }

        let (na, nb);
        if first(a).is_ascii_digit() || first(b).is_ascii_digit() {
            let (da, db) = (digits(a), digits(b));
            let r = (da > 0).cmp(&(db > 0));
            if r.is_ne() {
                return r;
            }
            let za = a[..da].iter().take_while(|c| **c == b'0').count();
            let zb = b[..db].iter().take_while(|c| **c == b'0').count();
            let r = (da - za)
                .cmp(&(db - zb))
                .then_with(|| a[za..da].cmp(&b[zb..db]));
            if r.is_ne() {
                return r;
            }
            (na, nb) = (da, db);
        } else {
            (na, nb) = (alphas(a), alphas(b));
            let n = na.min(nb);
            let r = a[..n].cmp(&b[..n]).then(na.cmp(&nb));
            if r.is_ne() {
                return r;
            }
        }
        a = &a[na..];
        b = &b[nb..];
    }
}

#[cfg(test)]
#[path = "tests/string_util.rs"]
mod tests;
