//! The Unicode properties of the first 256 characters.

use super::syntax::Set;

/// The general categories, by their first letter. ASCII letters and digits are not in it.
const CATEGORIES: [(&[u8], &[u8]); 15] = [
    (b"lo", &[0xaa, 0xba]),
    (b"no", &[0xb2, 0xb3, 0xb9, 0xbc, 0xbd, 0xbe]),
    (b"pc", b"_"),
    (b"pd", b"-"),
    (b"ps", b"([{"),
    (b"pe", b")]}"),
    (b"pi", &[0xab]),
    (b"pf", &[0xbb]),
    (b"po", b"!\"#%&'*,./:;?@\\\xa1\xa7\xb6\xb7\xbf"),
    (b"sm", b"+<=>|~\xac\xb1\xd7\xf7"),
    (b"sc", b"$\xa2\xa3\xa4\xa5"),
    (b"sk", b"^`\xa8\xaf\xb4\xb8"),
    (b"so", &[0xa6, 0xa9, 0xae, 0xb0]),
    (b"zs", b" \xa0"),
    (b"cf", &[0xad]),
];

fn is_lower(c: u8) -> bool {
    c.is_ascii_lowercase() || matches!(c, 0xb5 | 0xdf..=0xf6 | 0xf8..=0xff)
}

fn is_upper(c: u8) -> bool {
    c.is_ascii_uppercase() || matches!(c, 0xc0..=0xd6 | 0xd8..=0xde)
}

/// All that start with `name`, which is one or two letters.
fn category(name: &[u8]) -> Set {
    let has = |category: &[u8]| category.starts_with(name);
    let mut s = Set::of(|c| {
        has(b"ll") && is_lower(c)
            || has(b"lu") && is_upper(c)
            || has(b"nd") && c.is_ascii_digit()
            || has(b"cc") && (c < 0x20 || matches!(c, 0x7f..=0x9f))
    });
    for (category, bytes) in CATEGORIES {
        if has(category) {
            bytes.iter().for_each(|c| s.insert(*c));
        }
    }
    s
}

/// `name` has no upper case letters and no separators. `None` if there is no such property, or none that matters here.
pub fn find(name: &[u8], caseless: bool) -> Option<Set> {
    let cased = || Set::of(|c| is_lower(c) || is_upper(c));
    let latin = || {
        let mut s = cased();
        s.union(&category(b"lo"));
        // The micro sign is Common.
        Set::of(|c| s.contains(c) && c != 0xb5)
    };
    let with = |a: &[u8], b: &[u8]| {
        let mut s = category(a);
        s.union(&category(b));
        s
    };
    let script = |name: &[u8], with_extensions: bool| match name {
        b"latin" | b"latn" => {
            let mut s = latin();
            if with_extensions {
                s.insert(0xb7);
            }
            Some(s)
        }
        b"common" | b"zyyy" => Some(latin().inverted()),
        _ => None,
    };
    if let Some(at) = name.iter().position(|c| matches!(c, b':' | b'=')) {
        let (kind, value) = (&name[..at], &name[at + 1..]);
        return match kind {
            b"script" | b"sc" => script(value, false),
            b"scriptextensions" | b"scx" => script(value, true),
            _ => None,
        };
    }
    Some(match name {
        b"any" => Set::FULL,
        b"ascii" => Set::of(|c| c.is_ascii()),
        b"l&" | b"lc" => cased(),
        b"lu" | b"ll" | b"lt" if caseless => cased(),
        b"c" | b"l" | b"m" | b"n" | b"p" | b"s" | b"z" => category(name),
        b"cc" | b"cf" | b"ll" | b"lo" | b"lu" | b"nd" | b"no" | b"pc" | b"pd" | b"pe" | b"pf"
        | b"pi" | b"po" | b"ps" | b"sc" | b"sk" | b"sm" | b"so" | b"zs" => category(name),
        b"cn" | b"co" | b"cs" | b"lm" | b"lt" | b"mc" | b"me" | b"mn" | b"nl" | b"zl" | b"zp" => {
            Set::EMPTY
        }
        b"xan" => with(b"l", b"n"),
        b"xwd" => {
            let mut s = with(b"l", b"n");
            s.insert(b'_');
            s
        }
        b"xsp" | b"xps" => Set::of(|c| matches!(c, b' ' | 0x09..=0x0d | 0x85 | 0xa0)),
        b"xuc" => Set::of(|c| matches!(c, b'$' | b'@' | b'`') || c >= 0xa0),
        _ => return script(name, true),
    })
}
