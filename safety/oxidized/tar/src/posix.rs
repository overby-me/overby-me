//! Patterns of POSIX for the crate `regex`, whose syntax is another one in many places, and which takes the first alternative that
//! fits where POSIX wants the longest. The ports of grep, sed, awk, tar and bash have the same copy of this file.

use std::sync::Mutex;

use regex::{Regex, RegexBuilder};
use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::nfa::thompson;
use regex_automata::util::syntax;
use regex_automata::{Anchored, Input, MatchKind};

#[derive(Clone, Copy, Default)]
pub struct Syntax {
    pub is_extended: bool,
    /// As in grep: an operator with nothing to repeat does nothing, and a brace that starts no interval stands for itself. For
    /// others both are mistakes.
    pub is_lenient: bool,
    /// As in sed: a `)` with no `(` before it is a mistake in an extended pattern too, and does not stand for itself.
    pub needs_pairs: bool,
    /// How many groups there are before this pattern, if it becomes a part of a larger one.
    pub first_group: usize,
}

pub struct Translated {
    pub pattern: String,
    /// Such as `\1`, which the crate `regex` does not have.
    pub has_references: bool,
    #[allow(dead_code, reason = "not all ports need it")]
    pub groups: usize,
}

type Checked<T> = Result<T, &'static str>;

const REPEAT: &str = "Invalid preceding regular expression";
const INTERVAL: &str = "Invalid content of \\{\\}";
const BRACKET: &str = "Unmatched [, [^, [:, [., or [=";
const RANGE: &str = "Invalid range end";
/// In memory, for a pattern with thousands of parts.
const LARGEST_SIZE: usize = 1 << 28;

/// The errors are those of the GNU C library.
pub fn translate(pattern: &str, syntax: Syntax) -> Checked<Translated> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut result = String::new();
    // Where the groups start that are not closed yet, with their numbers.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut groups = 0;
    let mut has_references = false;
    // There is nothing yet that an operator could repeat, and a `^` is an anchor.
    let mut is_start = true;
    // What an operator repeats starts here, and whether it is repeated already.
    let (mut atom, mut is_repeated) = (0, false);
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let is_escaped = c == '\\';
        let c = if is_escaped {
            *chars.get(i + 1).ok_or("Trailing backslash")?
        } else {
            c
        };
        i += 1 + usize::from(is_escaped);
        let is_operator = is_escaped != syntax.is_extended;
        let was_start = std::mem::replace(&mut is_start, false);
        let end = result.len();
        let repeats = match c {
            '*' => !is_escaped,
            '+' | '?' | '{' => is_operator,
            _ => false,
        };
        if repeats {
            let operator = if c == '{' {
                match interval(&chars[i..], syntax) {
                    Ok(Some((operator, length))) => {
                        i += length;
                        operator
                    }
                    Ok(None) => String::new(),
                    Err(_) if was_start => return Err(REPEAT),
                    Err(problem) => return Err(problem),
                }
            } else {
                c.to_string()
            };
            if operator.is_empty() {
                result += "\\{";
            } else if !was_start {
                if is_repeated {
                    // `*?` is something else in the crate `regex`.
                    result.insert_str(atom, "(?:");
                    result.push(')');
                }
                result += &operator;
                is_repeated = true;
                continue;
            } else if syntax.is_extended && syntax.is_lenient {
                is_start = true;
                continue;
            } else if syntax.is_extended || c == '{' {
                return Err(REPEAT);
            } else {
                result.extend(['\\', c]);
            }
            (atom, is_repeated) = (end, false);
            continue;
        }
        (atom, is_repeated) = (end, false);
        match c {
            '(' if is_operator => {
                groups += 1;
                open.push((end, groups));
                result.push('(');
                is_start = true;
            }
            ')' if is_operator => match open.pop() {
                Some((start, _)) => {
                    atom = start;
                    result.push(')');
                }
                None if syntax.is_extended && !syntax.needs_pairs => result += "\\)",
                None => return Err("Unmatched ) or \\)"),
            },
            '|' if is_operator => {
                result.push('|');
                is_start = true;
            }
            '.' if !is_escaped => result.push('.'),
            '^' if !is_escaped && (syntax.is_extended || was_start) => {
                result.push('^');
                is_start = true;
            }
            '$' if !is_escaped && (syntax.is_extended || is_end(&chars[i..])) => result.push('$'),
            '[' if !is_escaped => i = bracket(&chars, i, syntax, &mut result)?,
            'w' | 'W' | 's' | 'S' | 'b' | 'B' if is_escaped => result.extend(['\\', c]),
            '<' if is_escaped => result += r"\b{start}",
            '>' if is_escaped => result += r"\b{end}",
            '`' if is_escaped => result += r"\A",
            '\'' if is_escaped => result += r"\z",
            '1'..='9' if is_escaped => {
                let number = c.to_digit(10).unwrap_or(0) as usize;
                if number > groups || open.iter().any(|(_, open)| *open == number) {
                    return Err("Invalid back reference");
                }
                result += &format!("(?:\\{})", syntax.first_group + number);
                has_references = true;
            }
            c => result += &regex::escape(c.encode_utf8(&mut [0; 4])),
        }
    }
    if !open.is_empty() {
        return Err("Unmatched ( or \\(");
    }
    Ok(Translated {
        pattern: result,
        has_references,
        groups,
    })
}

