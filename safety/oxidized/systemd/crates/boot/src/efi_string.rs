//! `src/boot/efi-string.c`: strings of 8 and 16 bit characters, numbers, patterns, `printf()`.
//!
//! What comes from a file is a `[u8]`, and like in C it ends at the first NUL or with the slice. What the firmware takes and gives is a
//! [`CStr16`] or a [`CString16`]. The functions here that both kinds need are generic over [`Char`].
//!
//! `printf()` with its formats is `core::fmt`: a string of the firmware is `{}`, `%m` is an [`EFI_STATUS`] as `{}`. Where upstream makes a
//! string with `xasprintf()` that is more than a message, as in paths, [`concat16!`](crate::concat16) keeps every unit as it is.

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt::{self, Write};
use core::ops::Deref;
use core::{ptr, slice};

use crate::efi::{EFI_ERROR_MASK, EFI_STATUS};

/// `char` or `char16_t`
pub trait Char: Copy + Eq + Ord + From<u8> {
    const NUL: Self;

    fn to_lower(self) -> Self;
}

impl Char for u8 {
    const NUL: Self = 0;

    fn to_lower(self) -> Self {
        self.to_ascii_lowercase()
    }
}

impl Char for u16 {
    const NUL: Self = 0;

    fn to_lower(self) -> Self {
        if (u16::from(b'A')..=u16::from(b'Z')).contains(&self) {
            self + u16::from(b'a' - b'A')
        } else {
            self
        }
    }
}

pub fn strnlen<C: Char>(s: &[C], n: usize) -> usize {
    s.iter().take(n).take_while(|c| **c != C::NUL).count()
}

pub fn strlen<C: Char>(s: &[C]) -> usize {
    strnlen(s, usize::MAX)
}

/// What C sees of `s`: everything before the first NUL.
pub fn cut<C: Char>(s: &[C]) -> &[C] {
    &s[..strlen(s)]
}

pub fn strtolower<C: Char>(s: &mut [C]) {
    let n = strlen(s);
    for c in &mut s[..n] {
        *c = c.to_lower();
    }
}

/// `None` is NULL and comes first.
pub fn strncmp<C: Char>(a: Option<&[C]>, b: Option<&[C]>, n: usize) -> Ordering {
    let first = |s: &&[C]| s.len().min(n);
    match (a.map(cut), b.map(cut)) {
        (Some(a), Some(b)) => a[..first(&a)].cmp(&b[..first(&b)]),
        (a, b) => a.is_some().cmp(&b.is_some()),
    }
}

/// `None` is NULL and comes first.
pub fn strncasecmp<C: Char>(a: Option<&[C]>, b: Option<&[C]>, n: usize) -> Ordering {
    let lower = |s: &[C]| -> Vec<C> { cut(s).iter().take(n).map(|c| c.to_lower()).collect() };
    match (a, b) {
        (Some(a), Some(b)) => lower(a).cmp(&lower(b)),
        (a, b) => a.is_some().cmp(&b.is_some()),
    }
}

pub fn strneq<C: Char>(a: &[C], b: &[C], n: usize) -> bool {
    strncmp(Some(a), Some(b), n).is_eq()
}

pub fn streq<C: Char>(a: &[C], b: &[C]) -> bool {
    strneq(a, b, usize::MAX)
}

pub fn strncaseeq<C: Char>(a: &[C], b: &[C], n: usize) -> bool {
    strncasecmp(Some(a), Some(b), n).is_eq()
}

pub fn strcaseeq<C: Char>(a: &[C], b: &[C]) -> bool {
    strncaseeq(a, b, usize::MAX)
}

/// The index of the first `c`. A NUL is found at the end.
pub fn strchr<C: Char>(s: &[C], c: C) -> Option<usize> {
    let s = cut(s);
    if c == C::NUL {
        Some(s.len())
    } else {
        s.iter().position(|x| *x == c)
    }
}

pub fn strspn<C: Char>(s: &[C], good: &[C]) -> usize {
    cut(s).iter().take_while(|c| cut(good).contains(c)).count()
}

pub fn strcspn<C: Char>(s: &[C], bad: &[C]) -> usize {
    cut(s).iter().take_while(|c| !cut(bad).contains(c)).count()
}

/// What comes after `prefix`.
pub fn startswith<'a, C: Char>(s: &'a [C], prefix: &[C]) -> Option<&'a [C]> {
    cut(s).strip_prefix(cut(prefix))
}

