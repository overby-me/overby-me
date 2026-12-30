//! `archive_string.c`: names in archives are in UTF-8, those in the file system in the character set of the environment. Mostly these
//! are the same, but not in the C locale. What comes out of an archive is also composed (NFC).

use std::borrow::Cow;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;

use crate::composition::{COMBINING_CLASSES, COMPOSITIONS, DECOMPOSABLE_BLOCKS};
use crate::until_nul;

// Of glibc. The crate libc does not have them for it.
unsafe extern "C" {
    fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void;
    fn iconv(
        cd: *mut c_void,
        input: *mut *mut c_char,
        input_left: *mut usize,
        output: *mut *mut c_char,
        output_left: *mut usize,
    ) -> usize;
    fn iconv_close(cd: *mut c_void) -> c_int;
}

struct Iconv(*mut c_void);

impl Iconv {
    fn new(to: &CStr, from: &CStr) -> Option<Self> {
        // SAFETY: both are strings.
        let cd = unsafe { iconv_open(to.as_ptr(), from.as_ptr()) };
        (cd.addr() != usize::MAX).then_some(Self(cd))
    }

    /// `None` if a character has no counterpart, or if `s` is not valid.
    fn convert(&self, s: &[u8]) -> Option<Vec<u8>> {
        let mut input = s.to_vec();
        let (mut p, mut left) = (input.as_mut_ptr().cast::<c_char>(), input.len());
        let mut out = vec![0u8; s.len() * 2 + 16];
        let mut used = 0;
        while left > 0 {
            let mut o = out[used..].as_mut_ptr().cast::<c_char>();
            let mut room = out.len() - used;
            // SAFETY: the pointers and lengths are those of the two buffers, of which the first is a copy that is ours.
            let r = unsafe { iconv(self.0, &mut p, &mut left, &mut o, &mut room) };
            let too_big = || io::Error::last_os_error().raw_os_error() == Some(libc::E2BIG);
            used = out.len() - room;
            match r {
                0 => break,
                usize::MAX if too_big() => out.resize(out.len() * 2, 0),
                _ => return None,
            }
        }
        out.truncate(used);
        Some(out)
    }
}

impl Drop for Iconv {
    fn drop(&mut self) {
        // SAFETY: it is ours, and not used again.
        unsafe { iconv_close(self.0) };
    }
}

/// The character set of the environment, which `setlocale()` chose.
pub enum Charset {
    Utf8,
    Other(CString),
}

impl Charset {
    pub fn of_environment() -> Self {
        // SAFETY: always returns a string.
        let name = unsafe { libc::nl_langinfo(libc::CODESET) };
        // SAFETY: it is valid until the next call of this or of setlocale(), and copied before that.
        let name = unsafe { CStr::from_ptr(name) };
        let upper = name.to_bytes().to_ascii_uppercase();
        if matches!(upper.as_slice(), b"UTF-8" | b"UTF8") {
            Self::Utf8
        } else {
            Self::Other(name.to_owned())
        }
    }

    /// For a name in an archive. `None` if it cannot be converted.
    pub fn decode(&self, s: &[u8]) -> Option<Vec<u8>> {
        let s = compose(&valid(until_nul(s))?)?;
        match self {
            Self::Utf8 => Some(s.into_bytes()),
            Self::Other(name) => convert(s.as_bytes(), name, c"UTF-8"),
        }
    }

    /// For a name in the file system. `None` if it cannot be converted.
    pub fn encode(&self, s: &[u8]) -> Option<Vec<u8>> {
        match self {
            Self::Utf8 => valid(s).map(|s| s.into_owned().into_bytes()),
            Self::Other(name) => convert(s, c"UTF-8", name),
        }
    }

    /// As [`Self::encode`], for formats of others.
    pub fn encode_utf16(&self, s: &[u8]) -> Option<Vec<u16>> {
        let s = self.encode(s)?;
        Some(String::from_utf8_lossy(&s).encode_utf16().collect())
    }
}

fn convert(s: &[u8], to: &CStr, from: &CStr) -> Option<Vec<u8>> {
    match Iconv::new(to, from) {
        Some(iconv) => iconv.convert(s),
        None => s.is_ascii().then(|| s.to_vec()),
    }
}

/// A name in UTF-8, or in the variant (CESU-8) that writes characters beyond the first 64K as two surrogates.
fn valid(mut s: &[u8]) -> Option<Cow<'_, str>> {
    let mut out = String::new();
    loop {
        let e = match std::str::from_utf8(s) {
            Ok(s) if out.is_empty() => return Some(Cow::Borrowed(s)),
            Ok(s) => return Some(Cow::Owned(out + s)),
            Err(e) => e,
        };
        let (good, bad) = s.split_at(e.valid_up_to());
        out += std::str::from_utf8(good).ok()?;
        let [
            0xED,
            a @ 0xA0..=0xAF,
            b @ 0x80..=0xBF,
            0xED,
            c @ 0xB0..=0xBF,
            d @ 0x80..=0xBF,
            rest @ ..,
        ] = bad
        else {
            return None;
        };
        let bits = |a: &u8, b: &u8| u32::from(a & 0xF) << 6 | u32::from(b & 0x3F);
        out.push(char::from_u32(0x10000 + (bits(a, b) << 10) + bits(c, d))?);
        s = rest;
    }
}

