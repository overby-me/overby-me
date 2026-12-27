//! `src/shared/pcre2-util.c`, with a matcher of its own for the syntax of PCRE2.
//!
//! Upstream uses PCRE2 without UTF mode, so everything here is about bytes and ASCII letters. Not there,
//! and refused by the compiler: recursion and subroutine calls, callouts, backtracking verbs, `\X`.

use std::collections::HashMap;
use std::ops::Range;

use sd_basic::{Errno, Result, log_debug, log_error};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PatternCompileCase {
    /// Insensitive unless the pattern has an upper case letter.
    #[default]
    Auto,
    Sensitive,
    Insensitive,
}

pub fn pattern_compile_and_log(pattern: &str, case: PatternCompileCase) -> Result<Pattern> {
    let caseless = match case {
        PatternCompileCase::Sensitive => false,
        PatternCompileCase::Insensitive => true,
        PatternCompileCase::Auto => !pattern.bytes().any(|c| c.is_ascii_uppercase()),
    };
    log_debug!(
        "Doing case {} matching based on {}",
        if caseless { "insensitive" } else { "sensitive" },
        if case == PatternCompileCase::Auto {
            "pattern casing"
        } else {
            "request"
        }
    );
    Pattern::new(pattern.as_bytes(), caseless).map_err(|e| {
        log_error!("Bad pattern \"{pattern}\": {e}");
        Errno::EINVAL
    })
}

/// Where the (first) match is, `None` if there is none.
pub fn pattern_matches_and_log(pattern: &Pattern, message: &[u8]) -> Result<Option<Range<usize>>> {
    pattern.find(message).map_err(|e| {
        log_error!("Pattern matching failed: {e}");
        Errno::EINVAL
    })
}

/// `pattern_matches_and_log()` for callers that go on without the pattern if it takes too long.
pub fn pattern_matches(pattern: &Pattern, message: &[u8]) -> bool {
    matches!(pattern_matches_and_log(pattern, message), Ok(Some(_)))
}

/// PCRE2's descriptions of errors, by which upstream's messages are recognized.
type Error = &'static str;

const E_BACKSLASH_AT_END: Error = "\\ at end of pattern";
const E_C_AT_END: Error = "\\c at end of pattern";
const E_UNRECOGNIZED_ESCAPE: Error = "unrecognized character follows \\";
const E_QUANTIFIER_ORDER: Error = "numbers out of order in {} quantifier";
const E_QUANTIFIER_TOO_BIG: Error = "number too big in {} quantifier";
const E_UNTERMINATED_CLASS: Error = "missing terminating ] for character class";
const E_CLASS_ESCAPE: Error = "escape sequence is invalid in character class";
const E_CLASS_RANGE: Error = "range out of order in character class";
const E_CLASS_INVALID_RANGE: Error = "invalid range in character class";
const E_CLASS_N: Error = "\\N is not supported in a class";
const E_HYPHEN: Error = "invalid hyphen in option setting";
const E_KEEP_IN_LOOK: Error =
    "\\K is not allowed in lookarounds (but see PCRE2_EXTRA_ALLOW_LOOKAROUND_BSK)";
const E_NOTHING_TO_REPEAT: Error = "quantifier does not follow a repeatable item";
const E_UNRECOGNIZED_GROUP: Error = "unrecognized character after (? or (?-";
const E_POSIX_OUTSIDE_CLASS: Error = "POSIX named classes are supported only within a class";
const E_POSIX_COLLATING: Error = "POSIX collating elements are not supported";
const E_MISSING_PARENTHESIS: Error = "missing closing parenthesis";
const E_NO_SUCH_GROUP: Error = "reference to non-existent subpattern";
const E_UNTERMINATED_COMMENT: Error = "missing ) after (?# comment";
const E_TOO_DEEP: Error = "parentheses are too deeply nested";
const E_TOO_LARGE: Error = "regular expression is too large";
const E_UNMATCHED_PARENTHESIS: Error = "unmatched closing parenthesis";
const E_CONDITION_PARENTHESIS: Error = "missing closing parenthesis for condition";
const E_LOOKBEHIND: Error = "length of lookbehind assertion is not limited";
const E_RELATIVE_ZERO: Error = "a relative value of zero is not allowed";
const E_CONDITION_BRANCHES: Error = "conditional subpattern contains more than two branches";
const E_CONDITION: Error = "atomic assertion expected after (?( or (?(?C)";
const E_POSIX_NAME: Error = "unknown POSIX class name";
const E_CODE_POINT: Error = "character code point value in \\x{} or \\o{} is too large";
const E_PERL_ESCAPE: Error = "PCRE2 does not support \\F, \\L, \\l, \\N{name}, \\U, or \\u";
const E_AFTER_P: Error = "unrecognized character after (?P";
const E_NAME_SYNTAX: Error = "syntax error in subpattern name (missing terminator?)";
const E_NAME_TWICE: Error = "two named subpatterns have the same name (PCRE2_DUPNAMES not set)";
const E_NAME_DIGIT: Error = "subpattern name must start with a non-digit";
const E_PROPERTY_SYNTAX: Error = "malformed \\P or \\p sequence";
const E_PROPERTY: Error = "unknown property after \\P or \\p";
const E_NAME_LENGTH: Error = "subpattern name is too long (maximum 128 code units)";
const E_OCTAL: Error = "octal value is greater than \\377 in 8-bit non-UTF-8 mode";
const E_BAD_G: Error = "a numbered reference must not be zero";
const E_G_SYNTAX: Error =
    "\\g is not followed by a braced, angle-bracketed, or quoted name/number or by a plain number";
const E_K_SYNTAX: Error = "\\k is not followed by a braced, angle-bracketed, or quoted name";
const E_NAME_EXPECTED: Error = "subpattern name expected";
const E_NON_OCTAL: Error = "non-octal character in \\o{} (closing brace missing?)";
const E_NON_HEX: Error = "non-hex character in \\x{} (closing brace missing?)";
const E_MISSING_O_BRACE: Error = "missing opening brace after \\o";
const E_VERB: Error = "(*VERB) not recognized or malformed";
const E_UNSUPPORTED: Error = "recursion, subroutine calls, callouts and \\X are not supported";
const E_MATCH_LIMIT: Error = "match limit exceeded";
const E_HEAP_LIMIT: Error = "heap limit exceeded";

const NEST_LIMIT: usize = 250;
const REPEAT_MAX: u32 = 65535;
const LOOKBEHIND_MAX: usize = 255;
const PROGRAM_MAX: usize = 1 << 20;
const MATCH_LIMIT: u32 = 10_000_000;
/// In entries, which makes for about the 20 MiB of PCRE2's default.
const STACK_MAX: usize = 20 * 1024 * 1024 / size_of::<Undo>();

#[derive(Clone, Copy, PartialEq, Eq)]
struct Set([u64; 4]);

impl Set {
    const EMPTY: Self = Self([0; 4]);
    const FULL: Self = Self([u64::MAX; 4]);

    fn of(f: impl Fn(u8) -> bool) -> Self {
        let mut s = Self::EMPTY;
        (0..=255).filter(|c| f(*c)).for_each(|c| s.insert(c));
        s
    }

    fn insert(&mut self, c: u8) {
        self.0[usize::from(c >> 6)] |= 1 << (c & 63);
    }

    fn contains(&self, c: u8) -> bool {
        self.0[usize::from(c >> 6)] & 1 << (c & 63) != 0
    }

    fn union(&mut self, other: &Self) {
        self.0.iter_mut().zip(other.0).for_each(|(a, b)| *a |= b);
    }

    fn inverted(&self) -> Self {
        Self(self.0.map(|w| !w))
    }

    fn with_other_case(mut self) -> Self {
        for c in b'a'..=b'z' {
            if self.contains(c) || self.contains(c.to_ascii_uppercase()) {
                self.insert(c);
                self.insert(c.to_ascii_uppercase());
            }
        }
        self
    }
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | 0x09..=0x0d)
}

/// A letter that is lower or upper case, as opposed to the ordinal indicators
fn is_cased(c: char) -> bool {
    c.is_alphabetic() && !matches!(c, '\u{aa}' | '\u{ba}')
}