pub fn startswith_no_case<'a, C: Char>(s: &'a [C], prefix: &[C]) -> Option<&'a [C]> {
    let (s, n) = (cut(s), strlen(prefix));
    (s.len() >= n && strcaseeq(&s[..n], prefix)).then(|| &s[n..])
}

/// What comes before `suffix`.
pub fn endswith_no_case<'a, C: Char>(s: &'a [C], suffix: &[C]) -> Option<&'a [C]> {
    let s = cut(s);
    let n = s.len().checked_sub(strlen(suffix))?;
    strcaseeq(&s[n..], suffix).then(|| &s[..n])
}

/// The code of a character, or None if the sequence is bad, and how long it is.
fn utf8_to_unichar(utf8: &[u8]) -> (usize, Option<u32>) {
    let first = u32::from(utf8[0]);
    let (len, mut unichar) = match first {
        0..0x80 => return (1, Some(first)),
        0xc0..0xe0 => (2, first & 0x1f),
        0xe0..0xf0 => (3, first & 0x0f),
        0xf0..0xf8 => (4, first & 0x07),
        0xf8..0xfc => (5, first & 0x03),
        0xfc..0xfe => (6, first & 0x01),
        _ => return (1, None),
    };
    let Some(rest) = utf8.get(1..len) else {
        return (len, None);
    };
    for b in rest {
        if b & 0xc0 != 0x80 {
            return (len, None);
        }
        unichar = unichar << 6 | u32::from(b & 0x3f);
    }
    (len, Some(unichar))
}

/// From UTF-8 to UCS-2. What is invalid, incomplete or beyond that is left out.
pub fn xstr8_to_16(str8: &[u8]) -> CString16 {
    let mut rest = cut(str8);
    let mut units = Vec::with_capacity(rest.len() + 1);
    while !rest.is_empty() {
        let (len, unichar) = utf8_to_unichar(rest);
        rest = rest.get(len..).unwrap_or_default();
        match unichar {
            // An overlong NUL ends the string for everybody who reads it.
            Some(0) => break,
            Some(c @ (0..0xd800 | 0xe000..0x10000)) => units.push(c as u16),
            _ => {}
        }
    }
    CString16::from_units(&units)
}

/// None if there is something else than ASCII.
pub fn xstr16_to_ascii(str16: &[u16]) -> Option<Vec<u8>> {
    cut(str16)
        .iter()
        .map(|c| u8::try_from(*c).ok().filter(u8::is_ascii))
        .collect()
}

/// The end of a pattern without `*`: whether it matches, and where the next one begins in both strings if there is one.
type Prefix = (bool, Option<(usize, usize)>);

fn efi_fnmatch_prefix(pattern: &[u16], haystack: &[u16]) -> Prefix {
    const NO: Prefix = (false, None);
    let at = |s: &[u16], i: usize| s.get(i).copied().unwrap_or(0);
    let is = |c: u16, b: u8| c == u16::from(b);
    let (mut p, mut h) = (0, 0);
    loop {
        let (pc, hc) = (at(pattern, p), at(haystack, h));
        if pc == 0 {
            return (hc == 0, None);
        } else if is(pc, b'\\') {
            p += 1;
            // Something has to follow, and to match.
            if at(pattern, p) == 0 || at(pattern, p) != hc {
                return NO;
            }
        } else if is(pc, b'?') {
            if hc == 0 {
                return NO;
            }
        } else if is(pc, b'*') {
            while is(at(pattern, p), b'*') {
                p += 1;
            }
            return (true, Some((p, h)));
        } else if is(pc, b'[') {
            if hc == 0 {
                return NO;
            }
            match efi_fnmatch_set(pattern, p, hc) {
                Some(end) => p = end,
                None => return NO,
            }
        } else if pc != hc {
            return NO;
        }
        p += 1;
        h += 1;
    }
}

