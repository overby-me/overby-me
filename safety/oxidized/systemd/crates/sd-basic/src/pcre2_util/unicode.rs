//! What Unicode's data say about characters, as far as patterns ask for it, and texts in UTF-8. What goes together in `\X` and in a
//! script run follows `pcre2_extuni.c` and `pcre2_script_run.c`, see LICENSE.

use super::Parse;
use super::set::Set;
use super::tables::{
    BOPOMOFO, BREAKS, CATEGORIES, COMMON, FOLDS, HAN, HANGUL, HIRAGANA, INHERITED, KATAKANA,
    N_SCRIPTS, SCRIPT_EXTENSIONS, SCRIPT_LISTS, SCRIPTS, UNKNOWN,
};

/// The value of the range that a character is in
fn value(table: &[u32], shift: u32, c: u32) -> u32 {
    // The first range starts with 0.
    let i = table.partition_point(|range| range >> shift <= c);
    table[i.max(1) - 1] & ((1 << shift) - 1)
}

/// The characters whose value in the table satisfies `f`
pub fn set_where(table: &[u32], shift: u32, f: impl Fn(u32) -> bool) -> Set {
    let mut bounds = Vec::new();
    for range in table {
        if f(range & ((1 << shift) - 1)) != (bounds.len() % 2 == 1) {
            bounds.push(range >> shift);
        }
    }
    Set::of_bounds(&bounds)
}

/// The numbers of the general categories, by the letters that their names begin with
pub fn category_mask(names: &[&str]) -> u32 {
    let all = super::tables::CATEGORY_NAMES.as_bytes().chunks(2);
    all.enumerate()
        .filter(|(_, c)| names.iter().any(|n| c.starts_with(n.as_bytes())))
        .fold(0, |mask, (i, _)| mask | 1 << i)
}

pub fn categories(names: &[&str]) -> Set {
    let mask = category_mask(names);
    set_where(&CATEGORIES, 8, |v| mask & 1 << v != 0)
}

pub fn has_category(c: u32, mask: u32) -> bool {
    mask & 1 << value(&CATEGORIES, 8, c) != 0
}

/// How case is handled in a pattern about characters
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Casing {
    /// An ASCII letter has nothing to do with others.
    pub restrict: bool,
    /// `i` goes with `İ`, and `I` with `ı`.
    pub turkish: bool,
}

/// The run of `FOLDS` that a character is in is the one that begins last before it.
fn fold_in_run((run, delta): (u32, i32), c: u32) -> Option<u32> {
    let (start, last, step) = (run >> 11, run >> 1 & 0x3ff, (run & 1) + 1);
    let distance = c.checked_sub(start)?;
    (distance % step == 0 && distance / step <= last).then(|| c.wrapping_add_signed(delta))
}

/// What all characters that only differ in case have in common
pub fn fold(c: u32, casing: Casing) -> u32 {
    if casing.turkish && !casing.restrict {
        match c {
            0x130 => return 0x69,
            0x49 => return 0x131,
            _ => {}
        }
    }
    let i = FOLDS.partition_point(|(run, _)| run >> 11 <= c);
    let folded = (i.checked_sub(1)).and_then(|i| fold_in_run(FOLDS[i], c));
    match folded {
        // Those that have an ASCII letter among them, unless they are one
        Some(f) if casing.restrict && c >= 0x80 && f < 0x80 => c,
        Some(f) => f,
        None => c,
    }
}

/// The character and those that only differ from it in case
pub fn all_cases(c: u32, casing: Casing) -> Vec<u32> {
    let f = fold(c, casing);
    let mut all = vec![c, f];
    let others = FOLDS
        .iter()
        .filter_map(|(run, delta)| {
            let c = f.checked_add_signed(-delta)?;
            fold_in_run((*run, *delta), c).map(|_| c)
        })
        .chain([0x130, 0x49]);
    all.extend(others.filter(|other| fold(*other, casing) == f));
    all.sort_unstable();
    all.dedup();
    all
}

/// All characters that have another case
fn cased() -> impl Iterator<Item = u32> {
    FOLDS.iter().flat_map(|(run, _)| {
        let (start, last, step) = (run >> 11, run >> 1 & 0x3ff, (run & 1) + 1);
        (0..=last).map(move |i| start + i * step)
    })
}