fn class_escape(c: u8) -> Option<Set> {
    let s = match c.to_ascii_lowercase() {
        b'd' => Set::of(|c| c.is_ascii_digit()),
        b'w' => Set::of(is_word),
        b's' => Set::of(is_space),
        b'h' => Set::of(|c| matches!(c, b' ' | b'\t' | 0xa0)),
        b'v' => Set::of(|c| matches!(c, 0x0a..=0x0d | 0x85)),
        _ => return None,
    };
    Some(if c.is_ascii_uppercase() {
        s.inverted()
    } else {
        s
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Assertion {
    /// `\A`, `^` without `(?m)`, and `\G`
    Start,
    LineStart,
    /// `$` without `(?m)`, and `\Z`
    End,
    LineEnd,
    VeryEnd,
    WordBoundary,
    NoWordBoundary,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Greed {
    Greedy,
    Lazy,
    Possessive,
}

#[derive(Clone)]
enum Reference {
    Number(usize),
    Name(Vec<u8>),
}

#[derive(Clone)]
enum Node {
    Empty,
    Byte(u8),
    Set(Set),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    Capture(usize, Box<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greed: Greed,
    },
    Look {
        node: Box<Node>,
        behind: bool,
        negative: bool,
    },
    Atomic(Box<Node>),
    Assertion(Assertion),
    Backreference(Reference, bool),
    /// By whether a group matched, or by an assertion
    Condition {
        test: Box<Test>,
        yes: Box<Node>,
        no: Box<Node>,
    },
    /// `\K`
    Keep,
}

#[derive(Clone)]
enum Test {
    Group(Reference),
    Look(Node),
    /// `(?(DEFINE)`
    Never,
}

#[derive(Clone, Copy, Default)]
struct Flags {
    caseless: bool,
    multiline: bool,
    dotall: bool,
    extended: bool,
    extended_more: bool,
    no_auto_capture: bool,
}

struct Parser<'a> {
    p: &'a [u8],
    at: usize,
    depth: usize,
    n_groups: usize,
    max_group: usize,
    names: HashMap<Vec<u8>, usize>,
    /// Between `\Q` and `\E`
    quoting: bool,
    /// In how many lookarounds this is
    looking: usize,
}

type Parse<T> = std::result::Result<T, Error>;

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.p.get(self.at).copied()
    }

    fn peek_at(&self, n: usize) -> Option<u8> {
        self.p.get(self.at + n).copied()
    }

    fn eat(&mut self, s: &[u8]) -> bool {
        let found = self.p[self.at..].starts_with(s);
        if found {
            self.at += s.len();
        }
        found
    }

    fn skip_extended(&mut self, f: &Flags) {
        loop {
            if self.p[self.at..].starts_with(b"(?#") {
                // Left for atom(), which knows the error for a missing end.
                match self.p[self.at..].iter().position(|c| *c == b')') {
                    Some(n) => self.at += n + 1,
                    None => return,
                }
                continue;
            }
            if !f.extended {
                return;
            }
            match self.peek() {
                Some(c) if is_space(c) => self.at += 1,
                Some(b'#') => {
                    self.at += self.p[self.at..]
                        .iter()
                        .position(|c| *c == b'\n')
                        .unwrap_or(self.p.len() - self.at);
                }
                _ => return,
            }
        }
    }

    /// Everything up to the end or a closing parenthesis, which is left in place.
    fn alternatives(&mut self, f: &mut Flags, reset_groups: bool) -> Parse<Vec<Node>> {
        self.depth += 1;
        if self.depth > NEST_LIMIT {
            return Err(E_TOO_DEEP);
        }
        let first_group = self.n_groups;
        let mut last_group = first_group;
        let mut all = Vec::new();
        loop {
            all.push(self.sequence(f)?);
            if !self.eat(b"|") {
                break;
            }
            if reset_groups {
                last_group = last_group.max(self.n_groups);
                self.n_groups = first_group;
            }
        }
        self.n_groups = self.n_groups.max(last_group);
        self.depth -= 1;
        Ok(all)
    }

    fn sequence(&mut self, f: &mut Flags) -> Parse<Node> {
        let mut items: Vec<Node> = Vec::new();
        loop {
            if self.quoting {
                if self.eat(b"\\E") {
                    self.quoting = false;
                    continue;
                }
                let Some(c) = self.peek() else { break };
                self.at += 1;
                items.push(literal(c, f));
                if self.p[self.at..].starts_with(b"\\E") {
                    self.at += 2;
                    self.quoting = false;
                    self.quantifier(&mut items, f)?;
                }
                continue;
            }
            self.skip_extended(f);
            match self.peek() {
                None | Some(b'|' | b')') => break,
                Some(b'\\') if self.peek_at(1) == Some(b'Q') => {
                    self.at += 2;
                    self.quoting = true;
                    continue;
                }
                Some(b'\\') if self.peek_at(1) == Some(b'E') => {
                    self.at += 2;
                    continue;
                }
                Some(b'*' | b'+' | b'?') => return Err(E_NOTHING_TO_REPEAT),
                Some(b'{') if self.braces(false)?.is_some() => return Err(E_NOTHING_TO_REPEAT),
                _ => {}
            }
            if let Some(node) = self.atom(f)? {
                items.push(node);
                self.quantifier(&mut items, f)?;
            }
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.remove(0),
            _ => Node::Cat(items),
        })
    }

    /// The numbers of a `{}` quantifier, `None` if the brace is a literal one.
    fn braces(&mut self, consume: bool) -> Parse<Option<(u32, Option<u32>)>> {
        let start = self.at;
        let mut at = self.at + 1;
        let blanks = |at: &mut usize| {
            while matches!(self.p.get(*at), Some(b' ' | b'\t')) {
                *at += 1;
            }
        };
        let number = |at: &mut usize| -> Parse<Option<u32>> {
            let begin = *at;
            let mut n = 0u32;
            while let Some(c) = self.p.get(*at).filter(|c| c.is_ascii_digit()) {
                n = n.saturating_mul(10).saturating_add(u32::from(c - b'0'));
                *at += 1;
            }
            Ok((*at > begin).then_some(n))
        };
        blanks(&mut at);
        let min = number(&mut at)?;
        blanks(&mut at);
        let comma = self.p.get(at) == Some(&b',');
        let mut max = min;
        if comma {
            at += 1;
            blanks(&mut at);
            max = number(&mut at)?;
            blanks(&mut at);
        }
        if self.p.get(at) != Some(&b'}') || (min.is_none() && max.is_none()) {
            return Ok(None);
        }
        if min.unwrap_or(0) > REPEAT_MAX || max.unwrap_or(0) > REPEAT_MAX {
            return Err(E_QUANTIFIER_TOO_BIG);
        }
        let min = min.unwrap_or(0);
        if max.is_some_and(|max| max < min) {
            return Err(E_QUANTIFIER_ORDER);
        }
        self.at = if consume { at + 1 } else { start };
        Ok(Some((min, max)))
    }

    fn quantifier(&mut self, items: &mut Vec<Node>, f: &Flags) -> Parse<()> {
        while self.eat(b"\\E") {}
        self.skip_extended(f);
        let (min, max) = match self.peek() {
            Some(b'*') => (0, None),
            Some(b'+') => (1, None),
            Some(b'?') => (0, Some(1)),
            Some(b'{') => match self.braces(true)? {
                Some(r) => {
                    // The position is behind the brace already.
                    self.at -= 1;
                    r
                }
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        self.at += 1;
        let greed = if self.eat(b"?") {
            Greed::Lazy
        } else if self.eat(b"+") {
            Greed::Possessive
        } else {
            Greed::Greedy
        };
        let Some(node) = items.pop() else {
            return Err(E_NOTHING_TO_REPEAT);
        };
        if matches!(node, Node::Assertion(_) | Node::Keep) {
            return Err(E_NOTHING_TO_REPEAT);
        }
        items.push(Node::Repeat {
            node: Box::new(node),
            min,
            max,
            greed,
        });
        self.skip_extended(f);
        match self.peek() {
            Some(b'*' | b'+' | b'?') => Err(E_NOTHING_TO_REPEAT),
            Some(b'{') if self.braces(false)?.is_some() => Err(E_NOTHING_TO_REPEAT),
            _ => Ok(()),
        }
    }

    /// `None` for what does not match anything by itself, such as `(?i)`.
    fn atom(&mut self, f: &mut Flags) -> Parse<Option<Node>> {
        let c = self.p[self.at];
        self.at += 1;
        Ok(Some(match c {
            b'^' => Node::Assertion(if f.multiline {
                Assertion::LineStart
            } else {
                Assertion::Start
            }),
            b'$' => Node::Assertion(if f.multiline {
                Assertion::LineEnd
            } else {
                Assertion::End
            }),
            b'.' => Node::Set(if f.dotall {
                Set::FULL
            } else {
                Set::of(|c| c != b'\n')
            }),
            b'[' => return self.class(f).map(Some),
            b'(' => return self.group(f),
            b'\\' => return self.escape(f).map(Some),
            c => literal(c, f),
        }))
    }

    fn close(&mut self) -> Parse<()> {
        if self.eat(b")") {
            Ok(())
        } else {
            Err(E_MISSING_PARENTHESIS)
        }
    }

    fn name(&mut self, end: u8) -> Parse<Vec<u8>> {
        let begin = self.at;
        match self.peek() {
            Some(c) if c.is_ascii_digit() => return Err(E_NAME_DIGIT),
            Some(c) if is_word(c) => {}
            _ => return Err(E_NAME_EXPECTED),
        }
        while self.peek().is_some_and(is_word) {
            self.at += 1;
        }
        let name = self.p[begin..self.at].to_vec();
        if name.len() > 128 {
            return Err(E_NAME_LENGTH);
        }
        if self.peek() != Some(end) {
            return Err(E_NAME_SYNTAX);
        }
        self.at += 1;
        Ok(name)
    }

    fn number(&mut self) -> Option<usize> {
        let begin = self.at;
        let mut n = 0usize;
        while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
            n = n.saturating_mul(10).saturating_add(usize::from(c - b'0'));
            self.at += 1;
        }
        (self.at > begin).then_some(n)
    }

    fn capture(&mut self, name: Option<Vec<u8>>, f: &Flags) -> Parse<Node> {
        self.n_groups += 1;
        let n = self.n_groups;
        self.max_group = self.max_group.max(n);
        if let Some(name) = name
            && self.names.insert(name, n).is_some_and(|old| old != n)
        {
            return Err(E_NAME_TWICE);
        }
        let body = alternation(self.alternatives(&mut f.clone(), false)?);
        self.close()?;
        Ok(Node::Capture(n, Box::new(body)))
    }

    fn look(&mut self, f: &Flags, behind: bool, negative: bool) -> Parse<Node> {
        self.looking += 1;
        let node = Box::new(alternation(self.alternatives(&mut f.clone(), false)?));
        self.looking -= 1;
        self.close()?;
        Ok(Node::Look {
            node,
            behind,
            negative,
        })
    }

    fn group(&mut self, f: &mut Flags) -> Parse<Option<Node>> {
        if self.peek() == Some(b'*') {
            return self.verb(f).map(Some);
        }
        if !self.eat(b"?") {
            if f.no_auto_capture {
                let body = alternation(self.alternatives(&mut f.clone(), false)?);
                self.close()?;
                return Ok(Some(body));
            }
            return self.capture(None, f).map(Some);
        }
        let node = if self.eat(b"#") {
            let n = self.p[self.at..]
                .iter()
                .position(|c| *c == b')')
                .ok_or(E_UNTERMINATED_COMMENT)?;
            self.at += n + 1;
            return Ok(None);
        } else if self.eat(b"=") {
            self.look(f, false, false)?
        } else if self.eat(b"!") {
            self.look(f, false, true)?
        } else if self.eat(b"<=") {
            self.look(f, true, false)?
        } else if self.eat(b"<!") {
            self.look(f, true, true)?
        } else if self.eat(b">") {
            let body = alternation(self.alternatives(&mut f.clone(), false)?);
            self.close()?;
            Node::Atomic(Box::new(body))
        } else if self.eat(b"|") {
            let body = alternation(self.alternatives(&mut f.clone(), true)?);
            self.close()?;
            body
        } else if self.eat(b"<") {
            let name = self.name(b'>')?;
            self.capture(Some(name), f)?
        } else if self.eat(b"'") {
            let name = self.name(b'\'')?;
            self.capture(Some(name), f)?
        } else if self.eat(b"P") {
            match self.peek() {
                Some(b'<') => {
                    self.at += 1;
                    let name = self.name(b'>')?;
                    self.capture(Some(name), f)?
                }
                Some(b'=') => {
                    self.at += 1;
                    Node::Backreference(Reference::Name(self.name(b')')?), f.caseless)
                }
                Some(b'>') => return Err(E_UNSUPPORTED),
                _ => return Err(E_AFTER_P),
            }
        } else if self.eat(b"(") {
            self.condition(f)?
        } else {
            return self.options(f);
        };
        Ok(Some(node))
    }

    fn options(&mut self, f: &mut Flags) -> Parse<Option<Node>> {
        let mut new = *f;
        let mut on = true;
        if self.eat(b"^") {
            new = Flags::default();
            if self.peek() == Some(b'-') {
                return Err(E_HYPHEN);
            }
        }
        loop {
            let Some(c) = self.peek() else {
                return Err(E_MISSING_PARENTHESIS);
            };
            self.at += 1;
            match c {
                b')' => {
                    *f = new;
                    return Ok(None);
                }
                b':' => {
                    let body = alternation(self.alternatives(&mut new, false)?);
                    self.close()?;
                    return Ok(Some(body));
                }
                b'-' if on && !self.peek().is_some_and(|c| c.is_ascii_digit()) => on = false,
                b'i' => new.caseless = on,
                b'm' => new.multiline = on,
                b's' => new.dotall = on,
                b'n' => new.no_auto_capture = on,
                b'x' => {
                    new.extended = on;
                    new.extended_more = on && self.eat(b"x");
                }
                // Without effect: duplicate names, ungreedy is not asked for, ASCII is all there is.
                b'a' => {
                    while self.peek().is_some_and(|c| b"DSWPT".contains(&c)) {
                        self.at += 1;
                    }
                }
                b'R' | b'&' | b'C' | b'0'..=b'9' | b'+' | b'-' => return Err(E_UNSUPPORTED),
                _ => return Err(E_UNRECOGNIZED_GROUP),
            }
        }
    }

    fn condition(&mut self, f: &Flags) -> Parse<Node> {
        let test = if self.eat(b"?") {
            // An assertion, whose own parentheses are the ones of the condition.
            let (behind, negative) = if self.eat(b"=") {
                (false, false)
            } else if self.eat(b"!") {
                (false, true)
            } else if self.eat(b"<=") {
                (true, false)
            } else if self.eat(b"<!") {
                (true, true)
            } else {
                return Err(E_CONDITION);
            };
            Test::Look(self.look(f, behind, negative)?)
        } else if self.peek().is_some_and(|c| c.is_ascii_digit()) {
            let n = self.number().unwrap_or(0);
            if !self.eat(b")") {
                return Err(E_CONDITION_PARENTHESIS);
            }
            Test::Group(Reference::Number(n))
        } else if let Some(c @ (b'+' | b'-')) = self.peek() {
            self.at += 1;
            let n = self.number().ok_or(E_CONDITION)?;
            if !self.eat(b")") {
                return Err(E_CONDITION_PARENTHESIS);
            }
            Test::Group(Reference::Number(self.relative(c == b'-', n)?))
        } else if self.eat(b"DEFINE)") {
            Test::Never
        } else if self.eat(b"<") {
            let name = self.name(b'>')?;
            self.close().ok().ok_or(E_CONDITION_PARENTHESIS)?;
            Test::Group(Reference::Name(name))
        } else if self.eat(b"'") {
            let name = self.name(b'\'')?;
            self.close().ok().ok_or(E_CONDITION_PARENTHESIS)?;
            Test::Group(Reference::Name(name))
        } else {
            Test::Group(Reference::Name(self.name(b')')?))
        };
        let mut branches = self.alternatives(&mut f.clone(), false)?;
        self.close()?;
        if branches.len() > 2 {
            return Err(E_CONDITION_BRANCHES);
        }
        let no = if branches.len() == 2 {
            branches.remove(1)
        } else {
            Node::Empty
        };
        Ok(Node::Condition {
            test: Box::new(test),
            yes: Box::new(branches.remove(0)),
            no: Box::new(no),
        })
    }

    /// The names of assertions and atomic groups that look like verbs.
    fn verb(&mut self, f: &Flags) -> Parse<Node> {
        self.at += 1;
        const NAMES: [(&[u8], &[u8], bool, bool); 4] = [
            (b"pla:", b"positive_lookahead:", false, false),
            (b"nla:", b"negative_lookahead:", false, true),
            (b"plb:", b"positive_lookbehind:", true, false),
            (b"nlb:", b"negative_lookbehind:", true, true),
        ];
        for (short, long, behind, negative) in NAMES {
            if self.eat(short) || self.eat(long) {
                return self.look(f, behind, negative);
            }
        }
        if self.eat(b"atomic:") {
            let body = alternation(self.alternatives(&mut f.clone(), false)?);
            self.close()?;
            return Ok(Node::Atomic(Box::new(body)));
        }
        Err(E_VERB)
    }

    fn relative(&self, backwards: bool, n: usize) -> Parse<usize> {
        if n == 0 {
            return Err(E_RELATIVE_ZERO);
        }
        if backwards {
            if n > self.n_groups {
                Err(E_NO_SUCH_GROUP)
            } else {
                Ok(self.n_groups + 1 - n)
            }
        } else {
            Ok(self.n_groups + n)
        }
    }

    fn hex_digits(&mut self, max: usize) -> u32 {
        let mut n = 0;
        for _ in 0..max {
            let Some(d) = self.peek().and_then(|c| char::from(c).to_digit(16)) else {
                break;
            };
            n = n * 16 + d;
            self.at += 1;
        }
        n
    }

    fn octal_digits(&mut self, max: usize) -> u32 {
        let mut n = 0;
        for _ in 0..max {
            let Some(d) = self.peek().and_then(|c| char::from(c).to_digit(8)) else {
                break;
            };
            n = n * 8 + d;
            self.at += 1;
        }
        n
    }

    /// `{...}` with a number in the given base
    fn braced(&mut self, radix: u32, error: Error) -> Parse<u8> {
        let digits = self.p[self.at..]
            .iter()
            .position(|c| *c == b'}')
            .ok_or(error)?;
        let s = self.p[self.at + 1..self.at + digits].trim_ascii();
        if s.is_empty() || !s.iter().all(|c| char::from(*c).is_digit(radix)) {
            return Err(error);
        }
        self.at += digits + 1;
        let n = s.iter().fold(0u32, |n, c| {
            n.saturating_mul(radix)
                .saturating_add(char::from(*c).to_digit(radix).unwrap_or(0))
        });
        u8::try_from(n).ok().ok_or(E_CODE_POINT)
    }

    /// Escapes that stand for one byte, inside and outside of classes. The backslash and `c` are consumed.
    fn byte_escape(&mut self, c: u8) -> Parse<Option<u8>> {
        Ok(Some(match c {
            b'a' => 0x07,
            b'e' => 0x1b,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'c' => {
                let x = self.peek().ok_or(E_C_AT_END)?;
                self.at += 1;
                if !(b' '..=b'~').contains(&x) {
                    return Err("\\c must be followed by a printable ASCII character");
                }
                x.to_ascii_uppercase() ^ 0x40
            }
            b'x' if self.peek() == Some(b'{') => self.braced(16, E_NON_HEX)?,
            b'x' => self.hex_digits(2) as u8,
            b'o' if self.peek() == Some(b'{') => self.braced(8, E_NON_OCTAL)?,
            b'o' => return Err(E_MISSING_O_BRACE),
            b'0' => self.octal_digits(2) as u8,
            c if !c.is_ascii_alphanumeric() => c,
            _ => return Ok(None),
        }))
    }

    fn property(&mut self, negate: bool, f: &Flags) -> Parse<Set> {
        let mut name = match self.peek() {
            Some(b'{') => {
                let n = self.p[self.at..]
                    .iter()
                    .position(|c| *c == b'}')
                    .ok_or(E_PROPERTY_SYNTAX)?;
                let name = &self.p[self.at + 1..self.at + n];
                self.at += n + 1;
                name
            }
            Some(_) => {
                self.at += 1;
                &self.p[self.at - 1..self.at]
            }
            None => return Err(E_PROPERTY_SYNTAX),
        };
        let mut negate = negate;
        if let Some(rest) = name.strip_prefix(b"^") {
            negate = !negate;
            name = rest;
        }
        let of = |f: fn(char) -> bool| Set::of(|c| f(char::from(c)));
        // As far as code points below 256 go
        let s = match name {
            b"Any" => Set::FULL,
            b"L" => of(char::is_alphabetic),
            b"L&" => of(is_cased),
            b"Lu" | b"Ll" if f.caseless => of(is_cased),
            b"Lu" => of(char::is_uppercase),
            b"Ll" => of(|c| c.is_lowercase() && !matches!(c, '\u{aa}' | '\u{ba}')),
            b"N" => of(char::is_numeric),
            b"Nd" => of(|c| c.is_ascii_digit()),
            b"Z" | b"Zs" => of(|c| matches!(c, ' ' | '\u{a0}')),
            b"C" | b"Cc" => of(char::is_control),
            b"Xan" => of(char::is_alphanumeric),
            b"Xwd" => of(|c| c.is_alphanumeric() || c == '_'),
            b"Xsp" | b"Xps" => Set::of(|c| is_space(c) || matches!(c, 0x85 | 0xa0)),
            b"P" => Set::of(|c| {
                (c.is_ascii_punctuation() && !b"$+<=>^`|~".contains(&c))
                    || matches!(c, 0xa1 | 0xa7 | 0xab | 0xb6 | 0xb7 | 0xbb | 0xbf)
            }),
            b"S" => Set::of(|c| {
                b"$+<=>^`|~".contains(&c)
                    || matches!(c, 0xa2..=0xa6 | 0xa8 | 0xa9 | 0xac | 0xae..=0xb1 | 0xb4 | 0xb8 | 0xd7 | 0xf7)
            }),
            _ => return Err(E_PROPERTY),
        };
        Ok(if negate { s.inverted() } else { s })
    }

    fn reference(&mut self, f: &Flags) -> Parse<Node> {
        let end = match self.peek() {
            Some(b'{') => Some(b'}'),
            Some(b'<' | b'\'') => return Err(E_UNSUPPORTED),
            _ => None,
        };
        if end.is_some() {
            self.at += 1;
        }
        let sign = self.peek().filter(|c| matches!(c, b'+' | b'-'));
        if sign.is_some() {
            self.at += 1;
        }
        let r = match (self.number(), sign, end) {
            (Some(n), Some(s), _) => Reference::Number(self.relative(s == b'-', n)?),
            (Some(0), None, _) => return Err(E_BAD_G),
            (Some(n), None, _) => Reference::Number(n),
            (None, None, Some(end)) => {
                return Ok(Node::Backreference(
                    Reference::Name(self.name(end)?),
                    f.caseless,
                ));
            }
            _ => return Err(E_G_SYNTAX),
        };
        if end.is_some_and(|end| !self.eat(&[end])) {
            return Err(E_G_SYNTAX);
        }
        Ok(Node::Backreference(r, f.caseless))
    }

    fn escape(&mut self, f: &Flags) -> Parse<Node> {
        let c = self.peek().ok_or(E_BACKSLASH_AT_END)?;
        self.at += 1;
        if let Some(s) = class_escape(c) {
            return Ok(Node::Set(s));
        }
        Ok(match c {
            b'A' | b'G' => Node::Assertion(Assertion::Start),
            b'Z' => Node::Assertion(Assertion::End),
            b'z' => Node::Assertion(Assertion::VeryEnd),
            b'b' => Node::Assertion(Assertion::WordBoundary),
            b'B' => Node::Assertion(Assertion::NoWordBoundary),
            b'K' if self.looking > 0 => return Err(E_KEEP_IN_LOOK),
            b'K' => Node::Keep,
            b'C' => Node::Set(Set::FULL),
            b'N' if self.peek() == Some(b'{')
                && self.at < self.p.len()
                && self.braces(false)?.is_none() =>
            {
                return Err(E_PERL_ESCAPE);
            }
            b'N' => Node::Set(Set::of(|c| c != b'\n')),
            b'R' => Node::Atomic(Box::new(Node::Alt(vec![
                Node::Cat(vec![Node::Byte(b'\r'), Node::Byte(b'\n')]),
                Node::Set(Set::of(|c| matches!(c, 0x0a..=0x0d | 0x85))),
            ]))),
            b'X' => return Err(E_UNSUPPORTED),
            b'F' | b'L' | b'l' | b'U' | b'u' => return Err(E_PERL_ESCAPE),
            b'p' => Node::Set(self.property(false, f)?),
            b'P' => Node::Set(self.property(true, f)?),
            b'g' => return self.reference(f),
            b'k' => {
                let end = match self.peek() {
                    Some(b'{') => b'}',
                    Some(b'<') => b'>',
                    Some(b'\'') => b'\'',
                    _ => return Err(E_K_SYNTAX),
                };
                self.at += 1;
                Node::Backreference(Reference::Name(self.name(end)?), f.caseless)
            }
            b'1'..=b'9' => {
                let start = self.at - 1;
                self.at = start;
                let n = self.number().unwrap_or(0);
                if n < 10 || c >= b'8' || n <= self.n_groups {
                    return Ok(Node::Backreference(Reference::Number(n), f.caseless));
                }
                self.at = start;
                literal(u8::try_from(self.octal_digits(3)).ok().ok_or(E_OCTAL)?, f)
            }
            _ => literal(self.byte_escape(c)?.ok_or(E_UNRECOGNIZED_ESCAPE)?, f),
        })
    }

    /// `[:name:]` at the position of the bracket, `None` if that is not what is there.
    fn posix_class(&mut self, f: &Flags) -> Parse<Option<Set>> {
        let rest = &self.p[self.at..];
        let Some(kind @ (b':' | b'.' | b'=')) = rest.get(1).copied() else {
            return Ok(None);
        };
        // The terminator must come before a closing bracket.
        let end = (2..rest.len())
            .take_while(|i| rest[*i] != b']' && rest[*i] != b'\\')
            .find(|i| rest[*i] == kind && rest.get(i + 1) == Some(&b']'));
        let Some(end) = end else { return Ok(None) };
        if kind != b':' {
            return Err(E_POSIX_COLLATING);
        }
        let mut name = &rest[2..end];
        let negate = name.first() == Some(&b'^');
        if negate {
            name = &name[1..];
        }
        let s = match name {
            b"lower" | b"upper" if f.caseless => Set::of(|c| c.is_ascii_alphabetic()),
            b"alpha" => Set::of(|c| c.is_ascii_alphabetic()),
            b"lower" => Set::of(|c| c.is_ascii_lowercase()),
            b"upper" => Set::of(|c| c.is_ascii_uppercase()),
            b"alnum" => Set::of(|c| c.is_ascii_alphanumeric()),
            b"ascii" => Set::of(|c| c.is_ascii()),
            b"blank" => Set::of(|c| matches!(c, b' ' | b'\t')),
            b"cntrl" => Set::of(|c| c.is_ascii_control()),
            b"digit" => Set::of(|c| c.is_ascii_digit()),
            b"graph" => Set::of(|c| c.is_ascii_graphic()),
            b"print" => Set::of(|c| c.is_ascii_graphic() || c == b' '),
            b"punct" => Set::of(|c| c.is_ascii_punctuation()),
            b"space" => Set::of(is_space),
            b"word" => Set::of(is_word),
            b"xdigit" => Set::of(|c| c.is_ascii_hexdigit()),
            _ => return Err(E_POSIX_NAME),
        };
        self.at += end + 2;
        Ok(Some(if negate { s.inverted() } else { s }))
    }

    fn class(&mut self, f: &Flags) -> Parse<Node> {
        // The bracket before this one is what makes these named classes.
        self.at -= 1;
        if self.posix_class(f)?.is_some() {
            return Err(E_POSIX_OUTSIDE_CLASS);
        }
        self.at += 1;

        let negate = self.eat(b"^");
        let mut set = Set::EMPTY;
        // The start of a potential range
        let mut previous: Option<u8> = None;
        let mut in_range = false;
        let mut after_set = false;
        let mut first = true;
        let mut quoting = false;
        loop {
            let c = self.peek().ok_or(E_UNTERMINATED_CLASS)?;
            if quoting && self.eat(b"\\E") {
                quoting = false;
                continue;
            }
            // What the item is: a single byte or a set
            let item: std::result::Result<u8, Set> = if quoting {
                self.at += 1;
                Ok(c)
            } else {
                match c {
                    b']' if !first => {
                        self.at += 1;
                        break;
                    }
                    b' ' | b'\t' if f.extended_more => {
                        self.at += 1;
                        continue;
                    }
                    b'[' => match self.posix_class(f)? {
                        Some(s) => Err(s),
                        None => {
                            self.at += 1;
                            Ok(c)
                        }
                    },
                    b'\\' => {
                        self.at += 1;
                        let e = self.peek().ok_or(E_BACKSLASH_AT_END)?;
                        self.at += 1;
                        match e {
                            b'Q' => {
                                quoting = true;
                                continue;
                            }
                            b'E' => continue,
                            b'b' => Ok(0x08),
                            b'p' => Err(self.property(false, f)?),
                            b'P' => Err(self.property(true, f)?),
                            b'N' => return Err(E_CLASS_N),
                            b'B' | b'R' | b'X' => return Err(E_CLASS_ESCAPE),
                            b'0'..=b'7' => {
                                self.at -= 1;
                                Ok(u8::try_from(self.octal_digits(3)).ok().ok_or(E_OCTAL)?)
                            }
                            _ => match class_escape(e) {
                                Some(s) => Err(s),
                                None => Ok(self.byte_escape(e)?.ok_or(E_UNRECOGNIZED_ESCAPE)?),
                            },
                        }
                    }
                    b'-' if !first
                        && previous.is_some()
                        && !in_range
                        && self.peek_at(1) != Some(b']') =>
                    {
                        self.at += 1;
                        in_range = true;
                        continue;
                    }
                    b'-' if after_set && self.peek_at(1) != Some(b']') => {
                        return Err(E_CLASS_INVALID_RANGE);
                    }
                    _ => {
                        self.at += 1;
                        Ok(c)
                    }
                }
            };
            first = false;
            after_set = item.is_err();
            match (item, in_range, previous) {
                (Ok(c), true, Some(from)) => {
                    if c < from {
                        return Err(E_CLASS_RANGE);
                    }
                    (from..=c).for_each(|c| set.insert(c));
                    previous = None;
                }
                (Ok(c), ..) => {
                    set.insert(c);
                    previous = Some(c);
                }
                (Err(_), true, _) => return Err(E_CLASS_INVALID_RANGE),
                (Err(s), ..) => {
                    set.union(&s);
                    previous = None;
                }
            }
            in_range = false;
        }
        if f.caseless {
            set = set.with_other_case();
        }
        Ok(Node::Set(if negate { set.inverted() } else { set }))
    }
}

fn literal(c: u8, f: &Flags) -> Node {
    if f.caseless && c.is_ascii_alphabetic() {
        let mut s = Set::EMPTY;
        s.insert(c);
        Node::Set(s.with_other_case())
    } else {
        Node::Byte(c)
    }
}

fn alternation(mut branches: Vec<Node>) -> Node {
    if branches.len() > 1 {
        return Node::Alt(branches);
    }
    match branches.remove(0) {
        // Only without a group around it is it not to be repeated.
        n @ (Node::Assertion(_) | Node::Keep) => Node::Cat(vec![n]),
        n => n,
    }
}

enum Inst {
    Byte(u8),
    Set(usize),
    /// A set repeated: the only loop that most patterns have, and the one that needs no stack entry per round
    Many {
        set: usize,
        min: usize,
        max: usize,
        lazy: bool,
    },
    /// Tries the first, then the second.
    Split(usize, usize),
    Jump(usize),
    Save(usize),
    /// Records the position in a register.
    Mark(usize),
    /// Goes there if nothing was matched since the mark, which would go on forever.
    ExitIfEmpty(usize, usize),
    Assertion(Assertion),
    Backreference(usize, bool),
    /// Goes there unless the group matched.
    UnlessGroup(usize, usize),
    /// What follows is a program of its own, which ends with `Accept`. Then goes there.
    Atomic(usize),
    /// `behind` is the range of lengths; goes to `next`, or to `otherwise` if there is one and it does not hold.
    Look {
        behind: Option<(usize, usize)>,
        negative: bool,
        next: usize,
        otherwise: Option<usize>,
    },
    Accept,
}

struct Compiler<'a> {
    names: &'a HashMap<Vec<u8>, usize>,
    n_groups: usize,
    program: Vec<Inst>,
    sets: Vec<Set>,
    n_marks: usize,
}