/// Where the set that begins at `p` ends, if `c` is in it.
fn efi_fnmatch_set(pattern: &[u16], mut p: usize, c: u16) -> Option<usize> {
    let at = |i: usize| pattern.get(i).copied().unwrap_or(0);
    let is = |c: u16, b: u8| c == u16::from(b);
    let (mut first, mut can_range, mut found) = (true, true, false);
    loop {
        p += 1;
        if at(p) == 0 {
            return None;
        }
        if is(at(p), b'\\') {
            p += 1;
            if at(p) == 0 {
                return None;
            }
            found |= at(p) == c;
            can_range = true;
        } else if is(at(p), b']') && !first {
            return found.then_some(p);
        } else if is(at(p), b'-') && can_range && !first && !is(at(p + 1), b']') {
            let low = at(p - 1);
            p += 1;
            if is(at(p), b'\\') {
                p += 1;
            }
            if at(p) == 0 {
                return None;
            }
            found |= low <= c && c <= at(p);
            // Ranges have no chains: [a-c-f] is [-abcf].
            can_range = false;
        } else {
            found |= at(p) == c;
            can_range = true;
        }
        first = false;
    }
}

/// Like fnmatch(3), with fewer features.
pub fn efi_fnmatch(pattern: &[u16], haystack: &[u16]) -> bool {
    // A pattern is a chain of simple ones with `*` between them. The first has to match at the start and the last at the end, the others
    // somewhere in this order. That needs no backtracking, which could take forever with the right input.
    let (mut pattern, mut haystack) = (cut(pattern), cut(haystack));
    let mut first = true;
    loop {
        let (matches, tail) = efi_fnmatch_prefix(pattern, haystack);
        if first && (!matches || tail.is_none()) {
            return matches;
        }
        first = false;
        match tail {
            Some((p, h)) => (pattern, haystack) = (&pattern[p..], &haystack[h..]),
            None if matches => return true,
            None => match haystack {
                [] => return false,
                [_, rest @ ..] => haystack = rest,
            },
        }
    }
}

/// The number at the beginning of `s`, and what follows it.
pub fn parse_number_tail<C: Char>(s: &[C]) -> Option<(u64, &[C])> {
    let s = cut(s);
    let mut u = 0u64;
    let mut n = 0;
    while let Some(digit) = s
        .get(n)
        .and_then(|c| (b'0'..=b'9').position(|d| C::from(d) == *c))
    {
        u = u.checked_mul(10)?.checked_add(digit as u64)?;
        n += 1;
    }
    (n > 0).then(|| (u, &s[n..]))
}

/// `parse_number8()` and `parse_number16()` without a pointer for the tail: nothing may follow.
pub fn parse_number<C: Char>(s: &[C]) -> Option<u64> {
    parse_number_tail(s)
        .filter(|(_, tail)| tail.is_empty())
        .map(|(u, _)| u)
}

pub fn parse_boolean(v: &[u8]) -> Option<bool> {
    match cut(v) {
        b"1" | b"yes" | b"y" | b"true" | b"t" | b"on" => Some(true),
        b"0" | b"no" | b"n" | b"false" | b"f" | b"off" => Some(false),
        _ => None,
    }
}

/// The next line that has a key and a value with one of `sep` between them. Lines without, empty lines and comments are skipped. `pos` is
/// where to begin, and afterwards where the next line is.
pub fn line_get_key_value<'a>(
    s: &'a [u8],
    sep: &[u8],
    pos: &mut usize,
) -> Option<(&'a [u8], &'a [u8])> {
    let s = cut(s);
    loop {
        let rest = s.get(*pos..).filter(|r| !r.is_empty())?;
        let len = rest
            .iter()
            .position(|c| b"\n\r".contains(c))
            .unwrap_or(rest.len());
        *pos += len + usize::from(len < rest.len());

        let blank = |c: &u8| b" \t".contains(c);
        let mut line = &rest[..len];
        while let [c, tail @ ..] = line
            && blank(c)
        {
            line = tail;
        }
        while let [head @ .., c] = line
            && blank(c)
        {
            line = head;
        }
        if line.first() == Some(&b'#') {
            continue;
        }

        let Some(n) = line.iter().position(|c| cut(sep).contains(c)) else {
            continue;
        };
        let (key, mut value) = line.split_at(n);
        value = &value[strspn(value, sep)..];
        if let [q @ (b'"' | b'\''), quoted @ ..] = value
            && value.last() == Some(q)
        {
            value = &quoted[..quoted.len().saturating_sub(1)];
        }
        return Some((key, value));
    }
}

pub fn hexdump(data: &[u8]) -> CString16 {
    let digit = |n: u8| u16::from(b"0123456789abcdef"[usize::from(n)]);
    let units: Vec<u16> = data
        .iter()
        .flat_map(|b| [digit(b >> 4), digit(b & 0x0f)])
        .collect();
    CString16::from_units(&units)
}

