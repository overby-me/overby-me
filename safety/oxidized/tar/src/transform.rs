//! `--transform`: names of members changed by expressions like those of sed's `s` command.

use std::iter::Peekable;
use std::rc::Rc;
use std::str::Chars;

use crate::posix::{Options, Pattern, Syntax, translate};

/// What the name is of. A link has another one, that of what it leads to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scope {
    Member,
    HardLink,
    Symlink,
}

#[derive(Debug, Clone)]
pub struct Transform {
    pattern: Rc<Pattern>,
    replacement: Vec<Piece>,
    is_global: bool,
    /// Matches before this one stay as they are.
    first: usize,
    scopes: Vec<Scope>,
}

#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Text(String),
    /// A group of the pattern, 0 for all of it.
    Group(usize),
    Case(Case),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Case {
    Upper,
    Lower,
    NextUpper,
    NextLower,
    Same,
}

/// One or more expressions with `;` between them. `flags=` sets the scopes of those that follow.
pub fn parse(text: &str) -> Option<Vec<Transform>> {
    let mut transforms = Vec::new();
    let mut scopes = vec![Scope::Member, Scope::HardLink, Scope::Symlink];
    let mut chars = text.chars().peekable();
    while chars.peek().is_some() {
        let rest: String = chars.clone().collect();
        if rest.starts_with("flags=") {
            scopes = Vec::new();
            for flag in chars.by_ref().skip(6).take_while(|c| *c != ';') {
                set_scope(&mut scopes, flag)?;
            }
            continue;
        }
        if chars.next() != Some('s') {
            return None;
        }
        let delimiter = chars.next()?;
        let pattern = field(&mut chars, delimiter)?;
        let replacement = field(&mut chars, delimiter)?;
        let mut syntax = Syntax::default();
        let mut options = Options {
            dot_is_newline: true,
            ..Options::default()
        };
        let (mut is_global, mut first, mut own_scopes) = (false, 0, scopes.clone());
        for flag in chars.by_ref().take_while(|c| *c != ';') {
            match flag {
                'g' => is_global = true,
                'i' => options.ignores_case = true,
                'x' => syntax.is_extended = true,
                '0'..='9' => first = first * 10 + flag.to_digit(10)? as usize,
                _ => set_scope(&mut own_scopes, flag)?,
            }
        }
        let translated = translate(&pattern, syntax)
            .ok()
            .filter(|t| !t.has_references)?;
        transforms.push(Transform {
            pattern: Rc::new(Pattern::new(&translated.pattern, options).ok()?),
            replacement: parse_replacement(&replacement)?,
            is_global,
            first,
            scopes: own_scopes,
        });
    }
    Some(transforms).filter(|transforms| !transforms.is_empty())
}

fn set_scope(scopes: &mut Vec<Scope>, flag: char) -> Option<()> {
    let scope = match flag.to_ascii_lowercase() {
        'r' => Scope::Member,
        'h' => Scope::HardLink,
        's' => Scope::Symlink,
        _ => return None,
    };
    scopes.retain(|old| *old != scope);
    if flag.is_ascii_lowercase() {
        scopes.push(scope);
    }
    Some(())
}

/// Up to the delimiter. One with a backslash before it does not end it.
fn field(chars: &mut Peekable<Chars>, delimiter: char) -> Option<String> {
    let mut field = String::new();
    loop {
        match chars.next()? {
            c if c == delimiter => return Some(field),
            '\\' => field.extend(['\\', chars.next()?]),
            c => field.push(c),
        }
    }
}

fn parse_replacement(text: &str) -> Option<Vec<Piece>> {
    let mut pieces = Vec::new();
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let piece = match c {
            '&' => Piece::Group(0),
            '\\' => match chars.next()? {
                digit @ '0'..='9' => Piece::Group(digit.to_digit(10)? as usize),
                'U' => Piece::Case(Case::Upper),
                'L' => Piece::Case(Case::Lower),
                'u' => Piece::Case(Case::NextUpper),
                'l' => Piece::Case(Case::NextLower),
                'E' => Piece::Case(Case::Same),
                escaped => {
                    plain.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        escaped => escaped,
                    });
                    continue;
                }
            },
            c => {
                plain.push(c);
                continue;
            }
        };
        pieces.push(Piece::Text(std::mem::take(&mut plain)));
        pieces.push(piece);
    }
    pieces.push(Piece::Text(plain));
    Some(pieces)
}

