//! The patterns of a script.

use std::rc::Rc;

use crate::posix::{self, Pattern, Syntax, translate};
use crate::text::raw_char;
use crate::util::ctrl_char;

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub is_extended: bool,
    /// Without what GNU sed adds to a backslash in a bracket.
    pub is_posix: bool,
    pub ignores_case: bool,
    /// `^` and `$` fit at each line of the pattern space.
    pub has_lines: bool,
}

#[derive(Debug, Clone)]
pub enum SedRegex {
    Posix(Rc<Pattern>),
    /// With references to groups, such as `\1`.
    WithReferences(Rc<fancy_regex::Regex>),
}

/// The groups of a match, the first of them the match itself.
pub struct Groups<'t> {
    text: &'t str,
    ranges: Vec<Option<(usize, usize)>>,
}

impl<'t> Groups<'t> {
    pub fn get(&self, number: usize) -> Option<&'t str> {
        let (start, end) = self.ranges.get(number).copied().flatten()?;
        Some(&self.text[start..end])
    }
}

impl SedRegex {
    pub fn new(pattern: &str, flags: Flags) -> Result<Self, String> {
        const BACKTRACK_LIMIT: usize = 100_000_000;
        let syntax = Syntax {
            is_extended: flags.is_extended,
            needs_pairs: true,
            ..Syntax::default()
        };
        let translated = translate(&without_escapes(pattern, flags.is_posix), syntax)?;
        if translated.has_references {
            return fancy_regex::RegexBuilder::new(&format!("(?s){}", translated.pattern))
                .case_insensitive(flags.ignores_case)
                .multi_line(flags.has_lines)
                .backtrack_limit(BACKTRACK_LIMIT)
                .build()
                .map(|pattern| Self::WithReferences(Rc::new(pattern)))
                .map_err(|e| e.to_string());
        }
        let options = posix::Options {
            ignores_case: flags.ignores_case,
            has_lines: flags.has_lines,
            dot_is_newline: true,
        };
        Ok(Self::Posix(Rc::new(Pattern::new(
            &translated.pattern,
            options,
        )?)))
    }

    pub fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Posix(pattern) => pattern.is_match(text),
            Self::WithReferences(pattern) => pattern.is_match(text).unwrap_or(false),
        }
    }

    /// The next match from there on.
    pub fn find_at<'t>(&self, text: &'t str, start: usize) -> Option<((usize, usize), Groups<'t>)> {
        let (found, ranges) = match self {
            Self::Posix(pattern) => {
                let found = pattern.find_at(text, start)?;
                (found, pattern.groups(text, found))
            }
            Self::WithReferences(pattern) => {
                let captures = pattern.captures_from_pos(text, start).ok()??;
                let range = |group: Option<fancy_regex::Match>| group.map(|g| (g.start(), g.end()));
                let ranges: Vec<_> = captures.iter().map(range).collect();
                (ranges[0]?, ranges)
            }
        };
        Some((found, Groups { text, ranges }))
    }

    pub fn count_groups(&self) -> usize {
        match self {
            Self::Posix(pattern) => pattern.count_groups(),
            Self::WithReferences(pattern) => pattern.captures_len() - 1,
        }
    }
}

/// With the characters themselves for escapes such as `\n` and `\x41`, which POSIX does not have. If they mean something in a
/// pattern, such as a `.` from `\x2e`, they keep that meaning.
fn without_escapes(pattern: &str, is_posix: bool) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut result = String::with_capacity(pattern.len());
    let mut i = 0;
    // Where the first character of a bracket is.
    let mut bracket = None;
    while let Some(&c) = chars.get(i) {
        if c == '\\' {
            let next = chars.get(i + 1).copied();
            let escape = escape(&chars[i + 1..]).filter(|_| bracket.is_none() || !is_posix);
            match (escape, next) {
                (Some((c, length)), _) => {
                    result += if c == '\\' && bracket.is_none() {
                        "\\"
                    } else {
                        ""
                    };
                    result.push(c);
                    i += 1 + length;
                }
                // In a bracket a backslash is a character like others, and the next one can end it.
                (None, Some(next)) if bracket.is_none() => {
                    result.extend([c, next]);
                    i += 2;
                }
                _ => {
                    result.push(c);
                    i += 1;
                }
            }
            continue;
        }
        result.push(c);
        i += 1;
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

/// The character that an escape stands for, and how long it is after the backslash.
fn escape(rest: &[char]) -> Option<(char, usize)> {
    let number = |base: u32, digits: usize| {
        let digits: String = rest[1..]
            .iter()
            .take(digits)
            .take_while(|c| c.is_digit(base))
            .collect();
        let value = u32::from_str_radix(&digits, base).ok()?;
        Some((raw_char((value & 0xff) as u8), 1 + digits.len()))
    };
    match rest.first()? {
        'a' => Some(('\x07', 1)),
        'f' => Some(('\x0c', 1)),
        'n' => Some(('\n', 1)),
        'r' => Some(('\r', 1)),
        't' => Some(('\t', 1)),
        'v' => Some(('\x0b', 1)),
        'd' => number(10, 3),
        'o' => number(8, 3),
        'x' => number(16, 2),
        'c' => {
            let control = u8::try_from(*rest.get(1)?).ok().filter(u8::is_ascii)?;
            Some((char::from(ctrl_char(control)), 2))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Flags, SedRegex, without_escapes};

    #[test]
    fn reads_escapes() {
        for (pattern, expected) in [
            (r"a\nb", "a\nb"),
            (r"\x41\d066\o103", "ABC"),
            (r"\x2e\x5e\x5c", r".^\\"),
            (r"\\n", r"\\n"),
            (r"[\n]\.", "[\n]\\."),
            (r"[\]]\t", "[\\]]\t"),
            (r"[]\t[:alpha:]\n]", "[]\t[:alpha:]\n]"),
            (r"\w\d", r"\w\d"),
        ] {
            assert_eq!(without_escapes(pattern, false), expected, "{pattern}");
        }
        assert_eq!(without_escapes(r"[\n]\n", true), "[\\n]\n");
    }

    #[test]
    fn finds_with_what_is_around() {
        let word = SedRegex::new(r"\Ba", Flags::default()).unwrap();
        let (found, groups) = word.find_at("a ba", 0).unwrap();
        assert_eq!((found, groups.get(0)), ((3, 4), Some("a")));
        let pair = SedRegex::new(r"\(.\)\1", Flags::default()).unwrap();
        let (found, groups) = pair.find_at("abb", 0).unwrap();
        assert_eq!((found, groups.get(1)), ((1, 3), Some("b")));
    }
}