impl Compiler<'_> {
    fn push(&mut self, i: Inst) -> Parse<usize> {
        if self.program.len() >= PROGRAM_MAX {
            return Err(E_TOO_LARGE);
        }
        self.program.push(i);
        Ok(self.program.len() - 1)
    }

    fn set(&mut self, s: &Set) -> usize {
        self.sets.iter().position(|x| x == s).unwrap_or_else(|| {
            self.sets.push(*s);
            self.sets.len() - 1
        })
    }

    fn resolve(&self, r: &Reference) -> Parse<usize> {
        let n = match r {
            Reference::Number(n) => *n,
            Reference::Name(name) => *self.names.get(name).ok_or(E_NO_SUCH_GROUP)?,
        };
        if n == 0 || n > self.n_groups {
            Err(E_NO_SUCH_GROUP)
        } else {
            Ok(n)
        }
    }

    fn look(&mut self, node: &Node, behind: bool, negative: bool) -> Parse<usize> {
        let range = if behind {
            let (min, max) = length(node);
            let max = max
                .filter(|max| *max <= LOOKBEHIND_MAX)
                .ok_or(E_LOOKBEHIND)?;
            Some((min, max))
        } else {
            None
        };
        let at = self.push(Inst::Accept)?;
        self.node(node)?;
        self.push(Inst::Accept)?;
        self.program[at] = Inst::Look {
            behind: range,
            negative,
            next: self.program.len(),
            otherwise: None,
        };
        Ok(at)
    }

    fn node(&mut self, node: &Node) -> Parse<()> {
        match node {
            Node::Empty => {}
            Node::Byte(c) => {
                self.push(Inst::Byte(*c))?;
            }
            Node::Set(s) => {
                let s = self.set(s);
                self.push(Inst::Set(s))?;
            }
            Node::Cat(nodes) => nodes.iter().try_for_each(|n| self.node(n))?,
            Node::Alt(branches) => {
                let mut jumps = Vec::new();
                for (i, b) in branches.iter().enumerate() {
                    if i + 1 == branches.len() {
                        self.node(b)?;
                        break;
                    }
                    let split = self.push(Inst::Accept)?;
                    self.node(b)?;
                    jumps.push(self.push(Inst::Accept)?);
                    self.program[split] = Inst::Split(split + 1, self.program.len());
                }
                for j in jumps {
                    self.program[j] = Inst::Jump(self.program.len());
                }
            }
            Node::Capture(n, body) => {
                self.push(Inst::Save(2 * n))?;
                self.node(body)?;
                self.push(Inst::Save(2 * n + 1))?;
            }
            Node::Repeat {
                node,
                min,
                max,
                greed: Greed::Possessive,
            } => {
                let greedy = Node::Repeat {
                    node: node.clone(),
                    min: *min,
                    max: *max,
                    greed: Greed::Greedy,
                };
                self.node(&Node::Atomic(Box::new(greedy)))?;
            }
            Node::Repeat {
                node,
                min,
                max,
                greed,
            } => self.repeat(node, *min, *max, *greed == Greed::Lazy)?,
            Node::Look {
                node,
                behind,
                negative,
            } => {
                self.look(node, *behind, *negative)?;
            }
            Node::Atomic(body) => {
                let at = self.push(Inst::Accept)?;
                self.node(body)?;
                self.push(Inst::Accept)?;
                self.program[at] = Inst::Atomic(self.program.len());
            }
            Node::Assertion(a) => {
                self.push(Inst::Assertion(*a))?;
            }
            Node::Backreference(r, caseless) => {
                let n = self.resolve(r)?;
                self.push(Inst::Backreference(n, *caseless))?;
            }
            Node::Condition { test, yes, no } => {
                let at = match &**test {
                    Test::Group(r) => {
                        // Named like a group, or `R` for being in a recursion, which never is the case.
                        self.resolve(r)?;
                        self.push(Inst::Accept)?
                    }
                    Test::Look(Node::Look {
                        node,
                        behind,
                        negative,
                    }) => self.look(node, *behind, *negative)?,
                    Test::Look(_) | Test::Never => self.push(Inst::Accept)?,
                };
                self.node(yes)?;
                let jump = self.push(Inst::Accept)?;
                let start_of_no = self.program.len();
                self.node(no)?;
                self.program[jump] = Inst::Jump(self.program.len());
                match (&**test, &mut self.program[at]) {
                    (Test::Look(_), Inst::Look { otherwise, .. }) => *otherwise = Some(start_of_no),
                    (Test::Group(r), _) => {
                        self.program[at] = Inst::UnlessGroup(self.resolve(r)?, start_of_no)
                    }
                    _ => self.program[at] = Inst::Jump(start_of_no),
                }
            }
            Node::Keep => {
                self.push(Inst::Save(0))?;
            }
        }
        Ok(())
    }

    fn repeat(&mut self, node: &Node, min: u32, max: Option<u32>, lazy: bool) -> Parse<()> {
        let single = match node {
            Node::Set(s) => Some(*s),
            Node::Byte(c) => Some(Set::of(|x| x == *c)),
            _ => None,
        };
        if let Some(s) = single {
            let set = self.set(&s);
            let max = max.map_or(usize::MAX, |m| m as usize);
            self.push(Inst::Many {
                set,
                min: min as usize,
                max,
                lazy,
            })?;
            return Ok(());
        }
        if max == Some(0) {
            // For the references in there, which have to exist nevertheless
            let n = self.program.len();
            self.node(node)?;
            self.program.truncate(n);
            return Ok(());
        }
        let split = |first, second| {
            if lazy {
                Inst::Split(second, first)
            } else {
                Inst::Split(first, second)
            }
        };

        for _ in 0..min {
            self.node(node)?;
        }
        match max {
            None => {
                let mark = self.n_marks;
                self.n_marks += 1;
                let start = self.push(Inst::Accept)?;
                self.push(Inst::Mark(mark))?;
                self.node(node)?;
                let check = self.push(Inst::Accept)?;
                self.push(Inst::Jump(start))?;
                let end = self.program.len();
                self.program[start] = split(start + 1, end);
                self.program[check] = Inst::ExitIfEmpty(mark, end);
            }
            Some(max) => {
                let mut splits = Vec::new();
                for _ in min..max {
                    splits.push(self.push(Inst::Accept)?);
                    self.node(node)?;
                }
                let end = self.program.len();
                for s in splits {
                    self.program[s] = split(s + 1, end);
                }
            }
        }
        Ok(())
    }
}

