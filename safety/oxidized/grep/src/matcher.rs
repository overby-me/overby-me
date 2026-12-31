//! The patterns of the command line, ready to be looked for in a line.

use std::cell::LazyCell;
use std::collections::HashSet;
use std::process;

use aho_corasick::{AhoCorasick, Input, MatchKind};
use fancy_regex::{Regex as FancyRegex, RegexBuilder as FancyRegexBuilder};
use oxidized_pcre2::Regex as Pcre2Regex;

use crate::args::{Options, Syntax};
use crate::names;
use crate::posix::{self, Pattern, translate};

/// Steps back that a pattern may take. The limit for those of Perl is a part of what they do, for others it only is an end.
const PERL_LIMIT: u32 = 10_000;
const REFERENCE_LIMIT: usize = 100_000_000;

enum Kind {
    Posix(Pattern),
    /// With references to groups, such as `\1`.
    WithReferences(Box<FancyRegex>),
    Perl(Box<Pcre2Regex>),
    Fixed(Box<Texts>),
    /// Without regard to case. In lines with other letters than those of ASCII only a pattern knows which ones are the same.
    AnyCase(Box<Matcher>, LazyMatcher),
    Several(Vec<Matcher>),
}

type LazyMatcher = LazyCell<Box<Matcher>, Box<dyn FnOnce() -> Box<Matcher>>>;
type Range = (usize, usize);

pub(crate) struct Matcher {
    kind: Kind,
    /// Of a pattern that can be empty, or of fixed text. Otherwise that is a part of the pattern.
    checks_words: bool,
    checks_lines: bool,
}