/// Compares versions, with `-` and `.` as separators. The order is described at length in upstream's `src/fundamental/string-util.c`.
pub fn strverscmp_improved(a: &[u16], b: &[u16]) -> Ordering {
    let digit = |c: &u16| u8::try_from(*c).is_ok_and(|c| c.is_ascii_digit());
    let alpha = |c: &u16| u8::try_from(*c).is_ok_and(|c| c.is_ascii_alphabetic());
    let valid = |c: &u16| digit(c) || alpha(c) || b"~-^.".iter().any(|x| u16::from(*x) == *c);
    let (mut a, mut b) = (cut(a), cut(b));
    loop {
        a = &a[a.iter().position(valid).unwrap_or(a.len())..];
        b = &b[b.iter().position(valid).unwrap_or(b.len())..];

        for prefix in b"~-^." {
            let (has_a, has_b) = (
                a.first() == Some(&u16::from(*prefix)),
                b.first() == Some(&u16::from(*prefix)),
            );
            if has_a != has_b {
                // With the prefix is older.
                return has_b.cmp(&has_a);
            }
            if has_a {
                (a, b) = (&a[1..], &b[1..]);
            }
            // The longer one is newer, but not if it goes on with `~`.
            if *prefix == b'~' && (a.is_empty() || b.is_empty()) {
                return a.first().cmp(&b.first());
            }
        }

        let (aa, bb);
        if a.first().is_some_and(digit) || b.first().is_some_and(digit) {
            (aa, bb) = (segment(a, digit), segment(b, digit));
            // Numbers are newer than letters.
            let r = aa.is_empty().cmp(&bb.is_empty()).reverse();
            if r.is_ne() {
                return r;
            }
            let zeros = |s: &[u16]| s.iter().take_while(|c| **c == u16::from(b'0')).count();
            let (na, nb) = (&aa[zeros(aa)..], &bb[zeros(bb)..]);
            let r = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if r.is_ne() {
                return r;
            }
        } else {
            (aa, bb) = (segment(a, alpha), segment(b, alpha));
            let n = aa.len().min(bb.len());
            let r = aa[..n].cmp(&bb[..n]).then_with(|| aa.len().cmp(&bb.len()));
            if r.is_ne() {
                return r;
            }
        }
        (a, b) = (&a[aa.len()..], &b[bb.len()..]);
    }
}

fn segment(s: &[u16], belongs: impl Fn(&u16) -> bool) -> &[u16] {
    &s[..s.iter().take_while(|c| belongs(c)).count()]
}

const WARNINGS: [&str; 8] = [
    "Success",
    "Unknown glyph",
    "Delete failure",
    "Write failure",
    "Buffer too small",
    "Stale data",
    "File system",
    "Reset required",
];

const ERRORS: [&str; 36] = [
    "Error",
    "Load error",
    "Invalid parameter",
    "Unsupported",
    "Bad buffer size",
    "Buffer too small",
    "Not ready",
    "Device error",
    "Write protected",
    "Out of resources",
    "Volume corrupt",
    "Volume full",
    "No media",
    "Media changed",
    "Not found",
    "Access denied",
    "No response",
    "No mapping",
    "Time out",
    "Not started",
    "Already started",
    "Aborted",
    "ICMP error",
    "TFTP error",
    "Protocol error",
    "Incompatible version",
    "Security violation",
    "CRC error",
    "End of media",
    "Reserved (29)",
    "Reserved (30)",
    "End of file",
    "Invalid language",
    "Compromised data",
    "IP address conflict",
    "HTTP error",
];

pub fn status_to_string(status: EFI_STATUS) -> Option<&'static str> {
    if status.is_error() {
        ERRORS.get(status.0 & !EFI_ERROR_MASK).copied()
    } else {
        WARNINGS.get(status.0).copied()
    }
}

/// A string from a file or a table in a message, `%s`.
pub struct Str8<'a>(pub &'a [u8]);

impl fmt::Display for Str8<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        cut(self.0)
            .iter()
            .try_for_each(|b| f.write_char(char::from(*b)))
    }
}

/// `const char16_t *`: UTF-16 with a NUL at the end and nowhere else. It dereferences to the units without the NUL.
#[repr(transparent)]
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct CStr16([u16]);