/// The least and the most bytes a node can match, `None` for no limit.
fn length(node: &Node) -> (usize, Option<usize>) {
    match node {
        Node::Empty | Node::Look { .. } | Node::Assertion(_) | Node::Keep => (0, Some(0)),
        Node::Byte(_) | Node::Set(_) => (1, Some(1)),
        Node::Cat(nodes) => nodes
            .iter()
            .map(length)
            .fold((0, Some(0)), |(a, b), (c, d)| {
                (a + c, b.zip(d).map(|(b, d)| b + d))
            }),
        Node::Alt(nodes) => nodes
            .iter()
            .map(length)
            .reduce(|(a, b), (c, d)| (a.min(c), b.zip(d).map(|(b, d)| b.max(d))))
            .unwrap_or((0, Some(0))),
        Node::Capture(_, n) | Node::Atomic(n) => length(n),
        Node::Repeat { node, min, max, .. } => {
            let (a, b) = length(node);
            (
                a.saturating_mul(*min as usize),
                b.zip(*max).map(|(b, m)| b.saturating_mul(m as usize)),
            )
        }
        Node::Backreference(..) => (0, None),
        Node::Condition { yes, no, .. } => {
            let ((a, b), (c, d)) = (length(yes), length(no));
            (a.min(c), b.zip(d).map(|(b, d)| b.max(d)))
        }
    }
}