/// Adds the other cases of all characters.
pub fn with_all_cases(set: &mut Set, casing: Casing) {
    // Looking for each of them costs as much as going through all runs.
    if let Some(chars) = set.chars(16) {
        for c in chars {
            set.union(&Set::of_chars(&all_cases(c, casing)));
        }
        return;
    }
    let all: Vec<(u32, u32)> = cased()
        .chain([0x130, 0x131])
        .map(|c| (c, fold(c, casing)))
        .collect();
    let mut folded: Vec<u32> = all
        .iter()
        .flat_map(|(c, f)| [(*c, *f), (*f, *f)])
        .filter(|(c, _)| set.contains(*c))
        .map(|(_, f)| f)
        .collect();
    folded.sort_unstable();
    folded.dedup();
    let new: Vec<u32> = all
        .iter()
        .filter(|(_, f)| folded.binary_search(f).is_ok())
        .flat_map(|(c, f)| [*c, *f])
        .collect();
    set.union(&Set::of_chars(&new));
}

/// The character that begins at a position before the end, and the next position. In the middle of one, where `\C` may have led to, it
/// is that byte.
pub fn char_at(s: &[u8], at: usize) -> (u32, usize) {
    let first = u32::from(s[at]);
    let n = match first {
        0xc0..0xe0 => 1,
        0xe0..0xf0 => 2,
        0xf0.. => 3,
        _ => return (first, at + 1),
    };
    let rest = s[at + 1..].iter().take(n);
    let c = rest.fold(first & (0x3f >> n), |c, b| c << 6 | u32::from(b & 0x3f));
    (c, (at + 1 + n).min(s.len()))
}

/// Where the character before a position begins, which is not the start
pub fn previous(s: &[u8], mut at: usize) -> usize {
    at -= 1;
    while at > 0 && s[at] & 0xc0 == 0x80 {
        at -= 1;
    }
    at
}

/// The first position from there on that is not in the middle of a character
pub fn boundary(s: &[u8], mut at: usize) -> usize {
    while s.get(at).is_some_and(|b| b & 0xc0 == 0x80) {
        at += 1;
    }
    at
}

/// An error is about the first mistake.
pub fn check_utf8(s: &[u8]) -> Parse<()> {
    let Err(e) = std::str::from_utf8(s) else {
        return Ok(());
    };
    let s = &s[e.valid_up_to()..];
    let first = s[0];
    let n = match first {
        0..0xc0 => return Err("UTF-8 error: isolated byte with 0x80 bit set"),
        0xc0..0xe0 => 1,
        0xe0..0xf0 => 2,
        0xf0..0xf8 => 3,
        0xf8..0xfc => 4,
        0xfc..0xfe => 5,
        0xfe.. => return Err("UTF-8 error: illegal byte (0xfe or 0xff)"),
    };
    let rest = &s[1..];
    if rest.len() < n {
        return Err([
            "UTF-8 error: 1 byte missing at end",
            "UTF-8 error: 2 bytes missing at end",
            "UTF-8 error: 3 bytes missing at end",
            "UTF-8 error: 4 bytes missing at end",
            "UTF-8 error: 5 bytes missing at end",
        ][n - rest.len() - 1]);
    }
    if let Some(i) = rest[..n].iter().position(|b| b & 0xc0 != 0x80) {
        return Err([
            "UTF-8 error: byte 2 top bits not 0x80",
            "UTF-8 error: byte 3 top bits not 0x80",
            "UTF-8 error: byte 4 top bits not 0x80",
            "UTF-8 error: byte 5 top bits not 0x80",
            "UTF-8 error: byte 6 top bits not 0x80",
        ][i]);
    }
    Err(match (first, rest[0]) {
        (0xc0 | 0xc1, _) => "UTF-8 error: overlong 2-byte sequence",
        (0xe0, 0x80..0xa0) => "UTF-8 error: overlong 3-byte sequence",
        (0xf0, 0x80..0x90) => "UTF-8 error: overlong 4-byte sequence",
        (0xf8, 0x80..0x88) => "UTF-8 error: overlong 5-byte sequence",
        (0xfc, 0x80..0x84) => "UTF-8 error: overlong 6-byte sequence",
        (0xe0..0xf0, _) => "UTF-8 error: code points 0xd800-0xdfff are not defined",
        (0xf8..0xfc, _) => "UTF-8 error: 5-byte character is not allowed (RFC 3629)",
        (0xfc.., _) => "UTF-8 error: 6-byte character is not allowed (RFC 3629)",
        _ => "UTF-8 error: code points greater than 0x10ffff are not defined",
    })
}