pub fn apply(transforms: &[Transform], scope: Scope, name: &str) -> String {
    let active = transforms
        .iter()
        .filter(|transform| transform.scopes.contains(&scope));
    active.fold(name.to_string(), |name, transform| transform.replace(&name))
}

impl Transform {
    fn replace(&self, name: &str) -> String {
        let mut result = String::new();
        // How far the name is in the result, where to look next, and the end of the last match.
        let (mut done, mut start, mut last_end) = (0, 0, None);
        let mut number = 0;
        while let Some((from, to)) = self.pattern.find_at(name, start) {
            let after = |at: usize| at + name[at..].chars().next().map_or(1, char::len_utf8);
            start = if from == to { after(to) } else { to };
            // An empty match does not follow another one.
            if from < to || last_end != Some(from) {
                number += 1;
                if number >= self.first {
                    result += &name[done..from];
                    result += &self.expand(name, &self.pattern.groups(name, (from, to)));
                    done = to;
                    if !self.is_global {
                        break;
                    }
                }
                last_end = Some(to);
            }
            if start > name.len() {
                break;
            }
        }
        result + &name[done..]
    }

    fn expand(&self, name: &str, groups: &[Option<(usize, usize)>]) -> String {
        let mut result = String::new();
        let mut case = Case::Same;
        let mut next = None;
        for piece in &self.replacement {
            let text = match piece {
                Piece::Case(new @ (Case::NextUpper | Case::NextLower)) => {
                    next = Some(*new);
                    continue;
                }
                Piece::Case(new) => {
                    case = *new;
                    continue;
                }
                Piece::Text(text) => text,
                Piece::Group(number) => {
                    let range = groups.get(*number).copied().flatten();
                    range.map_or("", |(from, to)| &name[from..to])
                }
            };
            for c in text.chars() {
                match next.take().unwrap_or(case) {
                    Case::Upper | Case::NextUpper => result.extend(c.to_uppercase()),
                    Case::Lower | Case::NextLower => result.extend(c.to_lowercase()),
                    Case::Same => result.push(c),
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{Scope, apply, parse};

    /// Each of these was given to GNU tar 1.35, with this answer.
    #[test]
    fn changes_names_like_gnu_tar() {
        for (expression, name, answer) in [
            ("s/d/&&/g", "d/dd", "dd/dddd"),
            (r"s/\(.\)\/\(.*\)/\2-\1/", "d/plain", "plain-d"),
            (r"s/[a-z]/\U&/g", "d/plain", "D/PLAIN"),
            (r"s/\w*$/\u&/", "d/plain", "d/Plain"),
            ("s/D/x/i", "d/plain", "x/plain"),
            ("s/(p|q)/z/x", "d/plain", "d/zlain"),
            ("s/(p|q)/z/", "d/plain", "d/plain"),
            ("s/a/b/2", "a/a/a", "a/b/a"),
            ("s/a/b/2g", "a/a/a", "a/b/b"),
            ("s/a/b/;s/b/c/", "a", "c"),
            ("s|^|pre/|", "d", "pre/d"),
            ("s,a\\+,b,", "aaa", "b"),
            ("s/*/x/", "a*", "ax"),
            ("s/[]x]/y/g", "a]x", "ayy"),
        ] {
            let transforms = parse(expression).unwrap();
            assert_eq!(
                apply(&transforms, Scope::Member, name),
                answer,
                "{expression}"
            );
        }
        for expression in [
            "",
            "nonsense",
            "s/a",
            "s/a/b",
            "s/a/b/q",
            "s/[a/b/",
            "s/[^/]*$//",
        ] {
            assert!(parse(expression).is_none(), "{expression}");
        }
    }

    #[test]
    fn has_scopes() {
        let transforms = parse("flags=r;s/a/b/;s/c/d/s;s/e/f/R").unwrap();
        assert_eq!(apply(&transforms, Scope::Member, "ace"), "bde");
        assert_eq!(apply(&transforms, Scope::Symlink, "ace"), "ade");
    }
}