/// The bytes a match can start with, and whether it can also be empty.
fn first(node: &Node) -> (Set, bool) {
    match node {
        Node::Empty | Node::Look { .. } | Node::Assertion(_) | Node::Keep => (Set::EMPTY, true),
        Node::Byte(c) => (Set::of(|x| x == *c), false),
        Node::Set(s) => (*s, false),
        Node::Cat(nodes) => {
            let mut all = Set::EMPTY;
            for n in nodes {
                let (s, empty) = first(n);
                all.union(&s);
                if !empty {
                    return (all, false);
                }
            }
            (all, true)
        }
        Node::Alt(nodes) => {
            nodes
                .iter()
                .map(first)
                .fold((Set::EMPTY, false), |(mut a, e), (b, f)| {
                    a.union(&b);
                    (a, e || f)
                })
        }
        Node::Capture(_, n) | Node::Atomic(n) => first(n),
        Node::Repeat { max: Some(0), .. } => (Set::EMPTY, true),
        Node::Repeat { node, min, .. } => {
            let (s, empty) = first(node);
            (s, empty || *min == 0)
        }
        Node::Backreference(..) | Node::Condition { .. } => (Set::FULL, true),
    }
}

/// Where to try to find a match
enum Starts {
    Everywhere,
    At(Box<Set>),
    /// Only at the start of the subject
    Anchored,
    /// `.*` in front: if it does not match here it does not a few bytes later either.
    Lines,
}

