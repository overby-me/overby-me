//! The Unicode properties of `\p{...}`, and what escape sequences and named classes stand for with `(*UCP)`.

use super::set::Set;
use super::tables::{
    BIDI, CATEGORIES, FLAG_OFFSETS, FLAGS, MEANINGS, NAMES, SCRIPT_EXTENSIONS, SCRIPT_LISTS,
    SCRIPTS,
};
use super::unicode::{categories, category_mask, set_where};

/// `\h`
pub fn horizontal_space() -> Set {
    #[rustfmt::skip]
    let bounds = [
        0x09, 0x0a, 0x20, 0x21, 0xa0, 0xa1, 0x1680, 0x1681, 0x180e, 0x180f, 0x2000, 0x200b, 0x202f, 0x2030, 0x205f, 0x2060, 0x3000,
        0x3001,
    ];
    Set::of_bounds(&bounds)
}

/// `\v`
pub fn vertical_space() -> Set {
    Set::of_bounds(&[0x0a, 0x0e, 0x85, 0x86, 0x2028, 0x202a])
}

/// `\s` with `(*UCP)`
pub fn space() -> Set {
    let mut s = categories(&["Z"]);
    s.union(&horizontal_space());
    s.union(&vertical_space());
    s
}

/// `\w` with `(*UCP)`
pub fn word() -> Set {
    categories(&["L", "N", "Mn", "Pc"])
}

/// Letters that have a case
pub fn cased() -> Set {
    categories(&["Ll", "Lu", "Lt"])
}

/// A named class like `[:alpha:]` with `(*UCP)`. `None` for `ascii`, and if there is none. Case matters even if it does not elsewhere in
/// the pattern, as in PCRE2.
pub fn posix_class(name: &[u8]) -> Option<Set> {
    let isolates = |with_separator: bool| {
        let mut s = Set::of_chars(&[0x61c, 0x2066, 0x2067, 0x2068, 0x2069]);
        if with_separator {
            s.union(&Set::of_chars(&[0x180e]));
        }
        s
    };
    let without = |a: Set, b: &Set| a.combined(b, |a, b| a && !b);
    Some(match name {
        b"alpha" => categories(&["L"]),
        b"lower" => categories(&["Ll"]),
        b"upper" => categories(&["Lu"]),
        b"alnum" => categories(&["L", "N"]),
        b"blank" => horizontal_space(),
        b"cntrl" => categories(&["Cc"]),
        b"digit" => categories(&["Nd"]),
        b"graph" => without(
            categories(&["L", "M", "N", "P", "S", "Cf"]),
            &isolates(true),
        ),
        b"print" => without(
            categories(&["L", "M", "N", "P", "S", "Cf", "Zs"]),
            &isolates(false),
        ),
        b"punct" => {
            let mut s = categories(&["P"]);
            s.union(&Set::of(|c| b"$+<=>^`|~".contains(&c)));
            s
        }
        b"space" => space(),
        b"word" => word(),
        b"xdigit" => {
            let mut s = Set::of(|c| c.is_ascii_hexdigit());
            for (from, to) in [(0xff10, 0xff19), (0xff21, 0xff26), (0xff41, 0xff46)] {
                s.union(&Set::of_range(from, to));
            }
            s
        }
        _ => return None,
    })
}

fn flag(i: usize) -> Set {
    let data = &FLAGS[usize::from(FLAG_OFFSETS[i])..usize::from(FLAG_OFFSETS[i + 1])];
    let mut bounds = Vec::new();
    let (mut at, mut n, mut shift) = (0, 0, 0);
    for byte in data {
        n |= u32::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            at += n;
            bounds.push(at);
            (n, shift) = (0, 0);
        }
    }
    Set::of_bounds(&bounds)
}

/// `name` has no upper case letters and no separators.
pub fn find(name: &[u8], caseless: bool) -> Option<Set> {
    let (kind, name) = match name.iter().position(|c| matches!(c, b':' | b'=')) {
        Some(at) => (Some(&name[..at]), &name[at + 1..]),
        None => (None, name),
    };
    let is_bidi = matches!(kind, Some(b"bidiclass" | b"bc"));
    let is_script = matches!(kind, Some(b"script" | b"sc" | b"scriptextensions" | b"scx"));
    if kind.is_some() && !is_bidi && !is_script {
        return None;
    }
    let i = NAMES.split_ascii_whitespace().position(|n| {
        let n = n.as_bytes();
        if is_bidi {
            n.strip_prefix(b"bidi") == Some(name)
        } else {
            n == name
        }
    })?;
    let (meaning, value) = (MEANINGS[i] >> 8, u32::from(MEANINGS[i] & 0xff));
    if is_script && meaning != 3 {
        return None;
    }
    Some(match (meaning, value) {
        (0, i) => categories(&[["C", "L", "M", "N", "P", "S", "Z"][i as usize]]),
        (1, 0) => Set::FULL,
        (1, 1) => cased(),
        (1, 2) => categories(&["L", "N"]),
        (1, 3) => space(),
        (1, 4) => word(),
        (1, 5) => {
            let mut s = Set::of_bounds(&[0xa0, 0xd800, 0xe000]);
            s.union(&Set::of(|c| b"$@`".contains(&c)));
            s
        }
        (1, _) => Set::of(|c| c.is_ascii()),
        (2, i) if caseless && category_mask(&["Ll", "Lt", "Lu"]) & 1 << i != 0 => cased(),
        (2, i) => set_where(&CATEGORIES, 8, |v| v == i),
        (3, i) => {
            let mut s = set_where(&SCRIPTS, 8, |v| v == i);
            if !matches!(kind, Some(b"script" | b"sc")) {
                s.union(&set_where(&SCRIPT_EXTENSIONS, 11, |at| {
                    let at = at as usize;
                    let others = at + 1..=at + usize::from(SCRIPT_LISTS[at]);
                    SCRIPT_LISTS[others].contains(&(i as u8))
                }));
            }
            s
        }
        (4, i) => set_where(&BIDI, 8, |v| v == i),
        (_, i) => flag(i as usize),
    })
}
