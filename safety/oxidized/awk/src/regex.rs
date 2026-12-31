//! The patterns of a program, and what `split()`, `gsub()` and the like do with them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::pattern;
use crate::posix::{Options, Pattern, Syntax, translate};
use crate::text::raw_char;

pub struct Regex(Pattern);

pub type Range = (usize, usize);

impl Regex {
    /// Compiled once: most patterns are used for each record.
    pub fn new(source: &str) -> Result<Rc<Self>, &'static str> {
        thread_local! {
            static COMPILED: RefCell<HashMap<String, Rc<Regex>>> = RefCell::default();
        }
        COMPILED.with_borrow_mut(|compiled| {
            if let Some(regex) = compiled.get(source) {
                return Ok(Rc::clone(regex));
            }
            let syntax = Syntax {
                is_extended: true,
                is_lenient: true,
                ..Syntax::default()
            };
            let translated = translate(&to_posix(&pattern::prepare(source)?), syntax)?;
            let options = Options {
                dot_is_newline: true,
                ..Options::default()
            };
            let pattern =
                Pattern::new(&translated.pattern, options).map_err(|_| "not supported")?;
            let regex = Rc::new(Self(pattern));
            compiled.insert(source.to_string(), Rc::clone(&regex));
            Ok(regex)
        })
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }

    pub fn find(&self, text: &str) -> Option<Range> {
        self.0.find_at(text, 0)
    }

    pub fn groups(&self, text: &str, found: Range) -> Vec<Option<Range>> {
        self.0.groups(text, found)
    }

    /// One behind the other. An empty one does not follow another match.
    pub fn matches(&self, text: &str) -> Vec<Range> {
        let mut matches: Vec<Range> = Vec::new();
        let mut start = 0;
        while start <= text.len() {
            let Some((from, to)) = self.0.find_at(text, start) else {
                break;
            };
            let is_new = from < to || matches.last().is_none_or(|(_, last)| *last != from);
            if is_new {
                matches.push((from, to));
            }
            start = if from < to {
                to
            } else {
                to + text[to..].chars().next().map_or(1, char::len_utf8)
            };
        }
        matches
    }

    /// The parts between the matches, and the matches. An empty match separates nothing.
    pub fn split<'t>(&self, text: &'t str) -> (Vec<&'t str>, Vec<&'t str>) {
        let (mut parts, mut separators) = (Vec::new(), Vec::new());
        let mut start = 0;
        for (from, to) in self
            .matches(text)
            .into_iter()
            .filter(|(from, to)| from < to)
        {
            parts.push(&text[start..from]);
            separators.push(&text[from..to]);
            start = to;
        }
        parts.push(&text[start..]);
        (parts, separators)
    }

    /// With `replace(number, match)` for each match that it says something about.
    pub fn replace(&self, text: &str, replace: impl Fn(usize, Range) -> Option<String>) -> String {
        let mut result = String::new();
        let mut start = 0;
        for (index, found) in self.matches(text).into_iter().enumerate() {
            if let Some(new) = replace(index + 1, found) {
                result += &text[start..found.0];
                result += &new;
                start = found.1;
            }
        }
        result + &text[start..]
    }
}

/// How `split()` and `FS` cut a text, and what was between the parts.
pub fn split(
    text: &str,
    separator: &str,
    is_pattern: bool,
) -> Result<(Vec<String>, Vec<String>), &'static str> {
    let owned = |parts: Vec<&str>| parts.into_iter().map(str::to_string).collect();
    if text.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut chars = separator.chars();
    match (chars.next(), chars.next()) {
        (Some(' '), None) if !is_pattern => Ok((
            text.split_whitespace().map(str::to_string).collect(),
            Vec::new(),
        )),
        (None, _) => Ok((text.chars().map(String::from).collect(), Vec::new())),
        // One character stands for itself.
        (Some(single), None) if !is_pattern => {
            let parts: Vec<&str> = text.split(single).collect();
            let separators = vec![separator; parts.len() - 1];
            Ok((owned(parts), owned(separators)))
        }
        _ => {
            let (parts, separators) = Regex::new(separator)?.split(text);
            Ok((owned(parts), owned(separators)))
        }
    }
}