/// `Grapheme_Cluster_Break`, and whether it is a picture. The numbers are those in `BREAKS`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Break {
    Other,
    Cr,
    Lf,
    Control,
    Extend,
    Prepend,
    SpacingMark,
    L,
    V,
    T,
    RegionalIndicator,
    ZeroWidthJoiner,
    Pictograph,
    Lv,
    Lvt,
}

impl Break {
    fn of(c: u32) -> Self {
        // The syllables of Hangul, 28 for each pair of a first consonant and a vowel
        if let Some(n) = c.checked_sub(0xac00).filter(|n| *n < 11172) {
            return if n % 28 == 0 { Self::Lv } else { Self::Lvt };
        }
        match value(&BREAKS, 8, c) {
            1 => Self::Cr,
            2 => Self::Lf,
            3 => Self::Control,
            4 => Self::Extend,
            5 => Self::Prepend,
            6 => Self::SpacingMark,
            7 => Self::L,
            8 => Self::V,
            9 => Self::T,
            10 => Self::RegionalIndicator,
            11 => Self::ZeroWidthJoiner,
            12 => Self::Pictograph,
            _ => Self::Other,
        }
    }

    /// Whether the two belong together, if nothing before them speaks against it
    fn goes_with(self, next: Self) -> bool {
        use Break::*;
        match (self, next) {
            (Cr, Lf) => true,
            (Cr | Lf | Control, _) | (_, Cr | Lf | Control) => false,
            // Two of these are a flag, to which nothing is added.
            (RegionalIndicator, next) => next == RegionalIndicator,
            (_, Extend | SpacingMark | ZeroWidthJoiner) => true,
            (Prepend, next) => next != Pictograph,
            (L, L | V | Lv | Lvt) | (Lv | V, V | T) | (Lvt | T, T) => true,
            (ZeroWidthJoiner, Pictograph) => true,
            _ => false,
        }
    }
}

/// The end of the `\X` that begins at a position before the end. `next` is `char_at()`, or the same for bytes. `flags` is where the last
/// call has counted the halves of flags before a position, and what came out: to count them all each time would take the square of
/// their number.
pub fn end_of_grapheme(
    s: &[u8],
    at: usize,
    next: impl Fn(&[u8], usize) -> (u32, usize),
    previous: impl Fn(&[u8], usize) -> usize,
    flags: &mut (usize, usize),
) -> usize {
    let (c, mut at) = next(s, at);
    let mut left = Break::of(c);
    let mut is_joined = false;
    while at < s.len() {
        let (c, after) = next(s, at);
        let right = Break::of(c);
        if !left.goes_with(right) {
            break;
        }
        if right == Break::Pictograph && !is_joined {
            break;
        }
        if left == Break::RegionalIndicator {
            // An even number of them before this one, also of those before the start
            let mut n = 0;
            let mut before = previous(s, at);
            let position = before;
            while before > 0 {
                if before == flags.0 {
                    n += flags.1;
                    break;
                }
                before = previous(s, before);
                if Break::of(next(s, before).0) != Break::RegionalIndicator {
                    break;
                }
                n += 1;
            }
            *flags = (position, n);
            if n % 2 == 1 {
                break;
            }
        }
        is_joined = left == Break::Pictograph && right == Break::ZeroWidthJoiner;
        if right != Break::Extend || left != Break::Pictograph {
            left = right;
        }
        at = after;
    }
    at
}