fn starts(node: &Node) -> Starts {
    fn leading(node: &Node) -> &Node {
        match node {
            Node::Cat(nodes) => nodes.first().map_or(node, leading),
            _ => node,
        }
    }
    match leading(node) {
        Node::Assertion(Assertion::Start) => return Starts::Anchored,
        Node::Repeat {
            node,
            min: 0,
            max: None,
            greed: Greed::Greedy | Greed::Lazy,
        } => match &**node {
            Node::Set(s) if *s == Set::of(|c| c != b'\n') => return Starts::Lines,
            _ => {}
        },
        _ => {}
    }
    match first(node) {
        (s, false) => Starts::At(Box::new(s)),
        _ => Starts::Everywhere,
    }
}

/// A compiled pattern
pub struct Pattern {
    program: Vec<Inst>,
    sets: Vec<Set>,
    n_slots: usize,
    n_marks: usize,
    starts: Starts,
}

impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pattern({} instructions)", self.program.len())
    }
}

/// What to do to go back to where there was a choice
enum Undo {
    Branch {
        pc: usize,
        at: usize,
    },
    /// A greedy loop: gives back one byte after the other, down to `low`.
    Shorten {
        pc: usize,
        low: usize,
        at: usize,
    },
    /// A lazy loop: takes one more byte, up to `high`.
    Extend {
        pc: usize,
        set: usize,
        at: usize,
        high: usize,
    },
    Slot {
        slot: usize,
        old: usize,
    },
    Mark {
        mark: usize,
        old: usize,
    },
}