/// Without what awk has more than POSIX: characters by escapes such as `\n` and `\052`, `\y`, and a backslash in a bracket.
fn to_posix(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut result = String::with_capacity(source.len());
    let mut i = 0;
    // Where the first character of a bracket is.
    let mut bracket = None;
    while let Some(&c) = chars.get(i) {
        i += 1;
        if c == '\\' {
            let Some((c, length)) = escape(&chars[i..]) else {
                result.push(c);
                continue;
            };
            i += length;
            let is_special = r"]^-[\".contains(c);
            match (bracket.is_some(), c) {
                (true, c) if is_special => result += &format!("[.{c}.]"),
                (true, c) => result.push(c),
                (false, 'y') => result += r"\b",
                (false, 'B' | 'w' | 'W' | 's' | 'S' | '<' | '>' | '`' | '\'') => {
                    result.extend(['\\', c])
                }
                (false, c) if c.is_ascii_punctuation() => result.extend(['\\', c]),
                (false, c) => result.push(c),
            }
            continue;
        }
        let next = chars.get(i);
        if bracket.is_none() && matches!(c, '^' | '$') && matches!(next, Some('*' | '?')) {
            // An anchor that may be missing is none. For POSIX the `*` would be a letter there.
            i += 1;
            continue;
        }
        if bracket.is_none() && c == '{' && !pattern::is_interval(&chars[i - 1..]) {
            result.push('\\');
        }
        result.push(c);
        match (c, bracket) {
            ('[', None) => {
                if chars.get(i) == Some(&'^') {
                    result.push('^');
                    i += 1;
                }
                bracket = Some(i);
            }
            ('[', Some(_)) => {
                // A name such as `[:alpha:]`, whose end is not that of the bracket.
                let Some(&kind @ (':' | '.' | '=')) = chars.get(i) else {
                    continue;
                };
                let end = chars[i + 1..].windows(2).position(|end| end == [kind, ']']);
                if let Some(end) = end {
                    let length = end + 3;
                    result.extend(&chars[i..i + length]);
                    i += length;
                }
            }
            (']', Some(first)) if i - 1 > first => bracket = None,
            _ => {}
        }
    }
    result
}

/// What an escape stands for, and how long it is after the backslash.
fn escape(rest: &[char]) -> Option<(char, usize)> {
    let digits = rest.iter().take(3).take_while(|c| c.is_digit(8)).count();
    if digits > 0 {
        let digit = |value: u32, c: &char| value * 8 + c.to_digit(8).unwrap_or(0);
        let value = rest[..digits].iter().fold(0, digit);
        return Some((raw_char((value & 0xff) as u8), digits));
    }
    let c = match rest.first()? {
        'a' => '\x07',
        'b' => '\x08',
        'f' => '\x0c',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\x0b',
        c => *c,
    };
    Some((c, 1))
}

#[cfg(test)]
mod tests {
    use super::{Regex, split, to_posix};

    /// Each of these was given to gawk 5.4.1, with this answer.
    #[test]
    fn splits_like_gawk() {
        for (text, separator, is_pattern, count) in [
            (":a:b:", ":", true, 4),
            ("1a2a", "a", true, 3),
            ("", ",", true, 0),
            ("abc", "", false, 3),
            ("a||b", "|", false, 3),
            ("a b", "^a", true, 2),
            ("abc", "x*", true, 1),
            ("  a  b ", " ", false, 2),
            (" a b ", " ", true, 4),
        ] {
            let (parts, _) = split(text, separator, is_pattern).unwrap();
            assert_eq!(parts.len(), count, "{text} {separator}");
        }
    }

    #[test]
    fn reads_escapes() {
        for (source, expected) in [
            (r"a\/b", r"a\/b"),
            (r"\ya\y", r"\ba\b"),
            (r"\d\052", r"d\*"),
            (r"[a\]b\-]", "[a[.].]b[.-.]]"),
            (r"[\w\t]", "[w\t]"),
            (r"[^\/][[:space:]\n]", "[^/][[:space:]\n]"),
            ("a{}{2}{,3}", r"a\{}{2}\{,3}"),
            ("^*a$?[$?]", "a[$?]"),
        ] {
            assert_eq!(to_posix(source), expected, "{source}");
        }
    }

    #[test]
    fn replaces_each_match() {
        let regex = Regex::new("a*").unwrap();
        let mark = |_, (from, to)| Some(format!("<{from}{to}>"));
        assert_eq!(regex.replace("baac", mark), "<00>b<13>c<44>");
    }
}