/// In a basic pattern a `$` is an anchor only there.
fn is_end(rest: &[char]) -> bool {
    matches!(rest, [] | ['\\', ')' | '|', ..])
}

/// What follows a `{`, and how long it is. None if the brace stands for itself.
fn interval(rest: &[char], syntax: Syntax) -> Checked<Option<(String, usize)>> {
    const LARGEST: u32 = 32767;
    let close: &[char] = if syntax.is_extended {
        &['}']
    } else {
        &['\\', '}']
    };
    let length = rest.windows(close.len()).position(|end| end == close);
    let stands_for_itself = syntax.is_extended && syntax.is_lenient;
    let Some(length) = length else {
        return if stands_for_itself {
            Ok(None)
        } else {
            Err("Unmatched \\{")
        };
    };
    let content: String = rest[..length].iter().collect();
    let (least, most) = content.split_once(',').unwrap_or((&content, &content));
    let is_number = |text: &str| text.chars().all(|c| c.is_ascii_digit());
    if !is_number(least) || !is_number(most) || content.is_empty() {
        return if stands_for_itself && !content.is_empty() {
            Ok(None)
        } else {
            Err(INTERVAL)
        };
    }
    let number = |text: &str| text.parse().unwrap_or(LARGEST + 1);
    let least = if least.is_empty() { 0 } else { number(least) };
    let is_too_large = least > LARGEST || !most.is_empty() && number(most) > LARGEST;
    if is_too_large {
        return Err("Regular expression too big");
    }
    if !most.is_empty() && number(most) < least {
        return Err(INTERVAL);
    }
    Ok(Some((format!("{{{least},{most}}}"), length + close.len())))
}

/// Adds what follows a `[`, and says where it ends.
fn bracket(chars: &[char], start: usize, syntax: Syntax, result: &mut String) -> Checked<usize> {
    result.push('[');
    let mut i = start;
    if chars.get(i) == Some(&'^') {
        result.push('^');
        i += 1;
    }
    let first = i;
    let push = |result: &mut String, c: char| *result += &format!("\\x{{{:x}}}", u32::from(c));
    let mut has_only_characters = true;
    loop {
        match chars.get(i..).unwrap_or_default() {
            [] => return Err(BRACKET),
            [']', ..] if i > first => {
                let is_mistake =
                    has_only_characters && matches!(chars[start..i], [':', _, .., ':']);
                if is_mistake && syntax.is_lenient {
                    return Err("character class syntax is [[:space:]], not [:space:]");
                }
                result.push(']');
                return Ok(i + 1);
            }
            ['[', ':', name @ ..] => {
                has_only_characters = false;
                let length = name
                    .windows(2)
                    .position(|end| end == [':', ']'])
                    .ok_or(BRACKET)?;
                let name: String = name[..length].iter().collect();
                *result += class(&name).ok_or("Invalid character class name")?;
                i += length + 4;
                if let Some(['-', next, ..]) = chars.get(i..)
                    && *next != ']'
                {
                    return Err(RANGE);
                }
                continue;
            }
            _ => {}
        }
        let (low, next) = member(chars, i)?;
        i = next;
        push(result, low);
        match chars.get(i..).unwrap_or_default() {
            ['-', ']', ..] | ['-'] => continue,
            ['-', '[', ':' | '=', ..] => return Err(RANGE),
            ['-', ..] => {}
            _ => continue,
        }
        has_only_characters = false;
        let (high, next) = member(chars, i + 1)?;
        i = next;
        let goes_on = matches!(chars.get(i..), Some(['-', next, ..]) if *next != ']');
        if low > high || goes_on {
            return Err(RANGE);
        }
        result.push('-');
        push(result, high);
    }
}