fn combining_class(c: char) -> u8 {
    let c = u32::from(c);
    let i = COMBINING_CLASSES.partition_point(|e| e.1 < c);
    COMBINING_CLASSES
        .get(i)
        .filter(|e| e.0 <= c)
        .map_or(0, |e| e.2)
}

fn is_decomposable(c: char) -> bool {
    let block = u32::from(c) >> 8;
    DECOMPOSABLE_BLOCKS
        .iter()
        .any(|e| (e.0..=e.1).contains(&block))
}

fn composition(a: char, b: char) -> Option<char> {
    let key = (a.into(), b.into());
    let i = COMPOSITIONS
        .binary_search_by_key(&key, |e| (e.0, e.1))
        .ok()?;
    char::from_u32(COMPOSITIONS[i].2)
}

const HANGUL_S: u32 = 0xAC00;
const HANGUL_L: u32 = 0x1100;
const HANGUL_V: u32 = 0x1161;
const HANGUL_T: u32 = 0x11A7;

/// `None` if the first one is not the start of a syllable, `Some(None)` if the second one does not belong to it.
fn hangul(a: char, b: char) -> Option<Option<char>> {
    let (a, b) = (u32::from(a), u32::from(b));
    let (l, s) = (a.wrapping_sub(HANGUL_L), a.wrapping_sub(HANGUL_S));
    let together = if l < 19 {
        let v = b.wrapping_sub(HANGUL_V);
        (v < 21).then(|| HANGUL_S + (l * 21 + v) * 28)
    } else if s < 19 * 21 * 28 && s.is_multiple_of(28) {
        let t = b.wrapping_sub(HANGUL_T);
        (1..28).contains(&t).then(|| a + t)
    } else {
        return None;
    };
    Some(together.and_then(char::from_u32))
}

/// So many characters after a first one are considered.
const FOLLOWING_MAX: usize = 10;

/// The marks that follow a character, in the order of their classes.
struct Marks<'a> {
    marks: Vec<char>,
    rest: std::str::Chars<'a>,
    /// Class of the last one.
    last: u8,
    /// Class of the one that was looked at last, if there was one.
    looked: Option<u8>,
}

impl Marks<'_> {
    /// `None` if there are too many.
    fn collect(&mut self) -> Option<()> {
        while self.marks.len() < FOLLOWING_MAX {
            let mut rest = self.rest.clone();
            let next = rest.next();
            self.looked = next.map(combining_class);
            let (Some(c), Some(class)) = (next, self.looked) else {
                return Some(());
            };
            if self.last >= class && self.last != 228 && class != 228 {
                return Some(());
            }
            self.rest = rest;
            self.last = class;
            self.marks.push(c);
        }
        None
    }
}

/// `archive_string_normalize_C()`: Form C of a name. `None` if a character has more marks than this can handle.
fn compose(s: &str) -> Option<String> {
    if s.is_ascii() {
        return Some(s.to_owned());
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s.chars();
    'first: while let Some(mut c) = rest.next() {
        while let Some(second) = rest.next() {
            if !is_decomposable(second) {
                out.push(c);
                c = second;
                continue;
            }
            let syllable = hangul(c, second);
            if let Some(together) = syllable.unwrap_or_else(|| composition(c, second)) {
                c = together;
                continue;
            }
            if syllable.is_some() || combining_class(second) == 0 {
                out.push(c);
                c = second;
                continue;
            }
            rest = compose_marks(&mut out, c, second, rest)?;
            continue 'first;
        }
        out.push(c);
    }
    Some(out)
}

/// A character and the marks from `first` on. Returns what comes after them.
fn compose_marks<'a>(
    out: &mut String,
    mut c: char,
    first: char,
    rest: std::str::Chars<'a>,
) -> Option<std::str::Chars<'a>> {
    let mut m = Marks {
        marks: vec![first],
        rest,
        last: combining_class(first),
        looked: None,
    };
    m.collect()?;
    let mut i = 1;
    while i < m.marks.len() {
        let mark = m.marks[i];
        let Some(together) = composition(c, mark) else {
            i += 1;
            continue;
        };
        c = together;
        m.marks.remove(i);
        if i > 0 && i == m.marks.len() && m.looked == Some(m.last) {
            // Marks that were behind this one
            m.last = combining_class(m.marks[i - 1]);
            m.collect()?;
        }
        i = 0;
    }
    out.push(c);
    out.extend(&m.marks);
    if m.looked == Some(m.last) {
        let mut rest = m.rest.clone();
        while let Some(mark) = rest.next() {
            let class = combining_class(mark);
            if m.last > class {
                break;
            }
            m.rest = rest.clone();
            m.last = class;
            out.push(mark);
        }
    }
    Some(m.rest)
}

#[cfg(test)]
#[path = "tests/charset.rs"]
mod tests;