const UNSET: usize = usize::MAX;

struct State {
    undo: Vec<Undo>,
    slots: Vec<usize>,
    marks: Vec<usize>,
    steps: u32,
}

impl State {
    fn save(&mut self, slot: usize, at: usize) {
        let old = std::mem::replace(&mut self.slots[slot], at);
        self.undo.push(Undo::Slot { slot, old });
    }
}

impl Pattern {
    /// The error is PCRE2's description of it.
    pub fn new(pattern: &[u8], caseless: bool) -> std::result::Result<Self, &'static str> {
        let mut parser = Parser {
            p: pattern,
            at: 0,
            depth: 0,
            n_groups: 0,
            max_group: 0,
            names: HashMap::new(),
            quoting: false,
            looking: 0,
        };
        let mut flags = Flags {
            caseless,
            ..Default::default()
        };
        let node = alternation(parser.alternatives(&mut flags, false)?);
        if parser.at < pattern.len() {
            return Err(E_UNMATCHED_PARENTHESIS);
        }

        let mut c = Compiler {
            names: &parser.names,
            n_groups: parser.max_group,
            program: Vec::new(),
            sets: Vec::new(),
            n_marks: 0,
        };
        c.node(&node)?;
        c.push(Inst::Accept)?;
        Ok(Self {
            program: c.program,
            sets: c.sets,
            n_slots: 2 * (parser.max_group + 1),
            n_marks: c.n_marks,
            starts: starts(&node),
        })
    }

    /// Where the first match is. An error is about the resources that it would take to find out.
    pub fn find(&self, subject: &[u8]) -> std::result::Result<Option<Range<usize>>, &'static str> {
        let mut state = State {
            undo: Vec::new(),
            slots: vec![UNSET; self.n_slots],
            marks: vec![UNSET; self.n_marks],
            steps: 0,
        };
        let mut start = 0;
        loop {
            match &self.starts {
                Starts::Everywhere => {}
                Starts::Anchored if start > 0 => return Ok(None),
                Starts::Anchored => {}
                Starts::At(set) => match subject[start..].iter().position(|c| set.contains(*c)) {
                    Some(n) => start += n,
                    None => return Ok(None),
                },
                Starts::Lines if start > 0 && subject[start - 1] != b'\n' => {
                    match subject[start..].iter().position(|c| *c == b'\n') {
                        Some(n) => start += n + 1,
                        None => return Ok(None),
                    }
                }
                Starts::Lines => {}
            }
            state.slots.fill(UNSET);
            state.undo.clear();
            if let Some(end) = self.run(&mut state, subject, 0, start, None)? {
                let begin = if state.slots[0] == UNSET {
                    start
                } else {
                    state.slots[0]
                };
                // `\K` in an assertion can put the start behind the end.
                return Ok(Some(begin.min(end)..end));
            }
            if start >= subject.len() {
                return Ok(None);
            }
            start += 1;
        }
    }

    pub fn is_match(&self, subject: &[u8]) -> bool {
        matches!(self.find(subject), Ok(Some(_)))
    }

    fn holds(a: Assertion, s: &[u8], at: usize) -> bool {
        let boundary = || {
            let before = at > 0 && is_word(s[at - 1]);
            before != (at < s.len() && is_word(s[at]))
        };
        match a {
            Assertion::Start => at == 0,
            Assertion::LineStart => at == 0 || (s[at - 1] == b'\n' && at < s.len()),
            Assertion::End => at == s.len() || (at + 1 == s.len() && s[at] == b'\n'),
            Assertion::LineEnd => at == s.len() || s[at] == b'\n',
            Assertion::VeryEnd => at == s.len(),
            Assertion::WordBoundary => boundary(),
            Assertion::NoWordBoundary => !boundary(),
        }
    }

    /// Runs the program that starts at `pc` until its `Accept`, and returns where the match ends. On success
    /// what is needed to go back is left in `st.undo`; on failure all that this call added is undone.
    /// With `end` only a match that ends there counts.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per instruction, which are easier to compare in one place"
    )]
    fn run(
        &self,
        st: &mut State,
        s: &[u8],
        mut pc: usize,
        mut at: usize,
        end: Option<usize>,
    ) -> Parse<Option<usize>> {
        let base = st.undo.len();
        loop {
            // One round per instruction; a break out of the inner block is a failure to match.
            let ok = 'step: {
                match &self.program[pc] {
                    Inst::Byte(c) => {
                        if s.get(at) != Some(c) {
                            break 'step false;
                        }
                        at += 1;
                        pc += 1;
                    }
                    Inst::Set(set) => {
                        if !s.get(at).is_some_and(|c| self.sets[*set].contains(*c)) {
                            break 'step false;
                        }
                        at += 1;
                        pc += 1;
                    }
                    Inst::Many {
                        set,
                        min,
                        max,
                        lazy,
                    } => {
                        let high = s.len().min(at.saturating_add(*max));
                        let needed = if *lazy {
                            high.min(at.saturating_add(*min))
                        } else {
                            high
                        };
                        let taken = &self.sets[*set];
                        let n = s[at..needed]
                            .iter()
                            .position(|c| !taken.contains(*c))
                            .unwrap_or(needed - at);
                        if n < *min {
                            break 'step false;
                        }
                        pc += 1;
                        if *lazy {
                            at += n;
                            if at < high {
                                st.undo.push(Undo::Extend {
                                    pc,
                                    set: *set,
                                    at,
                                    high,
                                });
                            }
                        } else {
                            let low = at + min;
                            at += n;
                            if at > low {
                                st.undo.push(Undo::Shorten { pc, low, at });
                                // Straight to the first place where it can go on
                                if matches!(&self.program[pc], Inst::Byte(c) if s.get(at) != Some(c))
                                {
                                    break 'step false;
                                }
                            }
                        }
                    }
                    Inst::Split(first, second) => {
                        st.undo.push(Undo::Branch { pc: *second, at });
                        pc = *first;
                    }
                    Inst::Jump(to) => pc = *to,
                    Inst::Save(slot) => {
                        st.save(*slot, at);
                        pc += 1;
                    }
                    Inst::Mark(mark) => {
                        let old = std::mem::replace(&mut st.marks[*mark], at);
                        st.undo.push(Undo::Mark { mark: *mark, old });
                        pc += 1;
                    }
                    Inst::ExitIfEmpty(mark, exit) => {
                        pc = if st.marks[*mark] == at { *exit } else { pc + 1 }
                    }
                    Inst::Assertion(a) => {
                        if !Self::holds(*a, s, at) {
                            break 'step false;
                        }
                        pc += 1;
                    }
                    Inst::Backreference(n, caseless) => {
                        let (from, to) = (st.slots[2 * n], st.slots[2 * n + 1]);
                        if from == UNSET || to == UNSET || from > to {
                            break 'step false;
                        }
                        let Some(here) = s.get(at..at + (to - from)) else {
                            break 'step false;
                        };
                        let there = &s[from..to];
                        if !(here == there || (*caseless && here.eq_ignore_ascii_case(there))) {
                            break 'step false;
                        }
                        at += to - from;
                        pc += 1;
                    }
                    Inst::UnlessGroup(n, otherwise) => {
                        pc = if st.slots[2 * n + 1] == UNSET {
                            *otherwise
                        } else {
                            pc + 1
                        };
                    }
                    Inst::Atomic(next) => {
                        let mine = st.undo.len();
                        let Some(e) = self.run(st, s, pc + 1, at, None)? else {
                            break 'step false;
                        };
                        Self::commit(st, mine);
                        at = e;
                        pc = *next;
                    }
                    Inst::Look {
                        behind,
                        negative,
                        next,
                        otherwise,
                    } => {
                        let mine = st.undo.len();
                        let found = match behind {
                            None => self.run(st, s, pc + 1, at, None)?.is_some(),
                            Some((min, max)) => {
                                let mut found = false;
                                for n in *min..=(*max).min(at) {
                                    if self.run(st, s, pc + 1, at - n, Some(at))?.is_some() {
                                        found = true;
                                        break;
                                    }
                                }
                                found
                            }
                        };
                        if found {
                            if *negative {
                                Self::undo_all(st, mine)
                            } else {
                                Self::commit(st, mine)
                            }
                        }
                        match (found != *negative, otherwise) {
                            (true, _) => pc = *next,
                            (false, Some(otherwise)) => pc = *otherwise,
                            (false, None) => break 'step false,
                        }
                    }
                    Inst::Accept => {
                        if end.is_none_or(|end| end == at) {
                            return Ok(Some(at));
                        }
                        break 'step false;
                    }
                }
                true
            };
            if st.undo.len() > STACK_MAX {
                return Err(E_HEAP_LIMIT);
            }
            if ok {
                continue;
            }

            // Back to the last choice
            loop {
                if st.undo.len() == base {
                    return Ok(None);
                }
                match st.undo.pop() {
                    None => return Ok(None),
                    Some(Undo::Slot { slot, old }) => st.slots[slot] = old,
                    Some(Undo::Mark { mark, old }) => st.marks[mark] = old,
                    Some(Undo::Branch { pc: p, at: a }) => {
                        (pc, at) = (p, a);
                        break;
                    }
                    Some(Undo::Shorten { pc: p, low, at: a }) => {
                        let shorter = match &self.program[p] {
                            Inst::Byte(c) => {
                                s[low..a].iter().rposition(|x| x == c).map(|n| low + n)
                            }
                            _ => Some(a - 1),
                        };
                        let Some(a) = shorter else { continue };
                        if a > low {
                            st.undo.push(Undo::Shorten { pc: p, low, at: a });
                        }
                        (pc, at) = (p, a);
                        break;
                    }
                    Some(Undo::Extend {
                        pc: p,
                        set,
                        at: a,
                        high,
                    }) => {
                        if !self.sets[set].contains(s[a]) {
                            continue;
                        }
                        if a + 1 < high {
                            st.undo.push(Undo::Extend {
                                pc: p,
                                set,
                                at: a + 1,
                                high,
                            });
                        }
                        (pc, at) = (p, a + 1);
                        break;
                    }
                }
            }
            st.steps += 1;
            if st.steps > MATCH_LIMIT {
                return Err(E_MATCH_LIMIT);
            }
        }
    }

    /// Forgets about the choices since `base`, but not about how to restore groups.
    fn commit(st: &mut State, base: usize) {
        let mut keep = base;
        for i in base..st.undo.len() {
            if matches!(st.undo[i], Undo::Slot { .. } | Undo::Mark { .. }) {
                st.undo.swap(keep, i);
                keep += 1;
            }
        }
        st.undo.truncate(keep);
    }

    fn undo_all(st: &mut State, base: usize) {
        while st.undo.len() > base {
            match st.undo.pop() {
                Some(Undo::Slot { slot, old }) => st.slots[slot] = old,
                Some(Undo::Mark { mark, old }) => st.marks[mark] = old,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(pattern: &str, subject: &str) -> Option<Range<usize>> {
        Pattern::new(pattern.as_bytes(), false)
            .unwrap()
            .find(subject.as_bytes())
            .unwrap()
    }

    #[test]
    fn case_follows_the_pattern_unless_asked_for() {
        use PatternCompileCase::*;
        for (pattern, case, matches) in [
            ("foo", Auto, true),
            ("Foo", Auto, false),
            ("foo", Sensitive, false),
            ("foo", Insensitive, true),
            ("FoO", Insensitive, true),
        ] {
            let p = pattern_compile_and_log(pattern, case).unwrap();
            assert_eq!(
                pattern_matches_and_log(&p, b"a FOO").unwrap().is_some(),
                matches,
                "{pattern} {case:?}"
            );
        }
        assert_eq!(
            pattern_compile_and_log("(", Auto).unwrap_err(),
            Errno::EINVAL
        );
    }

    #[test]
    fn finds_the_leftmost_match() {
        assert_eq!(find("b+", "aabbbab"), Some(2..5));
        assert_eq!(find("b+?", "aabbbab"), Some(2..3));
        assert_eq!(find("a|ab", "xab"), Some(1..2));
        assert_eq!(find(".*b", "xaby\nbb"), Some(0..3));
        assert_eq!(find("", "xy"), Some(0..0));
        assert_eq!(find("$", "xy\n"), Some(2..2));
        assert_eq!(find("\\z", "xy\n"), Some(3..3));
        assert_eq!(find("^b", "a\nb"), None);
        assert_eq!(find("(?m)^b$", "a\nb\nc"), Some(2..3));
        assert_eq!(find("foo\\Kbar", "xfoobar"), Some(4..7));
        assert_eq!(find("[[:upper:]]", "abC"), Some(2..3));
        assert_eq!(find("[^]a-c]+", "]abcxyz"), Some(4..7));
        assert_eq!(find("a{2,3}", "aaaa"), Some(0..3));
        assert_eq!(find("a{,2}b", "aaab"), Some(1..4));
        assert_eq!(find("a{x}", "a{x}"), Some(0..4));
        assert_eq!(find("\\Qa.b\\E+", "a.bb"), Some(0..4));
        assert_eq!(find("(?x) a b # c\n c", "abc"), Some(0..3));
    }

    #[test]
    fn groups_and_assertions() {
        assert_eq!(find("(\\w+) \\1", "a foo foo"), Some(2..9));
        assert_eq!(find("(?<x>a)(?i)\\k<x>", "aA"), Some(0..2));
        assert_eq!(find("(?>a+)ab", "aaab"), None);
        assert_eq!(find("a++b", "aaab"), Some(0..4));
        assert_eq!(find("foo(?!bar)", "foobar foobaz"), Some(7..10));
        assert_eq!(find("(?<=\\d{2}|x)a", "1a22a"), Some(4..5));
        assert_eq!(find("(?<!x)a", "xaya"), Some(3..4));
        assert_eq!(find("(a*)*b", "aab"), Some(0..3));
        assert_eq!(find("(a|b)*c|(a|ab)*c", "xabc"), Some(1..4));
        assert_eq!(find("(\\()?x(?(1)\\)|!)", "x) (x) x!"), Some(3..6));
        assert_eq!(find("(?i:A)b", "ab aB"), Some(0..2));
        assert_eq!(find("(?|(a)|(b))\\1", "abb"), Some(1..3));
    }

    #[test]
    fn errors_have_the_words_of_pcre2() {
        for (pattern, error) in [
            ("(a", "missing closing parenthesis"),
            ("a)", "unmatched closing parenthesis"),
            ("[a", "missing terminating ] for character class"),
            ("*a", "quantifier does not follow a repeatable item"),
            ("a{2,1}", "numbers out of order in {} quantifier"),
            ("[z-a]", "range out of order in character class"),
            ("\\", "\\ at end of pattern"),
            ("(?<=a*)b", "length of lookbehind assertion is not limited"),
            ("(a)\\2", "reference to non-existent subpattern"),
            ("[[:foo:]]", "unknown POSIX class name"),
        ] {
            assert_eq!(
                Pattern::new(pattern.as_bytes(), false).unwrap_err(),
                error,
                "{pattern}"
            );
        }
    }

    #[test]
    fn gives_up_instead_of_taking_forever() {
        let p = Pattern::new(b"(a|aa)+$", false).unwrap();
        let mut s = vec![b'a'; 60];
        s.push(b'b');
        assert_eq!(p.find(&s), Err("match limit exceeded"));
    }
}