/// One character of a bracket, and where the next one starts. A backslash stands for itself there.
fn member(chars: &[char], i: usize) -> Checked<(char, usize)> {
    match chars.get(i..).unwrap_or_default() {
        ['[', open @ ('.' | '='), rest @ ..] => {
            let end = rest
                .windows(2)
                .position(|end| end == [*open, ']'])
                .ok_or(BRACKET)?;
            match rest[..end] {
                [c] => Ok((c, i + 5)),
                _ => Err("Invalid collation character"),
            }
        }
        [c, ..] => Ok((*c, i + 1)),
        [] => Err(BRACKET),
    }
}

/// For all letters, not only those of ASCII, which is what these names mean to the crate `regex`.
fn class(name: &str) -> Option<&'static str> {
    Some(match name {
        "alnum" => r"\p{Alphabetic}\p{Nd}",
        "alpha" => r"\p{Alphabetic}",
        "blank" => "[:blank:]",
        "cntrl" => r"\p{Cc}",
        "digit" => "0-9",
        "graph" => r"[:graph:]\p{L}\p{M}\p{N}\p{P}\p{S}",
        "lower" => r"\p{Lowercase}",
        "print" => r"[:print:]\p{L}\p{M}\p{N}\p{P}\p{S}\p{Zs}",
        "punct" => r"[:punct:]\p{P}\p{S}",
        "space" => r"\s",
        "upper" => r"\p{Uppercase}",
        "xdigit" => "0-9A-Fa-f",
        _ => return None,
    })
}

/// A pattern in the syntax of the crate `regex` that takes the longest match of those that start first.
#[derive(Debug)]
pub struct Pattern {
    first: Regex,
    longest: Option<Longest>,
}

/// For patterns of which the crate `regex` may find a shorter match.
#[derive(Debug)]
struct Longest {
    dfa: DFA,
    cache: Mutex<Cache>,
    /// Has to fit all of a text.
    whole: Regex,
}

#[derive(Clone, Copy, Default)]
pub struct Options {
    pub ignores_case: bool,
    /// `^` and `$` fit at each line.
    pub has_lines: bool,
    pub dot_is_newline: bool,
}

impl Pattern {
    pub fn new(pattern: &str, options: Options) -> Result<Self, String> {
        let build = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(options.ignores_case)
                .multi_line(options.has_lines)
                .dot_matches_new_line(options.dot_is_newline)
                .size_limit(LARGEST_SIZE)
                .build()
                .map_err(|e| e.to_string())
        };
        let first = build(pattern)?;
        let config = syntax::Config::new()
            .case_insensitive(options.ignores_case)
            .multi_line(options.has_lines)
            .dot_matches_new_line(options.dot_is_newline);
        let dfa = Self::can_be_longer(pattern).then(|| {
            DFA::builder()
                .configure(
                    DFA::config()
                        .match_kind(MatchKind::All)
                        .unicode_word_boundary(true),
                )
                .syntax(config)
                .thompson(thompson::Config::new())
                .build(pattern)
        });
        // Without it the first one that fits is taken.
        let longest = dfa
            .and_then(Result::ok)
            .map(|dfa| -> Result<Longest, String> {
                Ok(Longest {
                    cache: Mutex::new(dfa.create_cache()),
                    whole: build(&format!("\\A(?:{pattern})\\z"))?,
                    dfa,
                })
            });
        Ok(Self {
            first,
            longest: longest.transpose()?,
        })
    }

    /// With alternatives, or with a group that is repeated.
    fn can_be_longer(pattern: &str) -> bool {
        let repeats = |after: &str| after.starts_with(['*', '+', '?', '{']);
        pattern.contains('|')
            || pattern
                .match_indices(')')
                .any(|(at, _)| repeats(&pattern[at + 1..]))
    }

    #[allow(dead_code, reason = "not all ports need it")]
    pub fn is_match(&self, text: &str) -> bool {
        self.first.is_match(text)
    }

    /// The next match from there on.
    pub fn find_at(&self, text: &str, start: usize) -> Option<(usize, usize)> {
        let found = self.first.find_at(text, start)?;
        let longest = self.longest.as_ref().and_then(|longest| {
            let input = Input::new(text)
                .range(found.start()..)
                .anchored(Anchored::Yes);
            let mut cache = longest.cache.lock().ok()?;
            longest.dfa.try_search_fwd(&mut cache, &input).ok()?
        });
        let end = longest.map_or(found.end(), |longest| longest.offset().max(found.end()));
        Some((found.start(), end))
    }

    /// The groups of a match that was found, the first of them the match itself.
    #[allow(dead_code, reason = "not all ports need it")]
    pub fn groups(&self, text: &str, (start, end): (usize, usize)) -> Vec<Option<(usize, usize)>> {
        let ranges = |captures: regex::Captures, offset: usize| {
            let range =
                |group: Option<regex::Match>| group.map(|g| (offset + g.start(), offset + g.end()));
            captures.iter().map(range).collect()
        };
        let as_first = self.first.captures_at(text, start);
        if let Some(captures) =
            as_first.filter(|captures| captures.get(0).map(|m| m.end()) == Some(end))
        {
            return ranges(captures, 0);
        }
        let whole = self
            .longest
            .as_ref()
            .and_then(|longest| longest.whole.captures(&text[start..end]));
        whole.map_or(vec![Some((start, end))], |captures| ranges(captures, start))
    }

    #[allow(dead_code, reason = "not all ports need it")]
    pub fn count_groups(&self) -> usize {
        self.first.captures_len() - 1
    }
}

