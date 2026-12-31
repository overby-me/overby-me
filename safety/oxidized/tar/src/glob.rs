//! Patterns for names of members, by the rules of `fnmatch()` and of GNU tar's options such as `--anchored`.

use std::iter;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    pub wildcards: bool,
    /// Not from each `/` in the name as well.
    pub anchored: bool,
    /// Whether wildcards take a `/`.
    pub match_slash: bool,
    pub ignore_case: bool,
    /// What is in a directory belongs to it.
    pub recursive: bool,
}

impl Rules {
    /// For a text that is no path, such as the label of an archive.
    pub const WHOLE: Self = Self {
        wildcards: true,
        anchored: true,
        match_slash: true,
        ignore_case: false,
        recursive: false,
    };

    pub fn matches(self, pattern: &str, name: &str) -> bool {
        let pattern: Vec<char> = pattern.chars().collect();
        self.parts(name).any(|part| {
            let part: Vec<char> = part.chars().collect();
            if self.wildcards {
                self.fits(&pattern, &part)
            } else {
                pattern.len() == part.len()
                    && iter::zip(&pattern, &part).all(|(a, b)| self.same(*a, *b))
            }
        })
    }

    /// What of a name a pattern can stand for. A `/` at its end only says that it is a directory.
    pub fn parts(self, name: &str) -> impl Iterator<Item = &str> {
        let trimmed = name.trim_end_matches('/');
        let name = if trimmed.is_empty() { name } else { trimmed };
        let inner = name.match_indices('/').map(|(at, _)| at + 1);
        let starts = iter::once(0).chain(inner.filter(move |_| !self.anchored));
        starts.flat_map(move |start| {
            let above = name[start..]
                .match_indices('/')
                .map(move |(at, _)| start + at);
            let ends = above.filter(move |_| self.recursive).chain([name.len()]);
            ends.map(move |end| &name[start..end])
                .filter(|part| !part.is_empty())
        })
    }

    fn same(self, a: char, b: char) -> bool {
        a == b || self.ignore_case && a.to_lowercase().eq(b.to_lowercase())
    }

    fn fits(self, pattern: &[char], text: &[char]) -> bool {
        let (mut p, mut t) = (0, 0);
        // Behind the last star, and the first character that it has not taken.
        let mut star = None;
        loop {
            if pattern.get(p) == Some(&'*') {
                p += 1;
                star = Some((p, t));
                continue;
            }
            let Some(&c) = text.get(t) else {
                return p == pattern.len();
            };
            let (is_same, length) = self.element(&pattern[p..], c);
            if is_same {
                (p, t) = (p + length, t + 1);
                continue;
            }
            match star {
                Some((after, taken)) if self.match_slash || text[taken] != '/' => {
                    star = Some((after, taken + 1));
                    (p, t) = (after, taken + 1);
                }
                _ => return false,
            }
        }
    }

    /// Whether a character fits what the pattern starts with, and how long that is.
    fn element(self, pattern: &[char], c: char) -> (bool, usize) {
        let is_allowed = self.match_slash || c != '/';
        match pattern {
            [] | ['\\'] => (false, pattern.len()),
            ['?', ..] => (is_allowed, 1),
            ['\\', escaped, ..] => (self.same(*escaped, c), 2),
            ['[', rest @ ..] => match self.class(rest, c) {
                Some((is_in, length)) => (is_in && is_allowed, 1 + length),
                None => (c == '[', 1),
            },
            [plain, ..] => (self.same(*plain, c), 1),
        }
    }

    /// The same for what follows a `[`. None if no `]` ends it: then it stands for itself.
    fn class(self, rest: &[char], c: char) -> Option<(bool, usize)> {
        let lower = c.to_lowercase().filter(|_| self.ignore_case);
        let upper = c.to_uppercase().filter(|_| self.ignore_case);
        let variants: Vec<char> = iter::once(c).chain(lower).chain(upper).collect();
        let is_negated = matches!(rest.first(), Some('!' | '^'));
        let first = usize::from(is_negated);
        let mut i = first;
        let mut is_in = false;
        loop {
            if rest.get(i)? == &']' && i > first {
                return Some((is_in != is_negated, i + 1));
            }
            if rest[i..].starts_with(&['[', ':']) {
                let name = &rest[i + 2..];
                let length = name.windows(2).position(|end| end == [':', ']'])?;
                let name: String = name[..length].iter().collect();
                is_in |= variants.iter().any(|c| is_of_class(&name, *c));
                i += length + 4;
                continue;
            }
            let (low, next) = member(rest, i)?;
            let (high, next) = match rest.get(next..)? {
                ['-', end, ..] if *end != ']' => member(rest, next + 1)?,
                _ => (low, next),
            };
            is_in |= variants.iter().any(|c| (low..=high).contains(c));
            i = next;
        }
    }
}

fn member(rest: &[char], i: usize) -> Option<(char, usize)> {
    match rest.get(i..)? {
        ['\\', c, ..] => Some((*c, i + 2)),
        ['[', open @ ('.' | '='), c, close, ']', ..] if open == close => Some((*c, i + 5)),
        [c, ..] => Some((*c, i + 1)),
        [] => None,
    }
}

fn is_of_class(name: &str, c: char) -> bool {
    match name {
        "alnum" => c.is_alphanumeric(),
        "alpha" => c.is_alphabetic(),
        "blank" => matches!(c, ' ' | '\t'),
        "cntrl" => c.is_control(),
        "digit" => c.is_ascii_digit(),
        "graph" => !c.is_control() && !c.is_whitespace(),
        "lower" => c.is_lowercase(),
        "print" => !c.is_control(),
        "punct" => !c.is_control() && !c.is_whitespace() && !c.is_alphanumeric(),
        "space" => c.is_whitespace(),
        "upper" => c.is_uppercase(),
        "xdigit" => c.is_ascii_hexdigit(),
        _ => false,
    }
}

#[allow(dead_code, reason = "not all ports need it")]
pub fn has_wildcards(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '\\'])
}

#[cfg(test)]
mod tests {
    use super::Rules;

    /// Each of these was given to GNU tar 1.35 with `--exclude`, with this answer.
    #[test]
    fn matches_like_gnu_tar() {
        const EXCLUDE: Rules = Rules {
            anchored: false,
            recursive: true,
            ..Rules::WHOLE
        };
        for (pattern, name, answer) in [
            ("*.[ch]", "e/a.c", true),
            ("*.[!c]", "e/a.c", false),
            ("*.[!c]", "e/a.h", true),
            ("[[:alpha:]].c", "e/a.c", true),
            ("[]a]1", "a1", true),
            ("[a", "[a", true),
            ("s\\*r", "s*r", true),
            ("s\\*r", "s2r", false),
            ("sub/x.c", "e/sub/x.c", true),
            ("s*b", "e/sub/deep/y", true),
            ("sub/", "e/sub/", false),
            ("b", "e/sub/", false),
        ] {
            assert_eq!(EXCLUDE.matches(pattern, name), answer, "{pattern} {name}");
        }
        let one_level = Rules {
            match_slash: false,
            ..Rules::WHOLE
        };
        assert!(one_level.matches("e/*.c", "e/x.c"));
        assert!(!one_level.matches("e/*.c", "e/sub/x.c"));
        let any_case = Rules {
            ignore_case: true,
            ..Rules::WHOLE
        };
        assert!(any_case.matches("[A]?", "a2"));
    }
}