impl CStr16 {
    /// `units` has to end with the only NUL in it.
    pub const fn from_units_with_nul(units: &[u16]) -> Option<&Self> {
        let mut i = 0;
        while i < units.len() {
            if units[i] == 0 {
                return if i + 1 == units.len() {
                    // SAFETY: the representation is the same.
                    Some(unsafe { &*(ptr::from_ref(units) as *const Self) })
                } else {
                    None
                };
            }
            i += 1;
        }
        None
    }

    /// Everything up to the first NUL. None if there is none.
    pub fn from_units_until_nul(units: &[u16]) -> Option<&Self> {
        Self::from_units_with_nul(units.get(..=strlen(units))?)
    }

    /// # Safety
    ///
    /// `p` points to a string with a NUL at its end, which stays as it is for `'a`.
    pub unsafe fn from_ptr<'a>(p: *const u16) -> &'a Self {
        // SAFETY: there was no NUL before, so another unit follows.
        let at = |n| unsafe { p.add(n) };
        let mut len = 0;
        // SAFETY: as above.
        while unsafe { at(len).read() } != 0 {
            len += 1;
        }
        // SAFETY: just read.
        let units = unsafe { slice::from_raw_parts(p, len + 1) };
        // SAFETY: the representation is the same, and the only NUL is at the end.
        unsafe { &*(ptr::from_ref(units) as *const Self) }
    }

    /// For the firmware.
    pub fn as_ptr(&self) -> *const u16 {
        self.0.as_ptr()
    }

    pub fn units_with_nul(&self) -> &[u16] {
        &self.0
    }

    /// `strsize16()`: how many bytes there are, with those of the NUL.
    pub fn size(&self) -> usize {
        size_of_val(&self.0)
    }

    /// In memory, with the NUL: what goes into variables and measurements.
    pub fn as_bytes_with_nul(&self) -> &[u8] {
        // SAFETY: every unit is two bytes, and those may have any value.
        unsafe { slice::from_raw_parts(self.0.as_ptr().cast(), self.size()) }
    }

    /// The string from unit `n` on. Like in C the tail of a string is a string.
    pub fn tail(&self, n: usize) -> &Self {
        let units = &self.0[n.min(self.len())..];
        // SAFETY: the representation is the same, and the NUL is still there.
        unsafe { &*(ptr::from_ref(units) as *const Self) }
    }

    pub fn to_cstring16(&self) -> CString16 {
        CString16(self.0.to_vec())
    }
}

impl Deref for CStr16 {
    type Target = [u16];

    fn deref(&self) -> &[u16] {
        &self.0[..self.0.len() - 1]
    }
}

/// As text. Half a surrogate pair becomes U+FFFD. `{:.8}` prints at most 8 units.
impl fmt::Display for CStr16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let units = &self[..self.len().min(f.precision().unwrap_or(usize::MAX))];
        for c in char::decode_utf16(units.iter().copied()) {
            f.write_char(c.unwrap_or(char::REPLACEMENT_CHARACTER))?;
        }
        Ok(())
    }
}

impl fmt::Debug for CStr16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "u\"{self}\"")
    }
}

/// An owned [`CStr16`], `char16_t *` in C.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CString16(Vec<u16>);

impl CString16 {
    pub fn new() -> Self {
        Self::from_units(&[])
    }

    /// `xstrndup16()`: everything before the first NUL, if there is one.
    pub fn from_units(units: &[u16]) -> Self {
        let units = cut(units);
        let mut v = Vec::with_capacity(units.len() + 1);
        v.extend_from_slice(units);
        v.push(0);
        Self(v)
    }

    /// Appends everything before the first NUL.
    pub fn push_units(&mut self, units: &[u16]) {
        self.0.pop();
        self.0.extend_from_slice(cut(units));
        self.0.push(0);
    }

    /// `strtolower16()`
    pub fn make_lowercase(&mut self) {
        strtolower(&mut self.0);
    }

    /// `n` units, the rest goes away.
    pub fn truncate(&mut self, n: usize) {
        if n < self.len() {
            self.0.truncate(n + 1);
            self.0[n] = 0;
        }
    }
}

impl Default for CString16 {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for CString16 {
    type Target = CStr16;