#[cfg(test)]
mod tests {
    use super::{Options, Pattern, Syntax, translate};

    /// Each of these was given to the GNU programs, with this answer.
    #[test]
    fn matches_like_posix() {
        let find = |pattern: &str, is_extended, text| {
            let syntax = Syntax {
                is_extended,
                ..Syntax::default()
            };
            let translated = translate(pattern, syntax).unwrap().pattern;
            let pattern = Pattern::new(&translated, Options::default()).unwrap();
            let found = pattern.find_at(text, 0);
            found.map(|(start, end)| &text[start..end])
        };
        for (pattern, is_extended, text, found) in [
            ("C++", false, "a C++ b", Some("C++")),
            ("what?", false, "what?", Some("what?")),
            ("a\\+", false, "baab", Some("aa")),
            ("\\(^a\\)", false, "ab", Some("a")),
            ("^a$\\|^b$", false, "b", Some("b")),
            ("a$b", false, "a$b", Some("a$b")),
            ("*a", false, "*a", Some("*a")),
            ("x*+", false, "xx+", Some("xx+")),
            ("a\\{,2\\}b", false, "aaab", Some("aab")),
            ("[\\.]", false, "a\\b", Some("\\")),
            ("[]-a]", false, "^", Some("^")),
            ("[a&&b]", false, "&", Some("&")),
            ("[[:alpha:][:digit:]_]*", false, "é1_ ", Some("é1_")),
            ("a|ab", true, "ab", Some("ab")),
            ("(a|ab)(c|bcd)", true, "abcd", Some("abcd")),
            ("a?(ab)?", true, "ab", Some("ab")),
            ("a*?b", true, "aab", Some("aab")),
            ("a{2}{2}", true, "aaaaa", Some("aaaa")),
            ("a)", true, "a)", Some("a)")),
        ] {
            assert_eq!(find(pattern, is_extended, text), found, "{pattern}");
        }
    }

    #[test]
    fn refuses_mistakes() {
        for (pattern, is_extended, problem) in [
            ("a\\", false, "Trailing backslash"),
            ("\\(", false, "Unmatched ( or \\("),
            ("\\)", false, "Unmatched ) or \\)"),
            ("a\\{1", false, "Unmatched \\{"),
            ("a{2,1}", true, "Invalid content of \\{\\}"),
            ("*a", true, "Invalid preceding regular expression"),
            ("(a)\\2", true, "Invalid back reference"),
            ("[a", true, "Unmatched [, [^, [:, [., or [="),
            ("[z-a]", true, "Invalid range end"),
            ("[[:x:]]", true, "Invalid character class name"),
        ] {
            let syntax = Syntax {
                is_extended,
                ..Syntax::default()
            };
            assert_eq!(translate(pattern, syntax).err(), Some(problem), "{pattern}");
        }
    }

    #[test]
    fn has_groups_of_the_longest_match() {
        let pattern = Pattern::new("(a|ab)(c|bcd)?", Options::default()).unwrap();
        let found = pattern.find_at("xabcd", 0).unwrap();
        assert_eq!(found, (1, 5));
        let groups = pattern.groups("xabcd", found);
        assert_eq!(groups, [Some((1, 5)), Some((1, 2)), Some((2, 5))]);
    }
}