fn fail(message: &str) -> ! {
    eprintln!("grep: {message}");
    process::exit(2);
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_word_match(text: &str, start: usize, end: usize) -> bool {
    start < end
        && !text[..start].chars().next_back().is_some_and(is_word)
        && !text[end..].chars().next().is_some_and(is_word)
}

impl Matcher {
    fn of(kind: Kind) -> Self {
        Self {
            kind,
            checks_words: false,
            checks_lines: false,
        }
    }

    pub(crate) fn is_match(&self, text: &str) -> bool {
        match &self.kind {
            Kind::AnyCase(ascii, other) => return any_case(ascii, other, text).is_match(text),
            Kind::Several(matchers) => {
                return matchers.iter().any(|matcher| matcher.is_match(text));
            }
            _ => {}
        }
        if self.checks_lines {
            return match &self.kind {
                Kind::Fixed(texts) => texts.is_one(text),
                _ => self.all_matches(text).contains(&(0, text.len())),
            };
        }
        if self.checks_words {
            // An empty pattern fits an empty line only.
            return text.is_empty() && self.is_match_somewhere(text)
                || !self.find_matches(text).is_empty();
        }
        self.is_match_somewhere(text)
    }

    fn is_match_somewhere(&self, text: &str) -> bool {
        match &self.kind {
            Kind::Posix(pattern) => pattern.is_match(text),
            Kind::WithReferences(pattern) => match pattern.is_match(text) {
                Ok(is_match) => is_match,
                Err(e) => fail(&describe(&e.to_string())),
            },
            Kind::Perl(pattern) => match pattern.is_match(&names::encode(text)) {
                Ok(is_match) => is_match,
                Err(e) => fail(&describe(&e.to_string())),
            },
            Kind::Fixed(texts) => texts.longest.is_match(text),
            Kind::AnyCase(..) | Kind::Several(_) => self.is_match(text),
        }
    }

    /// From left to right, none of them within another one.
    pub(crate) fn find_matches(&self, text: &str) -> Vec<Range> {
        if self.checks_words && !matches!(self.kind, Kind::Fixed(_)) {
            let mut matches = self.all_matches(text);
            matches.retain(|&(start, end)| is_word_match(text, start, end));
            return matches;
        }
        self.all_matches(text)
    }

    fn all_matches(&self, text: &str) -> Vec<Range> {
        match &self.kind {
            Kind::Fixed(texts) if self.checks_words => texts.words(text, 0),
            Kind::Fixed(texts) => {
                let matches = texts.longest.find_iter(text);
                matches.map(|found| (found.start(), found.end())).collect()
            }
            Kind::AnyCase(ascii, other) => any_case(ascii, other, text).find_matches(text),
            _ => collect(text, |start| self.find_at(text, start)),
        }
    }

    /// The first one that does not start before `start`.
    fn find_at(&self, text: &str, start: usize) -> Option<Range> {
        match &self.kind {
            Kind::Posix(pattern) => pattern.find_at(text, start),
            Kind::WithReferences(pattern) => {
                let found = pattern.find_from_pos(text, start);
                let found = found.unwrap_or_else(|e| fail(&describe(&e.to_string())));
                found.map(|found| (found.start(), found.end()))
            }
            Kind::Perl(pattern) => {
                let bytes = &names::encode(text)[..];
                let has_raw_bytes = bytes.len() != text.len();
                // A raw byte is longer in the text.
                let in_bytes = |at: usize| match has_raw_bytes {
                    true => names::encode(&text[..at]).len(),
                    false => at,
                };
                let in_text = |at: usize| match has_raw_bytes {
                    true => names::decode_content(&bytes[..at]).len(),
                    false => at,
                };
                let found = pattern.find_at(bytes, in_bytes(start));
                let found = found.unwrap_or_else(|e| fail(&describe(&e.to_string())));
                found.map(|found| (in_text(found.start()), in_text(found.end())))
            }
            Kind::Fixed(texts) if self.checks_words => texts.words(text, start).first().copied(),
            Kind::Fixed(texts) => {
                let found = texts.longest.find(Input::new(text).range(start..));
                found.map(|found| (found.start(), found.end()))
            }
            Kind::AnyCase(ascii, other) => any_case(ascii, other, text).find_at(text, start),
            Kind::Several(matchers) => {
                let all = matchers
                    .iter()
                    .filter_map(|matcher| matcher.find_at(text, start));
                all.min_by_key(|&(start, end)| (start, std::cmp::Reverse(end)))
            }
        }
    }
}

fn any_case<'m>(ascii: &'m Matcher, other: &'m LazyMatcher, text: &str) -> &'m Matcher {
    let is_ascii = text.is_ascii() || !names::is_utf8_locale();
    if is_ascii { ascii } else { other }
}

fn describe(problem: &str) -> String {
    let is_limit = ["backtrack", "match limit", "depth limit"];
    if is_limit.iter().any(|limit| problem.contains(limit)) {
        return "exceeded PCRE's backtracking limit".to_string();
    }
    format!("PCRE error: {problem}")
}

/// All that `find` says from a place on, one behind the other.
fn collect(text: &str, find: impl Fn(usize) -> Option<Range>) -> Vec<Range> {
    let mut matches = Vec::new();
    let mut start = 0;
    while start <= text.len() {
        let Some((from, to)) = find(start) else {
            break;
        };
        matches.push((from, to));
        start = if from < to {
            to
        } else {
            to + text[to..].chars().next().map_or(1, char::len_utf8)
        };
    }
    matches
}

/// Texts that are looked for all at once, however many there are.
struct Texts {
    /// In small letters if the case does not matter.
    texts: HashSet<String>,
    ignores_case: bool,
    /// Of those that start first, the longest.
    longest: AhoCorasick,
    /// All of them, for `-w`, since one that is no word can have one in it.
    all: AhoCorasick,
}

impl Texts {
    fn new(texts: &[String], ignores_case: bool) -> Self {
        let build = |kind| {
            let automaton = AhoCorasick::builder()
                .match_kind(kind)
                .ascii_case_insensitive(ignores_case)
                .build(texts);
            automaton.unwrap_or_else(|e| fail(&e.to_string()))
        };
        Self {
            texts: match ignores_case {
                true => texts.iter().map(|text| text.to_ascii_lowercase()).collect(),
                false => texts.iter().cloned().collect(),
            },
            ignores_case,
            longest: build(MatchKind::LeftmostLongest),
            all: build(MatchKind::Standard),
        }
    }

    fn is_one(&self, text: &str) -> bool {
        if self.ignores_case {
            return self.texts.contains(&text.to_ascii_lowercase());
        }
        self.texts.contains(text)
    }

    /// Those that do not start before `start`.
    fn words(&self, text: &str, start: usize) -> Vec<Range> {
        let all = self
            .all
            .find_overlapping_iter(Input::new(text).range(start..))
            .map(|found| (found.start(), found.end()));
        let mut words: Vec<_> = all
            .filter(|&(start, end)| is_word_match(text, start, end))
            .collect();
        words.sort_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
        let mut last = 0;
        words.retain(|&(start, end)| {
            let is_free = start >= last;
            last = if is_free { end } else { last };
            is_free
        });
        words
    }
}

/// Above this many it is worth it to look for the plain ones apart from the others.
const MANY: usize = 50;

pub(crate) fn build_matcher(opts: &Options) -> Matcher {
    if opts.syntax == Syntax::Perl {
        return pattern_matcher(opts);
    }
    let is_plain = |pattern: &String| {
        opts.syntax == Syntax::Fixed || !pattern.contains(|c| r"\.*[]^$+?(){}|".contains(c))
    };
    let (plain, special): (Vec<_>, Vec<_>) = opts.patterns.iter().cloned().partition(is_plain);
    if special.is_empty() {
        return text_matcher(opts);
    }
    if plain.len() < MANY {
        return pattern_matcher(opts);
    }
    let only = |patterns| Options {
        patterns,
        ..opts.clone()
    };
    let matchers = vec![text_matcher(&only(plain)), pattern_matcher(&only(special))];
    Matcher::of(Kind::Several(matchers))
}

fn text_matcher(opts: &Options) -> Matcher {
    if opts.ignore_case && !opts.patterns.iter().all(|text| text.is_ascii()) {
        return pattern_matcher(opts);
    }
    let texts = Matcher {
        kind: Kind::Fixed(Box::new(Texts::new(&opts.patterns, opts.ignore_case))),
        checks_words: opts.word_regexp,
        checks_lines: opts.line_regexp,
    };
    if !opts.ignore_case {
        return texts;
    }
    let opts = opts.clone();
    let other = LazyCell::new(Box::new(move || Box::new(pattern_matcher(&opts))) as Box<_>);
    Matcher::of(Kind::AnyCase(Box::new(texts), other))
}

fn pattern_matcher(opts: &Options) -> Matcher {
    // An empty pattern has no edges that a pattern could look for.
    let checks_edges = opts.patterns.iter().any(String::is_empty);
    Matcher {
        kind: match opts.syntax {
            Syntax::Perl => perl(opts, checks_edges),
            _ => posix(opts, checks_edges),
        },
        checks_words: opts.word_regexp && checks_edges,
        checks_lines: opts.line_regexp && checks_edges,
    }
}

fn with_edges(
    pattern: String,
    opts: &Options,
    checks_edges: bool,
    start: &str,
    end: &str,
) -> String {
    if checks_edges {
        pattern
    } else if opts.line_regexp {
        format!("^(?:{pattern})$")
    } else if opts.word_regexp {
        format!("{start}(?:{pattern}){end}")
    } else {
        pattern
    }
}

fn posix(opts: &Options, checks_edges: bool) -> Kind {
    let mut parts = Vec::new();
    let mut groups = 0;
    let mut has_references = false;
    for pattern in &opts.patterns {
        let syntax = posix::Syntax {
            is_extended: opts.syntax == Syntax::Extended,
            is_lenient: true,
            first_group: groups,
            ..posix::Syntax::default()
        };
        if opts.syntax == Syntax::Fixed {
            parts.push(regex::escape(pattern));
            continue;
        }
        let translated = translate(pattern, syntax).unwrap_or_else(|problem| {
            // GNU grep gives up on so many groups before it sees that they are not closed.
            let is_huge = pattern.len() > 10_000 && problem.contains('(');
            fail(if is_huge { "stack overflow" } else { problem })
        });
        groups += translated.groups;
        has_references |= translated.has_references;
        parts.push(format!(
            "(?:{})",
            leave_out_raw_bytes(&translated.pattern, opts.null_data)
        ));
    }
    let pattern = parts.join("|");
    let refuse = |problem: &str| -> ! {
        if problem.contains("nest") || pattern.len() > 1000 {
            fail("stack overflow");
        }
        fail(problem);
    };
    if has_references {
        let pattern = with_edges(pattern.clone(), opts, checks_edges, r"(?<!\w)", r"(?!\w)");
        let built = FancyRegexBuilder::new(&pattern)
            .case_insensitive(opts.ignore_case)
            .dot_matches_new_line(opts.null_data)
            .backtrack_limit(REFERENCE_LIMIT)
            .build();
        return match built {
            Ok(pattern) => Kind::WithReferences(Box::new(pattern)),
            Err(e) => refuse(&e.to_string()),
        };
    }
    let (start, end) = (r"\b{start-half}", r"\b{end-half}");
    let pattern = with_edges(pattern.clone(), opts, checks_edges, start, end);
    let options = posix::Options {
        ignores_case: opts.ignore_case,
        dot_is_newline: opts.null_data,
        ..posix::Options::default()
    };
    match Pattern::new(&pattern, options) {
        Ok(pattern) => Kind::Posix(pattern),
        Err(problem) => refuse(&problem),
    }
}

fn perl(opts: &Options, checks_edges: bool) -> Kind {
    let pattern = match &opts.patterns[..] {
        [pattern] => pattern.clone(),
        _ => fail("the -P option only supports a single pattern"),
    };
    let pattern = with_edges(pattern, opts, checks_edges, r"(?<!\w)", r"(?!\w)");
    let mut options = oxidized_pcre2::CompileOptions::default();
    options.caseless = opts.ignore_case;
    options.multiline = false;
    options.dollar_endonly = opts.null_data;
    match Pcre2Regex::with_options(&pattern, options) {
        Ok(mut pattern) => {
            pattern.set_match_limit(PERL_LIMIT);
            Kind::Perl(Box::new(pattern))
        }
        Err(e) => {
            let problem = e.to_string();
            if problem.contains("back reference") || problem.contains("subpattern") {
                fail("reference to non-existent subpattern");
            }
            fail(&problem);
        }
    }
}

/// A byte that is not UTF-8 is no character, so `.`, `\S`, `\W` and `[^a]` do not fit the ones that stand for it, see names.rs.
fn leave_out_raw_bytes(pattern: &str, dot_is_newline: bool) -> String {
    const RAW: &str = r"\x{10FF80}-\x{10FFFF}";
    if !names::is_utf8_locale() {
        return pattern.to_string();
    }
    let mut result = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let mut depth = 0;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('S') if depth == 0 => result += &format!(r"[^\s{RAW}]"),
                Some('W') if depth == 0 => result += &format!(r"[^\w{RAW}]"),
                escaped => {
                    result.push(c);
                    result.extend(escaped);
                }
            },
            '.' if depth == 0 => {
                let newline = if dot_is_newline { "" } else { r"\n" };
                result += &format!("[^{newline}{RAW}]");
            }
            '[' => {
                depth += 1;
                result.push(c);
                if depth == 1 && chars.next_if_eq(&'^').is_some() {
                    result += &format!("^{RAW}");
                }
            }
            ']' if depth > 0 => {
                depth -= 1;
                result.push(c);
            }
            c => result.push(c),
        }
    }
    result
}