    fn deref(&self) -> &CStr16 {
        // SAFETY: the representation is the same. Every constructor and change leaves the only NUL at the end.
        unsafe { &*(ptr::from_ref(self.0.as_slice()) as *const CStr16) }
    }
}

impl fmt::Display for CString16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl fmt::Debug for CString16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// `printf()` into a string, where a newline becomes "\r\n".
impl Write for CString16 {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.pop();
        for c in s.chars() {
            match c {
                '\0' => {}
                '\n' => self.0.extend("\r\n".encode_utf16()),
                c => self.0.extend_from_slice(c.encode_utf16(&mut [0; 2])),
            }
        }
        self.0.push(0);
        Ok(())
    }
}

/// What [`concat16!`](crate::concat16) takes.
pub trait Append16 {
    fn append_to(&self, s: &mut CString16);
}

impl<T: Append16 + ?Sized> Append16 for &T {
    fn append_to(&self, s: &mut CString16) {
        (**self).append_to(s);
    }
}

impl Append16 for CStr16 {
    fn append_to(&self, s: &mut CString16) {
        s.push_units(self);
    }
}

impl Append16 for CString16 {
    fn append_to(&self, s: &mut CString16) {
        s.push_units(self);
    }
}

impl Append16 for [u16] {
    fn append_to(&self, s: &mut CString16) {
        s.push_units(self);
    }
}

impl Append16 for str {
    fn append_to(&self, s: &mut CString16) {
        // `Write` never fails.
        let _ = s.write_str(self);
    }
}

impl Append16 for fmt::Arguments<'_> {
    fn append_to(&self, s: &mut CString16) {
        let _ = s.write_fmt(*self);
    }
}

/// `xasprintf()` for what is not a message: joins strings of the firmware unit by unit, and texts and `format_args!()`.
#[macro_export]
macro_rules! concat16 {
    ($($part:expr),+ $(,)?) => {{
        let mut s = $crate::efi_string::CString16::new();
        $($crate::efi_string::Append16::append_to(&$part, &mut s);)+
        s
    }};
}

/// `xasprintf()`
#[macro_export]
macro_rules! xasprintf {
    ($($arg:tt)+) => {
        $crate::concat16!(::core::format_args!($($arg)+))
    };
}

/// `printf()`
#[macro_export]
macro_rules! printf {
    ($($arg:tt)+) => {
        $crate::efi_log::output_string_safe(&$crate::xasprintf!($($arg)+))
    };
}

/// How many units the text in `parts` has in UTF-16, which must only have characters of the basic plane.
#[doc(hidden)]
pub const fn utf16_len(parts: &[&str]) -> usize {
    let (mut n, mut p) = (0, 0);
    while p < parts.len() {
        let (s, mut i) = (parts[p].as_bytes(), 0);
        while i < s.len() {
            n += (s[i] & 0xc0 != 0x80) as usize;
            i += 1;
        }
        p += 1;
    }
    n
}

/// The rest of the array is NUL.
#[doc(hidden)]
#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
pub const fn encode_utf16<const N: usize>(parts: &[&str]) -> [u16; N] {
    let mut units = [0; N];
    let (mut n, mut p) = (0, 0);
    while p < parts.len() {
        let (s, mut i) = (parts[p].as_bytes(), 0);
        while i < s.len() {
            let b = s[i] as u16;
            units[n] = match b {
                0x01..0x80 => b,
                0xc0..0xe0 => (b & 0x1f) << 6 | (s[i + 1] & 0x3f) as u16,
                0xe0..0xf0 => {
                    (b & 0x0f) << 12 | ((s[i + 1] & 0x3f) as u16) << 6 | (s[i + 2] & 0x3f) as u16
                }
                _ => panic!("a NUL, or a character beyond U+FFFF"),
            };
            i += match b {
                0..0x80 => 1,
                0xc0..0xe0 => 2,
                _ => 3,
            };
            n += 1;
        }
        p += 1;
    }
    units
}

/// C's `u"..."`, a `&'static CStr16`. Several constants are put together.
#[macro_export]
macro_rules! u {
    ($($s:expr),+ $(,)?) => {{
        const PARTS: &[&str] = &[$($s),+];
        const UNITS: [u16; $crate::efi_string::utf16_len(PARTS) + 1] = $crate::efi_string::encode_utf16(PARTS);
        const S: &$crate::efi_string::CStr16 =
            match $crate::efi_string::CStr16::from_units_with_nul(&UNITS) {
                Some(s) => s,
                None => panic!("a NUL in a constant"),
            };
        S
    }};
}

#[cfg(test)]
#[path = "tests/efi_string.rs"]
mod tests;