/// Where the `\X` before a position begins, but not before `low`. PCRE2 only looks at two characters at a time here, so what goes
/// with each other can be less than on the way forward, or more.
pub fn start_of_grapheme(
    s: &[u8],
    low: usize,
    at: usize,
    next: impl Fn(&[u8], usize) -> (u32, usize),
    previous: impl Fn(&[u8], usize) -> usize,
) -> usize {
    let mut at = previous(s, at);
    let mut right = Break::of(next(s, at).0);
    while at > low {
        let before = previous(s, at);
        let left = Break::of(next(s, before).0);
        if !left.goes_with(right) {
            break;
        }
        (at, right) = (before, left);
    }
    at
}

type Scripts = [bool; N_SCRIPTS];

/// Those of a character with its extensions. `None` if it goes with any script.
fn scripts(c: u32) -> Option<Scripts> {
    let script = value(&SCRIPTS, 8, c) as u8;
    let at = value(&SCRIPT_EXTENSIONS, 11, c) as usize;
    let is_common = matches!(script, COMMON | INHERITED);
    if at == 0 && is_common {
        return None;
    }
    let mut all = [false; N_SCRIPTS];
    let others = at + 1..=at + usize::from(SCRIPT_LISTS[at]);
    SCRIPT_LISTS[others]
        .iter()
        .for_each(|s| all[usize::from(*s)] = true);
    if !is_common {
        all[usize::from(script)] = true;
    }
    Some(all)
}

/// Whether all characters can be of one script, with the exceptions for Chinese ones next to others, and all digits of one set.
pub fn is_script_run(s: &[u8]) -> bool {
    enum Wanted {
        Anything,
        OneOf(Box<Scripts>),
        /// Only Chinese ones so far
        Han,
        /// Chinese ones and those
        HanWith(&'static [u8]),
    }
    const JAPANESE: &[u8] = &[HAN, HIRAGANA, KATAKANA];
    const TAIWANESE: &[u8] = &[HAN, BOPOMOFO];
    const KOREAN: &[u8] = &[HAN, HANGUL];

    if s.is_empty() || char_at(s, 0).1 == s.len() {
        return true;
    }
    let digits = category_mask(&["Nd"]);
    let (mut wanted, mut digit_zero) = (Wanted::Anything, None);
    let mut at = 0;
    while at < s.len() {
        let (c, next) = char_at(s, at);
        at = next;
        let script = value(&SCRIPTS, 8, c) as u8;
        if script == UNKNOWN {
            return false;
        }
        if let Some(mut all) = scripts(c) {
            let has = |s: &u8| all[usize::from(*s)];
            let with_han = match script {
                HAN => Some(Wanted::Han),
                HIRAGANA | KATAKANA => Some(Wanted::HanWith(JAPANESE)),
                BOPOMOFO => Some(Wanted::HanWith(TAIWANESE)),
                HANGUL => Some(Wanted::HanWith(KOREAN)),
                _ => None,
            };
            match &wanted {
                Wanted::HanWith(scripts) => {
                    if !scripts.iter().any(has) {
                        return false;
                    }
                }
                Wanted::Han if script == HAN => {}
                Wanted::Han => {
                    let found = [&BOPOMOFO, &HIRAGANA, &KATAKANA, &HANGUL].map(has);
                    match found {
                        [false, false, false, false] => return false,
                        [true, false, false, false] => wanted = Wanted::HanWith(TAIWANESE),
                        [false, true, true, false] => wanted = Wanted::HanWith(JAPANESE),
                        // It goes with all of them.
                        _ => {}
                    }
                }
                Wanted::OneOf(scripts) => {
                    (all.iter_mut().zip(scripts.iter())).for_each(|(a, b)| *a &= b);
                    if !all.contains(&true) {
                        return false;
                    }
                    wanted = with_han.unwrap_or_else(|| Wanted::OneOf(Box::new(all)));
                }
                Wanted::Anything => {
                    wanted = with_han.unwrap_or_else(|| Wanted::OneOf(Box::new(all)));
                }
            }
        }
        if has_category(c, digits) {
            // The sets follow each other in tens.
            let i = CATEGORIES.partition_point(|range| range >> 8 <= c);
            let start = CATEGORIES[i.max(1) - 1] >> 8;
            let zero = c - (c - start) % 10;
            if *digit_zero.get_or_insert(zero) != zero {
                return false;
            }
        }
    }
    true
}
