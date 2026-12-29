//! What a pattern consists of, and the parser. The grammar and the errors are those of PCRE2 10.49 with its default
//! options, without UTF mode.

use super::{E_NO_UNICODE, Error, Parse};

const E_BACKSLASH_AT_END: Error = "\\ at end of pattern";
const E_C_AT_END: Error = "\\c at end of pattern";
const E_C: Error = "\\c must be followed by a printable ASCII character";
const E_UNRECOGNIZED_ESCAPE: Error = "unrecognized character follows \\";
const E_QUANTIFIER_ORDER: Error = "numbers out of order in {} quantifier";
const E_QUANTIFIER_TOO_BIG: Error = "number too big in {} quantifier";
const E_UNTERMINATED_CLASS: Error = "missing terminating ] for character class";
const E_CLASS_ESCAPE: Error = "escape sequence is invalid in character class";
const E_CLASS_RANGE: Error = "range out of order in character class";
const E_CLASS_INVALID_RANGE: Error = "invalid range in character class";
const E_CLASS_N: Error = "\\N is not supported in a class";
const E_HYPHEN: Error = "invalid hyphen in option setting";
pub const E_KEEP_IN_LOOK: Error =
    "\\K is not allowed in lookarounds (but see PCRE2_EXTRA_ALLOW_LOOKAROUND_BSK)";
const E_NOTHING_TO_REPEAT: Error = "quantifier does not follow a repeatable item";
const E_UNRECOGNIZED_GROUP: Error = "unrecognized character after (? or (?-";
const E_POSIX_OUTSIDE_CLASS: Error = "POSIX named classes are supported only within a class";
const E_POSIX_COLLATING: Error = "POSIX collating elements are not supported";
const E_MISSING_PARENTHESIS: Error = "missing closing parenthesis";
pub const E_NO_SUCH_GROUP: Error = "reference to non-existent subpattern";
const E_UNTERMINATED_COMMENT: Error = "missing ) after (?# comment";
const E_TOO_DEEP: Error = "parentheses are too deeply nested";
const E_UNMATCHED_PARENTHESIS: Error = "unmatched closing parenthesis";
const E_CONDITION_PARENTHESIS: Error = "missing closing parenthesis for condition";
const E_RELATIVE_ZERO: Error = "a relative value of zero is not allowed";
const E_CONDITION: Error = "atomic assertion expected after (?( or (?(?C)";
const E_DIGIT: Error = "digit expected after (?+";
const E_POSIX_NAME: Error = "unknown POSIX class name";
const E_CODE_POINT: Error = "character code point value in \\x{} or \\o{} is too large";
const E_PERL_ESCAPE: Error = "PCRE2 does not support \\F, \\L, \\l, \\N{name}, \\U, or \\u";
const E_CALLOUT_NUMBER: Error = "number after (?C is greater than 255";
const E_CALLOUT_PARENTHESIS: Error = "closing parenthesis for (?C expected";
const E_AFTER_P: Error = "unrecognized character after (?P";
const E_NAME_SYNTAX: Error = "syntax error in subpattern name (missing terminator?)";
const E_NAME_TWICE: Error = "two named subpatterns have the same name (PCRE2_DUPNAMES not set)";
const E_NAME_DIGIT: Error = "subpattern name must start with a non-digit";
const E_PROPERTY_SYNTAX: Error = "malformed \\P or \\p sequence";
const E_PROPERTY: Error = "unknown property after \\P or \\p";
const E_NAME_LENGTH: Error = "subpattern name is too long (maximum 128 code units)";
const E_OCTAL: Error = "octal value is greater than \\377 in 8-bit non-UTF-8 mode";
const E_MISSING_O_BRACE: Error = "missing opening brace after \\o";
const E_G_SYNTAX: Error =
    "\\g is not followed by a braced, angle-bracketed, or quoted name/number or by a plain number";
const E_R_PARENTHESIS: Error =
    "(?R (recursive pattern call) must be followed by a closing parenthesis";
const E_VERB: Error = "(*VERB) not recognized or malformed";
pub const E_GROUP_TOO_BIG: Error = "subpattern number is too big";
const E_NAME_EXPECTED: Error = "subpattern name expected";
const E_NON_OCTAL: Error = "non-octal character in \\o{} (closing brace missing?)";
const E_NAMES_DIFFER: Error = "different names for subpatterns of the same number are not allowed";
const E_TOO_MANY_GROUPS: Error = "too many capturing groups (maximum 65535)";
const E_MARK: Error = "(*MARK) must have an argument";
const E_NON_HEX: Error = "non-hex character in \\x{} (closing brace missing?)";
const E_K_SYNTAX: Error = "\\k is not followed by a braced, angle-bracketed, or quoted name";
const E_VERB_NAME: Error = "name is too long in (*MARK), (*PRUNE), (*SKIP), or (*THEN)";
const E_DIGITS_MISSING: Error = "digits missing after \\x or in \\x{} or \\o{} or \\N{U+}";
const E_VERSION: Error = "syntax error or number too big in (?(VERSION condition";
const E_CALLOUT_END: Error = "missing terminating delimiter for callout with string argument";
const E_CALLOUT_DELIMITER: Error = "unrecognized string delimiter follows (?C";
const E_CODE_POINT_NAME: Error = "\\N{U+dddd} is supported only in Unicode (UTF) mode";
const E_ALPHA: Error = "(*alpha_assertion) not recognized";
const E_CLASS_DEPTH: Error = "extended character class nesting is too deep";
const E_CLASS_NO_LEFT: Error =
    "unexpected operator in extended character class (no preceding operand)";
const E_CLASS_NO_RIGHT: Error = "expected operand after operator in extended character class";
const E_CLASS_NO_OPERATOR: Error =
    "unexpected expression in extended character class (no preceding operator)";
const E_CLASS_EMPTY: Error = "empty expression in extended character class";
const E_CLASS_END: Error = "terminating ] with no following closing parenthesis in (?[...]";
const E_CLASS_CHARACTER: Error = "unexpected character in (?[...]) extended character class";
const E_LIST: Error = "expected capture group number or name";
const E_LIST_START: Error = "missing opening parenthesis";
const E_NUMBER_SYNTAX: Error = "syntax error in subpattern number (missing terminator?)";

const NEST_LIMIT: usize = 250;
const CLASS_NEST_LIMIT: usize = 15;
const REPEAT_MAX: u32 = 65535;
pub const GROUP_MAX: usize = 65535;
const VERSION: (usize, usize) = (10, 49);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Set([u64; 4]);

impl Set {
    pub const EMPTY: Self = Self([0; 4]);
    pub const FULL: Self = Self([u64::MAX; 4]);

    pub fn of(f: impl Fn(u8) -> bool) -> Self {
        let mut s = Self::EMPTY;
        (0..=255).filter(|c| f(*c)).for_each(|c| s.insert(c));
        s
    }

    pub fn insert(&mut self, c: u8) {
        self.0[usize::from(c >> 6)] |= 1 << (c & 63);
    }

    pub fn contains(&self, c: u8) -> bool {
        self.0[usize::from(c >> 6)] & 1 << (c & 63) != 0
    }

    pub fn union(&mut self, other: &Self) {
        self.0.iter_mut().zip(other.0).for_each(|(a, b)| *a |= b);
    }

    fn combined(&self, other: &Self, f: impl Fn(u64, u64) -> u64) -> Self {
        let mut s = *self;
        s.0.iter_mut().zip(other.0).for_each(|(a, b)| *a = f(*a, b));
        s
    }

    pub fn inverted(&self) -> Self {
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

pub fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | 0x09..=0x0d)
}

fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t')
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Newline {
    Cr,
    Lf,
    CrLf,
    /// `\n`, `\r`, `\v`, `\f`, 0x85 and `\r\n`
    Any,
    AnyCrLf,
    Nul,
}

impl Newline {
    /// How long the one at this position is, 0 if there is none.
    pub fn at(self, s: &[u8], at: usize) -> usize {
        let crlf = s[at..].starts_with(b"\r\n");
        match (self, s.get(at)) {
            (Self::CrLf | Self::Any | Self::AnyCrLf, _) if crlf => 2,
            (Self::Cr | Self::Any | Self::AnyCrLf, Some(b'\r'))
            | (Self::Lf | Self::Any | Self::AnyCrLf, Some(b'\n'))
            | (Self::Any, Some(0x0b | 0x0c | 0x85))
            | (Self::Nul, Some(0)) => 1,
            _ => 0,
        }
    }

    pub fn ends_at(self, s: &[u8], at: usize) -> bool {
        match self {
            Self::Lf => at > 0 && s[at - 1] == b'\n',
            Self::CrLf => s[..at].ends_with(b"\r\n"),
            _ => at > 0 && self.at(s, at - 1) > 0,
        }
    }

    /// The bytes that are no newline, `None` if one byte does not tell.
    pub fn others(self) -> Option<Set> {
        (self != Self::CrLf).then(|| Set::of(|c| self.at(&[c], 0) == 0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Assertion {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Greed {
    Greedy,
    Lazy,
    Possessive,
}

#[derive(Clone, Debug)]
pub enum Reference {
    Number(usize),
    Name(Vec<u8>),
}

#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub behind: bool,
    pub negative: bool,
    /// Whether going back into it is out of the question once it has matched.
    pub atomic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verb {
    Accept,
    Fail,
    Commit,
    Prune,
    Skip,
    /// To the mark of that name
    SkipTo(Vec<u8>),
    Then,
    Mark(Vec<u8>),
}

#[derive(Clone, Debug)]
pub enum Node {
    Empty,
    Byte(u8),
    Set(Set),
    /// `.` where a newline has two bytes
    NotNewline,
    /// `\X`
    Grapheme,
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    Capture(usize, Box<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greed: Greed,
    },
    Look(Look, Box<Node>),
    Atomic(Box<Node>),
    Assertion(Assertion),
    Backreference(Reference, bool),
    /// By whether a group matched, or by an assertion
    Condition(Box<Test>, Vec<Node>),
    /// `\K`
    Keep,
    /// The group as a subroutine, or for 0 the whole pattern. What it captures is lost, except for the groups in the list.
    Call(Reference, Vec<Reference>),
    /// Matches what is within the first of these groups that is set, without moving.
    Scan(Vec<Reference>, Box<Node>),
    Verb(Verb),
}

#[derive(Clone, Debug)]
pub enum Test {
    Group(Reference),
    /// `(?(R)`, `(?(R1)` or `(?(R&name)`
    Recursion(Option<Reference>),
    /// A name, but if there is no such group it means that of `(?(R1)`.
    GroupOrRecursion(Vec<u8>),
    Look(Look, Node),
    Version(bool),
    /// `(?(DEFINE)`
    Define,
}

#[derive(Clone, Copy, Default)]
struct Flags {
    caseless: bool,
    multiline: bool,
    dotall: bool,
    extended: bool,
    extended_more: bool,
    no_auto_capture: bool,
    ungreedy: bool,
    duplicate_names: bool,
}

/// What a pattern can say at its very beginning.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub newline: Newline,
    pub not_empty: bool,
    pub not_empty_at_start: bool,
    /// Whether to look for places where a match can start, which makes a difference for some verbs.
    pub optimize_start: bool,
    pub dotstar_anchor: bool,
    /// Whether `\R` is only `\r`, `\n` and `\r\n`.
    pub bsr_anycrlf: bool,
    pub limit_match: Option<u32>,
    pub limit_depth: Option<u32>,
    pub limit_heap: Option<u32>,
}

/// A pattern as it was written
pub struct Syntax {
    pub node: Node,
    pub options: Options,
    pub n_groups: usize,
    pub names: Vec<(Vec<u8>, usize)>,
    /// Whether two groups can have the same number, as there is a `(?|`.
    pub same_numbers: bool,
    pub has_verbs: bool,
    /// Whether the pattern has `\r` or `\n` as such.
    pub has_newline: bool,
}

pub struct Parser<'a> {
    p: &'a [u8],
    at: usize,
    depth: usize,
    /// So many groups were opened, except for those of other branches of `(?|`.
    n_groups: usize,
    max_group: usize,
    names: Vec<(Vec<u8>, usize)>,
    /// Between `\Q` and `\E`
    quoting: bool,
    options: Options,
    same_numbers: bool,
    has_verbs: bool,
    has_newline: bool,
    /// Comes before the item that was read last: together they are one, but a quantifier is only for the second.
    prefix: Option<Node>,
}

/// Whether a quantifier may follow
type Item = Option<(Node, bool)>;

impl<'a> Parser<'a> {
    pub fn parse(p: &'a [u8], caseless: bool) -> Parse<Syntax> {
        let mut parser = Self {
            p,
            at: 0,
            depth: 0,
            n_groups: 0,
            max_group: 0,
            names: Vec::new(),
            quoting: false,
            options: Options {
                newline: Newline::Lf,
                not_empty: false,
                not_empty_at_start: false,
                optimize_start: true,
                dotstar_anchor: true,
                bsr_anycrlf: false,
                limit_match: None,
                limit_depth: None,
                limit_heap: None,
            },
            same_numbers: false,
            has_verbs: false,
            has_newline: false,
            prefix: None,
        };
        parser.leading_options()?;
        let mut flags = Flags {
            caseless,
            ..Default::default()
        };
        // The pattern itself does not count as a level.
        let node = alternation(parser.branches(&mut flags, false)?);
        if parser.at < p.len() {
            return Err(E_UNMATCHED_PARENTHESIS);
        }
        Ok(Syntax {
            node,
            options: parser.options,
            n_groups: parser.max_group,
            names: parser.names,
            same_numbers: parser.same_numbers,
            has_verbs: parser.has_verbs,
            has_newline: parser.has_newline,
        })
    }

    fn leading_options(&mut self) -> Parse<()> {
        while self.p[self.at..].starts_with(b"(*") {
            let rest = &self.p[self.at + 2..];
            let n = rest
                .iter()
                .position(|c| !(c.is_ascii_uppercase() || *c == b'_'))
                .unwrap_or(rest.len());
            let (name, end) = rest.split_at(n);
            let o = &mut self.options;
            if let (
                b"LIMIT_HEAP" | b"LIMIT_MATCH" | b"LIMIT_DEPTH" | b"LIMIT_RECURSION",
                [b'=', ..],
            ) = (name, end)
            {
                self.at += 2 + n + 1;
                let begin = self.at;
                let mut value = 0u32;
                while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
                    if value > u32::MAX / 10 - 1 {
                        return Err(E_VERB);
                    }
                    value = value * 10 + u32::from(c - b'0');
                    self.at += 1;
                }
                if self.at == begin || !self.eat(b")") {
                    return Err(E_VERB);
                }
                let o = &mut self.options;
                *match name {
                    b"LIMIT_HEAP" => &mut o.limit_heap,
                    b"LIMIT_MATCH" => &mut o.limit_match,
                    _ => &mut o.limit_depth,
                } = Some(value);
                continue;
            }
            if end.first() != Some(&b')') {
                return Ok(());
            }
            match name {
                b"UTF" | b"UCP" => return Err(E_NO_UNICODE),
                b"NOTEMPTY" => o.not_empty = true,
                b"NOTEMPTY_ATSTART" => o.not_empty_at_start = true,
                b"NO_START_OPT" => o.optimize_start = false,
                b"NO_DOTSTAR_ANCHOR" => o.dotstar_anchor = false,
                // The first two are about speed, and the case of letters beyond ASCII never matters.
                b"NO_AUTO_POSSESS" | b"NO_JIT" | b"CASELESS_RESTRICT" => {}
                b"CR" => o.newline = Newline::Cr,
                b"LF" => o.newline = Newline::Lf,
                b"CRLF" => o.newline = Newline::CrLf,
                b"ANY" => o.newline = Newline::Any,
                b"ANYCRLF" => o.newline = Newline::AnyCrLf,
                b"NUL" => o.newline = Newline::Nul,
                b"BSR_ANYCRLF" => o.bsr_anycrlf = true,
                b"BSR_UNICODE" => o.bsr_anycrlf = false,
                _ => return Ok(()),
            }
            self.at += 2 + n + 1;
        }
        Ok(())
    }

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

    fn skip_blanks(&mut self) {
        while self.peek().is_some_and(is_blank) {
            self.at += 1;
        }
    }

    /// Skips what comes between an item and its quantifier: comments, an `\E` or an empty quotation.
    fn skip_nothing(&mut self, f: &Flags) -> Parse<()> {
        loop {
            if self.eat(b"\\E") || self.eat(b"\\Q\\E") {
                continue;
            }
            if self.eat(b"(?#") {
                let n = self.p[self.at..].iter().position(|c| *c == b')');
                self.at += n.ok_or(E_UNTERMINATED_COMMENT)? + 1;
                continue;
            }
            match self.peek() {
                Some(c) if f.extended && (is_space(c) || c == 0x85) => self.at += 1,
                Some(b'#') if f.extended => {
                    while self.at < self.p.len() {
                        match self.options.newline.at(self.p, self.at) {
                            0 => self.at += 1,
                            n => {
                                self.at += n;
                                break;
                            }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn alternatives(&mut self, f: &Flags, reset_groups: bool) -> Parse<Node> {
        self.depth += 1;
        if self.depth > NEST_LIMIT {
            return Err(E_TOO_DEEP);
        }
        let all = self.branches(&mut f.clone(), reset_groups)?;
        self.depth -= 1;
        Ok(alternation(all))
    }

    /// Everything up to the end or a closing parenthesis, which is left in place.
    fn branches(&mut self, f: &mut Flags, reset_groups: bool) -> Parse<Vec<Node>> {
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
                items.push(self.literal(c, f));
                if self.eat(b"\\E") {
                    self.quoting = false;
                    self.quantifier(&mut items, f)?;
                }
                continue;
            }
            self.skip_nothing(f)?;
            if self.eat(b"\\Q") {
                self.quoting = true;
                continue;
            }
            match self.peek() {
                None | Some(b'|' | b')') => break,
                Some(b'*' | b'+' | b'?') => return Err(E_NOTHING_TO_REPEAT),
                Some(b'{') if self.braces(false)?.is_some() => return Err(E_NOTHING_TO_REPEAT),
                _ => {}
            }
            if let Some((node, is_repeatable)) = self.atom(f)? {
                items.extend(self.prefix.take());
                items.push(node);
                if is_repeatable {
                    self.quantifier(&mut items, f)?;
                }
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
            while self.p.get(*at).copied().is_some_and(is_blank) {
                *at += 1;
            }
        };
        let number = |at: &mut usize| -> Option<u32> {
            let begin = *at;
            let mut n = 0u32;
            while let Some(c) = self.p.get(*at).filter(|c| c.is_ascii_digit()) {
                n = n.saturating_mul(10).saturating_add(u32::from(c - b'0'));
                *at += 1;
            }
            (*at > begin).then_some(n)
        };
        blanks(&mut at);
        let min = number(&mut at);
        blanks(&mut at);
        let comma = self.p.get(at) == Some(&b',');
        let mut max = min;
        if comma {
            at += 1;
            blanks(&mut at);
            max = number(&mut at);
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

    /// Applies a quantifier, if there is one, to the last item.
    fn quantifier(&mut self, items: &mut Vec<Node>, f: &Flags) -> Parse<()> {
        self.skip_nothing(f)?;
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
        self.skip_nothing(f)?;
        let greed = if self.eat(b"+") {
            Greed::Possessive
        } else if self.eat(b"?") != f.ungreedy {
            Greed::Lazy
        } else {
            Greed::Greedy
        };
        let Some(node) = items.pop() else {
            return Err(E_NOTHING_TO_REPEAT);
        };
        items.push(Node::Repeat {
            node: Box::new(node),
            min,
            max,
            greed,
        });
        Ok(())
    }

    fn literal(&mut self, c: u8, f: &Flags) -> Node {
        self.has_newline |= matches!(c, b'\r' | b'\n');
        if f.caseless && c.is_ascii_alphabetic() {
            let mut s = Set::EMPTY;
            s.insert(c);
            Node::Set(s.with_other_case())
        } else {
            Node::Byte(c)
        }
    }

    fn not_newline(&self) -> Node {
        self.options
            .newline
            .others()
            .map_or(Node::NotNewline, Node::Set)
    }

    /// `None` for what does not match anything by itself, such as `(?i)`.
    fn atom(&mut self, f: &mut Flags) -> Parse<Item> {
        let c = self.p[self.at];
        self.at += 1;
        Ok(Some(match c {
            b'^' if f.multiline => (Node::Assertion(Assertion::LineStart), false),
            b'^' => (Node::Assertion(Assertion::Start), false),
            b'$' if f.multiline => (Node::Assertion(Assertion::LineEnd), false),
            b'$' => (Node::Assertion(Assertion::End), false),
            b'.' if f.dotall => (Node::Set(Set::FULL), true),
            b'.' => (self.not_newline(), true),
            b'[' => (self.class(f)?, true),
            b'(' => return self.group(f),
            b'\\' => return self.escape(f).map(Some),
            c => (self.literal(c, f), true),
        }))
    }

    fn close(&mut self) -> Parse<()> {
        if self.eat(b")") {
            Ok(())
        } else {
            Err(E_MISSING_PARENTHESIS)
        }
    }

    /// The name of a group, with the byte that ends it. In braces there may be blanks around it.
    fn name(&mut self, end: Option<u8>) -> Parse<Vec<u8>> {
        if end == Some(b'}') {
            self.skip_blanks();
        }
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
        if end == Some(b'}') {
            self.skip_blanks();
        }
        if let Some(end) = end
            && !self.eat(&[end])
        {
            return Err(E_NAME_SYNTAX);
        }
        Ok(name)
    }

    /// The number of a group, which may be relative to this position with a sign. `None` if there is no number.
    fn number(&mut self) -> Parse<Option<usize>> {
        let begin = self.at;
        let sign = self.peek().filter(|c| matches!(c, b'+' | b'-'));
        if sign.is_some() {
            self.at += 1;
        }
        if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at = begin;
            return Ok(None);
        }
        let mut n = 0usize;
        while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
            n = n.saturating_mul(10).saturating_add(usize::from(c - b'0'));
            self.at += 1;
        }
        let max = if sign == Some(b'+') {
            GROUP_MAX - self.n_groups
        } else {
            GROUP_MAX
        };
        match sign {
            _ if n > max => Err(E_GROUP_TOO_BIG),
            None => Ok(Some(n)),
            Some(_) if n == 0 => Err(E_RELATIVE_ZERO),
            Some(b'+') => Ok(Some(self.n_groups + n)),
            Some(_) if n > self.n_groups => Err(E_NO_SUCH_GROUP),
            Some(_) => Ok(Some(self.n_groups + 1 - n)),
        }
    }

    /// `(1,+2,<name>)`
    fn list(&mut self) -> Parse<Vec<Reference>> {
        if self.peek() != Some(b'(') {
            return Err(E_LIST_START);
        }
        let mut all = Vec::new();
        loop {
            self.at += 1;
            all.push(match self.number()? {
                Some(0) => return Err(E_NO_SUCH_GROUP),
                Some(n) => Reference::Number(n),
                None if self.eat(b"<") => Reference::Name(self.name(Some(b'>'))?),
                None if self.eat(b"'") => Reference::Name(self.name(Some(b'\''))?),
                None => return Err(E_LIST),
            });
            match self.peek() {
                None => return Err(E_MISSING_PARENTHESIS),
                Some(b')') => break,
                Some(b',') => {}
                Some(_) => return Err(E_CONDITION_PARENTHESIS),
            }
        }
        self.at += 1;
        Ok(all)
    }

    fn capture(&mut self, name: Option<Vec<u8>>, f: &Flags) -> Parse<Node> {
        self.n_groups += 1;
        let n = self.n_groups;
        if n > GROUP_MAX {
            return Err(E_TOO_MANY_GROUPS);
        }
        self.max_group = self.max_group.max(n);
        if let Some(name) = name {
            let is_same = |(old, m): &&(Vec<u8>, usize)| *old == name || *m == n;
            match self.names.iter().find(is_same) {
                Some((old, m)) if *old == name && *m == n => {}
                Some((old, _)) if *old != name => return Err(E_NAMES_DIFFER),
                Some(_) if !f.duplicate_names => return Err(E_NAME_TWICE),
                _ => self.names.push((name, n)),
            }
        }
        let body = self.alternatives(f, false)?;
        self.close()?;
        Ok(Node::Capture(n, Box::new(body)))
    }

    fn look_body(&mut self, f: &Flags) -> Parse<Node> {
        let node = self.alternatives(f, false)?;
        self.close()?;
        Ok(node)
    }

    fn look(&mut self, f: &Flags, behind: bool, negative: bool, atomic: bool) -> Parse<Node> {
        let look = Look {
            behind,
            negative,
            atomic,
        };
        Ok(Node::Look(look, Box::new(self.look_body(f)?)))
    }

    /// A look around in one of the ways that begin with `(?`
    fn symbolic_look(&mut self, f: &Flags) -> Parse<Option<Node>> {
        const SYMBOLS: [(&[u8], bool, bool, bool); 6] = [
            (b"=", false, false, true),
            (b"!", false, true, true),
            (b"*", false, false, false),
            (b"<=", true, false, true),
            (b"<!", true, true, true),
            (b"<*", true, false, false),
        ];
        for (symbol, behind, negative, atomic) in SYMBOLS {
            if self.eat(symbol) {
                return self.look(f, behind, negative, atomic).map(Some);
            }
        }
        Ok(None)
    }

    fn group(&mut self, f: &mut Flags) -> Parse<Item> {
        let repeatable = |n: Node| Ok(Some((n, true)));
        if self.eat(b"*") {
            return match self.peek() {
                None | Some(b')') => Err(E_NOTHING_TO_REPEAT),
                Some(c) if c.is_ascii_lowercase() => repeatable(self.alphabetic_group(f, false)?),
                _ => self.verb().map(Some),
            };
        }
        if !self.eat(b"?") {
            if f.no_auto_capture {
                let body = self.alternatives(f, false)?;
                self.close()?;
                return repeatable(bracketed(body));
            }
            return repeatable(self.capture(None, f)?);
        }
        if let Some(look) = self.symbolic_look(f)? {
            return repeatable(look);
        }
        let node = if self.eat(b">") {
            let body = self.alternatives(f, false)?;
            self.close()?;
            Node::Atomic(Box::new(body))
        } else if self.eat(b"|") {
            self.same_numbers = true;
            let body = self.alternatives(f, true)?;
            self.close()?;
            bracketed(body)
        } else if self.eat(b"<") || self.eat(b"P<") {
            let name = self.name(Some(b'>'))?;
            self.capture(Some(name), f)?
        } else if self.eat(b"'") {
            let name = self.name(Some(b'\''))?;
            self.capture(Some(name), f)?
        } else if self.eat(b"P=") {
            Node::Backreference(Reference::Name(self.name(Some(b')'))?), f.caseless)
        } else if self.eat(b"P>") || self.eat(b"&") {
            let name = self.name(None)?;
            self.call(Reference::Name(name))?
        } else if self.eat(b"P") {
            return Err(match self.peek() {
                Some(_) => E_AFTER_P,
                None => E_MISSING_PARENTHESIS,
            });
        } else if self.eat(b"R") {
            if !matches!(self.peek(), Some(b')' | b'(')) {
                return Err(E_R_PARENTHESIS);
            }
            self.call(Reference::Number(0))?
        } else if self.peek() == Some(b'+') || self.digit_at(0) || self.is_minus_digit() {
            let Some(n) = self.number()? else {
                return Err(match self.peek_at(1) {
                    Some(_) => E_DIGIT,
                    None => E_MISSING_PARENTHESIS,
                });
            };
            self.call(Reference::Number(n))?
        } else if self.eat(b"C") {
            self.callout()?;
            return Ok(Some((Node::Empty, false)));
        } else if self.eat(b"(") {
            self.condition(f)?
        } else if self.eat(b"[") {
            Node::Set(self.extended_class(f)?)
        } else {
            return self.option_group(f);
        };
        repeatable(node)
    }

    fn digit_at(&self, n: usize) -> bool {
        self.peek_at(n).is_some_and(|c| c.is_ascii_digit())
    }

    fn is_minus_digit(&self) -> bool {
        self.peek() == Some(b'-') && self.digit_at(1)
    }

    fn call(&mut self, group: Reference) -> Parse<Node> {
        let keep = if self.peek() == Some(b'(') {
            self.list()?
        } else {
            Vec::new()
        };
        self.close()?;
        Ok(Node::Call(group, keep))
    }

    /// Nobody asked to be called, so these only have to be right.
    fn callout(&mut self) -> Parse<()> {
        let end = match self.peek() {
            None => return Err(E_MISSING_PARENTHESIS),
            Some(b')' | b'0'..=b'9') => {
                let mut n = 0;
                while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
                    n = n * 10 + u32::from(c - b'0');
                    if n > 255 {
                        return Err(E_CALLOUT_NUMBER);
                    }
                    self.at += 1;
                }
                None
            }
            Some(b'{') => Some(b'}'),
            Some(c @ (b'`' | b'\'' | b'"' | b'^' | b'%' | b'#' | b'$')) => Some(c),
            Some(_) => return Err(E_CALLOUT_DELIMITER),
        };
        if let Some(end) = end {
            self.at += 1;
            loop {
                match self.peek() {
                    None => return Err(E_CALLOUT_END),
                    // Two of them stand for one.
                    Some(c) if c == end && self.peek_at(1) == Some(end) => self.at += 2,
                    Some(c) => {
                        self.at += 1;
                        if c == end {
                            break;
                        }
                    }
                }
            }
        }
        if self.eat(b")") {
            Ok(())
        } else {
            Err(E_CALLOUT_PARENTHESIS)
        }
    }

    fn option_group(&mut self, f: &mut Flags) -> Parse<Item> {
        let mut new = *f;
        let mut on = true;
        let mut hyphen_allowed = true;
        let mut has_double_x = false;
        if self.eat(b"^") {
            new = Flags {
                ungreedy: f.ungreedy,
                duplicate_names: f.duplicate_names,
                ..Flags::default()
            };
            hyphen_allowed = false;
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
                    let body = self.alternatives(&new, false)?;
                    self.close()?;
                    return Ok(Some((bracketed(body), true)));
                }
                b'-' if !hyphen_allowed => return Err(E_HYPHEN),
                b'-' => {
                    on = false;
                    hyphen_allowed = false;
                }
                b'i' => new.caseless = on,
                b'm' => new.multiline = on,
                b's' => new.dotall = on,
                b'n' => new.no_auto_capture = on,
                b'x' => {
                    new.extended = on;
                    has_double_x |= self.eat(b"x");
                    new.extended_more = on && has_double_x;
                }
                b'U' => new.ungreedy = on,
                b'J' => new.duplicate_names = on,
                // Without effect, as ASCII is all there is.
                b'r' => {}
                b'a' => {
                    if self.peek().is_some_and(|c| b"DSWPT".contains(&c)) {
                        self.at += 1;
                    }
                }
                _ => return Err(E_UNRECOGNIZED_GROUP),
            }
        }
    }

    fn condition(&mut self, f: &Flags) -> Parse<Node> {
        let test = if self.at == self.p.len() {
            return Err(E_MISSING_PARENTHESIS);
        } else if matches!(self.peek(), Some(b'?' | b'*')) {
            self.condition_look(f)?
        } else if let Some(n) = self.number()? {
            if n == 0 {
                return Err(E_NO_SUCH_GROUP);
            }
            Test::Group(Reference::Number(n))
        } else if self.p[self.at..].starts_with(b"VERSION")
            && self.peek_at(7) != Some(b')')
            && self.p.len() - self.at >= 10
        {
            self.at += 7;
            self.version()?
        } else if self.eat(b"R&") {
            let name = self.name(None)?;
            if self.peek() != Some(b')') {
                return Err(E_NAME_SYNTAX);
            }
            Test::Recursion(Some(Reference::Name(name)))
        } else if self.eat(b"<") {
            Test::Group(Reference::Name(self.name(Some(b'>'))?))
        } else if self.eat(b"'") {
            Test::Group(Reference::Name(self.name(Some(b'\''))?))
        } else {
            let name = self.name(None)?;
            if self.peek() != Some(b')') {
                return Err(E_NAME_SYNTAX);
            }
            match &name[..] {
                b"DEFINE" => Test::Define,
                [b'R', digits @ ..] if digits.iter().all(u8::is_ascii_digit) => {
                    Test::GroupOrRecursion(name)
                }
                _ => Test::Group(Reference::Name(name)),
            }
        };
        if !matches!(test, Test::Look(..)) && !self.eat(b")") {
            return Err(E_CONDITION_PARENTHESIS);
        }
        self.depth += 1;
        if self.depth > NEST_LIMIT {
            return Err(E_TOO_DEEP);
        }
        let branches = self.branches(&mut f.clone(), false)?;
        self.depth -= 1;
        self.close()?;
        Ok(Node::Condition(Box::new(test), branches))
    }

    /// The parentheses of the assertion are those of the condition. There may be a callout before it.
    fn condition_look(&mut self, f: &Flags) -> Parse<Test> {
        self.at -= 1;
        self.skip_nothing(f)?;
        // PCRE2 wants to see three more bytes.
        let is_cut = |p: &Self| p.at < p.p.len() && p.at + 4 > p.p.len();
        if is_cut(self) {
            return Err(E_CONDITION);
        }
        if self.eat(b"(?C") {
            self.callout()?;
            self.skip_nothing(f)?;
        }
        if self.at == self.p.len() {
            return Err(E_MISSING_PARENTHESIS);
        }
        if is_cut(self) || !self.eat(b"(") {
            return Err(E_CONDITION);
        }
        let is_non_atomic = [&b"?*"[..], b"?<*"]
            .iter()
            .any(|s| self.p[self.at..].starts_with(s));
        let look = if is_non_atomic {
            None
        } else if self.eat(b"?") {
            self.symbolic_look(f)?
        } else if self.peek() == Some(b'*')
            && self.peek_at(1).is_some_and(|c| c.is_ascii_lowercase())
        {
            self.at += 1;
            Some(self.alphabetic_group(f, true)?)
        } else {
            None
        };
        match look {
            Some(Node::Look(look, body)) if look.atomic => Ok(Test::Look(look, *body)),
            _ => Err(E_CONDITION),
        }
    }

    fn version(&mut self) -> Parse<Test> {
        let or_later = self.eat(b">");
        if !self.eat(b"=") {
            return Err(E_VERSION);
        }
        let major = self.version_part()?;
        let minor = if self.eat(b".") {
            self.version_part()?
        } else {
            0
        };
        if self.peek() != Some(b')') {
            return Err(E_VERSION);
        }
        Ok(Test::Version(if or_later {
            VERSION >= (major, minor)
        } else {
            VERSION == (major, minor)
        }))
    }

    fn version_part(&mut self) -> Parse<usize> {
        let begin = self.at;
        let mut n = 0;
        while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
            n = n * 10 + usize::from(c - b'0');
            if n > 1000 {
                return Err(E_VERSION);
            }
            self.at += 1;
        }
        if self.at == begin {
            Err(E_VERSION)
        } else {
            Ok(n)
        }
    }

    /// The groups that begin with `(*` and a lower case letter
    fn alphabetic_group(&mut self, f: &Flags, is_condition: bool) -> Parse<Node> {
        let begin = self.at;
        while self.peek().is_some_and(is_word) {
            self.at += 1;
        }
        let name = &self.p[begin..self.at];
        match self.peek() {
            None => return Err(E_MISSING_PARENTHESIS),
            Some(b':') => self.at += 1,
            Some(_) => return Err(E_ALPHA),
        }
        let (behind, negative, atomic) = match name {
            b"pla" | b"positive_lookahead" => (false, false, true),
            b"nla" | b"negative_lookahead" => (false, true, true),
            b"plb" | b"positive_lookbehind" => (true, false, true),
            b"nlb" | b"negative_lookbehind" => (true, true, true),
            b"napla"
            | b"non_atomic_positive_lookahead"
            | b"naplb"
            | b"non_atomic_positive_lookbehind"
            | b"atomic"
            | b"sr"
            | b"script_run"
            | b"asr"
            | b"atomic_script_run"
            | b"scs"
            | b"scan_substring"
                if is_condition =>
            {
                return Err(E_CONDITION);
            }
            b"napla" | b"non_atomic_positive_lookahead" => (false, false, false),
            b"naplb" | b"non_atomic_positive_lookbehind" => (true, false, false),
            b"atomic" | b"asr" | b"atomic_script_run" => {
                let body = self.alternatives(f, false)?;
                self.close()?;
                return Ok(Node::Atomic(Box::new(body)));
            }
            // All bytes are Latin or belong to every script.
            b"sr" | b"script_run" => {
                let body = self.alternatives(f, false)?;
                self.close()?;
                return Ok(bracketed(body));
            }
            b"scs" | b"scan_substring" => {
                let groups = self.list()?;
                return Ok(Node::Scan(groups, Box::new(self.look_body(f)?)));
            }
            _ => return Err(E_ALPHA),
        };
        self.look(f, behind, negative, atomic)
    }

    /// Only `(*ACCEPT)` can have a quantifier.
    fn verb(&mut self) -> Parse<(Node, bool)> {
        self.has_verbs = true;
        let begin = self.at;
        while self.peek().is_some_and(is_word) {
            self.at += 1;
        }
        let name = &self.p[begin..self.at];
        if !matches!(self.peek(), Some(b':' | b')')) {
            return Err(E_VERB);
        }
        let verb = match name {
            b"" | b"MARK" => Verb::Mark(Vec::new()),
            b"ACCEPT" => Verb::Accept,
            b"F" | b"FAIL" => Verb::Fail,
            b"COMMIT" => Verb::Commit,
            b"PRUNE" => Verb::Prune,
            b"SKIP" => Verb::Skip,
            b"THEN" => Verb::Then,
            _ => return Err(E_VERB),
        };
        let rest = &self.p[self.at..];
        let n = rest.iter().position(|c| *c == b')').ok_or(E_VERB)?;
        self.at += n + 1;
        let argument = rest[..n].get(1..).unwrap_or_default().to_vec();
        if argument.len() > 255 {
            return Err(E_VERB_NAME);
        }
        let has_argument = !argument.is_empty();
        Ok(match verb {
            Verb::Mark(_) if !has_argument => return Err(E_MARK),
            Verb::Mark(_) => (Node::Verb(Verb::Mark(argument)), false),
            Verb::Skip if has_argument => (Node::Verb(Verb::SkipTo(argument)), false),
            // Only the names of marks can be skipped to, and these two have one.
            Verb::Accept | Verb::Fail if has_argument => {
                let is_accept = verb == Verb::Accept;
                self.prefix = Some(Node::Verb(Verb::Mark(argument)));
                (Node::Verb(verb), is_accept)
            }
            verb => {
                let is_accept = verb == Verb::Accept;
                (Node::Verb(verb), is_accept)
            }
        })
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
        self.at += 1;
        self.skip_blanks();
        if matches!(self.peek(), None | Some(b'}')) {
            return Err(E_DIGITS_MISSING);
        }
        let mut n = 0u32;
        while let Some(d) = self.peek().and_then(|c| char::from(c).to_digit(radix)) {
            n = n.saturating_mul(radix).saturating_add(d);
            self.at += 1;
        }
        self.skip_blanks();
        let value = u8::try_from(n).ok().ok_or(E_CODE_POINT)?;
        if self.eat(b"}") {
            Ok(value)
        } else {
            Err(error)
        }
    }

    fn hex_escape(&mut self) -> Parse<u8> {
        if self.peek() == Some(b'{') {
            return self.braced(16, E_NON_HEX);
        }
        let digit = |p: &Self| p.peek().and_then(|c| char::from(c).to_digit(16));
        let mut n = digit(self).ok_or(E_DIGITS_MISSING)?;
        self.at += 1;
        if let Some(d) = digit(self) {
            n = n * 16 + d;
            self.at += 1;
        }
        Ok(n as u8)
    }

    /// Escapes that stand for one byte, inside and outside of classes. The backslash and `c` are consumed.
    fn byte_escape(&mut self, c: u8) -> Parse<u8> {
        Ok(match c {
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
                    return Err(E_C);
                }
                x.to_ascii_uppercase() ^ 0x40
            }
            b'x' => self.hex_escape()?,
            b'o' if self.peek() == Some(b'{') => self.braced(8, E_NON_OCTAL)?,
            b'o' => return Err(E_MISSING_O_BRACE),
            b'0'..=b'7' => {
                self.at -= 1;
                u8::try_from(self.octal_digits(3)).ok().ok_or(E_OCTAL)?
            }
            b'8' | b'9' => c,
            b'F' | b'L' | b'l' | b'U' | b'u' => return Err(E_PERL_ESCAPE),
            c if !c.is_ascii_alphanumeric() => c,
            _ => return Err(E_UNRECOGNIZED_ESCAPE),
        })
    }

    fn property(&mut self, negate: bool, f: &Flags) -> Parse<Set> {
        let mut has_circumflex = false;
        let c = self.peek().ok_or(E_PROPERTY_SYNTAX)?;
        self.at += 1;
        let mut name = Vec::new();
        if c == b'{' {
            loop {
                let c = self.peek().ok_or(E_PROPERTY_SYNTAX)?;
                self.at += 1;
                match c {
                    b'}' => break,
                    b'_' | b'-' => {}
                    c if is_space(c) => {}
                    b'^' if name.is_empty() && !has_circumflex => has_circumflex = true,
                    b'&'..=b'z' if name.len() < 49 => name.push(c.to_ascii_lowercase()),
                    _ => return Err(E_PROPERTY_SYNTAX),
                }
            }
        } else if c.is_ascii_alphabetic() {
            name.push(c.to_ascii_lowercase());
        } else {
            return Err(E_PROPERTY_SYNTAX);
        }
        let s = super::property::find(&name, f.caseless).ok_or(E_PROPERTY)?;
        Ok(if negate == has_circumflex {
            s
        } else {
            s.inverted()
        })
    }

    /// After `\g` or `\k`
    fn reference(&mut self, is_g: bool, f: &Flags) -> Parse<Node> {
        let (end, is_call) = match self.peek() {
            Some(b'{') => (Some(b'}'), false),
            Some(b'<') => (Some(b'>'), is_g),
            Some(b'\'') => (Some(b'\''), is_g),
            _ if !is_g => return Err(E_K_SYNTAX),
            _ => (None, false),
        };
        self.at += usize::from(end.is_some());
        if is_g {
            if end == Some(b'}') {
                self.skip_blanks();
            }
            if let Some(n) = self.number()? {
                if end == Some(b'}') {
                    self.skip_blanks();
                }
                if end.is_some_and(|end| !self.eat(&[end])) {
                    return Err(E_NUMBER_SYNTAX);
                }
                return match n {
                    n if is_call => Ok(Node::Call(Reference::Number(n), Vec::new())),
                    0 => Err(E_NO_SUCH_GROUP),
                    n => Ok(Node::Backreference(Reference::Number(n), f.caseless)),
                };
            }
            if end.is_none() {
                return Err(E_G_SYNTAX);
            }
        }
        let name = Reference::Name(self.name(end)?);
        Ok(if is_call {
            Node::Call(name, Vec::new())
        } else {
            Node::Backreference(name, f.caseless)
        })
    }

    fn escape(&mut self, f: &Flags) -> Parse<(Node, bool)> {
        let c = self.peek().ok_or(E_BACKSLASH_AT_END)?;
        self.at += 1;
        if let Some(s) = class_escape(c) {
            return Ok((Node::Set(s), true));
        }
        let assertion = match c {
            b'A' | b'G' => Some(Assertion::Start),
            b'Z' => Some(Assertion::End),
            b'z' => Some(Assertion::VeryEnd),
            b'b' => Some(Assertion::WordBoundary),
            b'B' => Some(Assertion::NoWordBoundary),
            _ => None,
        };
        if let Some(a) = assertion {
            return Ok((Node::Assertion(a), false));
        }
        let node = match c {
            b'K' => return Ok((Node::Keep, false)),
            b'C' => Node::Set(Set::FULL),
            b'N' => {
                self.check_named_character()?;
                self.not_newline()
            }
            b'R' => Node::Atomic(Box::new(Node::Alt(vec![
                Node::Cat(vec![Node::Byte(b'\r'), Node::Byte(b'\n')]),
                Node::Set(if self.options.bsr_anycrlf {
                    Set::of(|c| matches!(c, b'\r' | b'\n'))
                } else {
                    Set::of(|c| matches!(c, 0x0a..=0x0d | 0x85))
                }),
            ]))),
            b'X' => Node::Grapheme,
            b'p' => Node::Set(self.property(false, f)?),
            b'P' => Node::Set(self.property(true, f)?),
            b'g' => self.reference(true, f)?,
            b'k' => self.reference(false, f)?,
            b'1'..=b'9' => {
                let start = self.at;
                self.at -= 1;
                let mut n = 0usize;
                while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
                    n = n.saturating_mul(10).saturating_add(usize::from(c - b'0'));
                    self.at += 1;
                }
                if n < 10 || c >= b'8' || n <= self.n_groups {
                    if n > GROUP_MAX {
                        return Err(E_GROUP_TOO_BIG);
                    }
                    Node::Backreference(Reference::Number(n), f.caseless)
                } else {
                    self.at = start;
                    let c = self.byte_escape(c)?;
                    self.literal(c, f)
                }
            }
            _ => {
                let c = self.byte_escape(c)?;
                self.literal(c, f)
            }
        };
        Ok((node, true))
    }

    /// `\N{` may only be followed by a quantifier.
    fn check_named_character(&mut self) -> Parse<()> {
        if self.peek() != Some(b'{') {
            return Ok(());
        }
        let start = self.at;
        self.at += 1;
        self.skip_blanks();
        let is_code_point = self.eat(b"U+");
        self.at = start;
        if is_code_point {
            Err(E_CODE_POINT_NAME)
        } else if self.braces(false)?.is_none() {
            Err(E_PERL_ESCAPE)
        } else {
            Ok(())
        }
    }

    /// `[:name:]` at the position of the bracket, `None` if that is not what is there. The second value is an error that
    /// is only one if others do not come first.
    fn posix_class(&mut self, f: &Flags) -> Option<Parse<Set>> {
        let rest = &self.p[self.at..];
        let kind @ (b':' | b'.' | b'=') = rest.get(1).copied()? else {
            return None;
        };
        // The terminator must come before a closing bracket.
        let mut end = 2;
        loop {
            match rest.get(end)? {
                b'\\' if matches!(rest.get(end + 1), Some(b']' | b'\\')) => end += 1,
                b'[' if rest.get(end + 1) == Some(&kind) => return None,
                b']' => return None,
                c if *c == kind && rest.get(end + 1) == Some(&b']') => break,
                _ => {}
            }
            end += 1;
        }
        self.at += end + 2;
        if kind != b':' {
            return Some(Err(E_POSIX_COLLATING));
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
            b"blank" => Set::of(is_blank),
            b"cntrl" => Set::of(|c| c.is_ascii_control()),
            b"digit" => Set::of(|c| c.is_ascii_digit()),
            b"graph" => Set::of(|c| c.is_ascii_graphic()),
            b"print" => Set::of(|c| c.is_ascii_graphic() || c == b' '),
            b"punct" => Set::of(|c| c.is_ascii_punctuation()),
            b"space" => Set::of(is_space),
            b"word" => Set::of(is_word),
            b"xdigit" => Set::of(|c| c.is_ascii_hexdigit()),
            _ => return Some(Err(E_POSIX_NAME)),
        };
        Some(Ok(if negate { s.inverted() } else { s }))
    }

    /// The bracket is consumed.
    fn class(&mut self, f: &Flags) -> Parse<Node> {
        // Borrowed from another library, for the start and the end of a word
        for (name, behind) in [(&b"[:<:]]"[..], false), (b"[:>:]]", true)] {
            if self.eat(name) {
                let look = Look {
                    behind,
                    negative: false,
                    atomic: true,
                };
                let word = Box::new(Node::Set(Set::of(is_word)));
                self.prefix = Some(Node::Assertion(Assertion::WordBoundary));
                return Ok(Node::Look(look, word));
            }
        }
        self.at -= 1;
        match self.posix_class(f) {
            Some(Err(e)) if e == E_POSIX_COLLATING => return Err(e),
            Some(_) => return Err(E_POSIX_OUTSIDE_CLASS),
            None => self.at += 1,
        }
        self.class_contents(f).map(Node::Set)
    }

    /// A set by an escape sequence in a class, or a byte
    fn escape_in_class(&mut self, f: &Flags) -> Parse<std::result::Result<u8, Set>> {
        let c = self.peek().ok_or(E_BACKSLASH_AT_END)?;
        self.at += 1;
        if let Some(s) = class_escape(c) {
            return Ok(Err(s));
        }
        Ok(match c {
            b'b' => Ok(0x08),
            b'g' | b'k' => Ok(c),
            b'p' => Err(self.property(false, f)?),
            b'P' => Err(self.property(true, f)?),
            b'N' if self.peek() == Some(b'{') => {
                self.at += 1;
                self.skip_blanks();
                return Err(if self.eat(b"U+") {
                    E_CODE_POINT_NAME
                } else {
                    E_PERL_ESCAPE
                });
            }
            b'N' => return Err(E_CLASS_N),
            b'A' | b'B' | b'C' | b'G' | b'K' | b'R' | b'X' | b'Z' | b'z' => {
                return Err(E_CLASS_ESCAPE);
            }
            c => Ok(self.byte_escape(c)?),
        })
    }

    /// Up to the closing bracket. The opening one is consumed.
    fn class_contents(&mut self, f: &Flags) -> Parse<Set> {
        enum Range {
            No,
            /// After a byte that a range can start with
            Possible(u8),
            Started(u8),
            /// After a set, whose hyphen must be the last thing
            Forbidden,
            ForbiddenStarted,
        }
        let mut negate = false;
        let is_ignored = |c: u8| f.extended_more && is_blank(c);
        loop {
            if self.eat(b"\\E") || self.eat(b"\\Q\\E") {
                continue;
            }
            match self.peek() {
                Some(c) if is_ignored(c) => {}
                Some(b'^') if !negate => negate = true,
                _ => break,
            }
            self.at += 1;
        }
        // Bytes have another case, sets do not.
        let mut bytes = Set::EMPTY;
        let mut set = Set::EMPTY;
        let mut range = Range::No;
        let mut quoting = false;
        if self.eat(b"]") {
            bytes.insert(b']');
            range = Range::Possible(b']');
        }
        loop {
            let c = self.peek().ok_or(E_UNTERMINATED_CLASS)?;
            let item = if quoting {
                if self.eat(b"\\E") {
                    quoting = false;
                    continue;
                }
                self.at += 1;
                Ok(c)
            } else if is_ignored(c) {
                self.at += 1;
                continue;
            } else if let Some(s) = (c == b'[').then(|| self.posix_class(f)).flatten() {
                if matches!(range, Range::Started(_) | Range::ForbiddenStarted) {
                    return Err(E_CLASS_INVALID_RANGE);
                }
                Err(s?)
            } else if c == b']' {
                self.at += 1;
                if let Range::Started(_) = range {
                    bytes.insert(b'-');
                }
                break;
            } else if c == b'\\' {
                self.at += 1;
                match self.peek() {
                    Some(b'Q') => quoting = true,
                    Some(b'E') => {}
                    _ => {
                        let item = self.escape_in_class(f)?;
                        range =
                            match self.class_item(item, &mut bytes, &mut set, range_of(&range))? {
                                Some(c) => Range::Possible(c),
                                None if item.is_err() => Range::Forbidden,
                                None => Range::No,
                            };
                        continue;
                    }
                }
                self.at += 1;
                continue;
            } else {
                self.at += 1;
                match range {
                    Range::Possible(from) if c == b'-' => {
                        range = Range::Started(from);
                        continue;
                    }
                    Range::Forbidden if c == b'-' => {
                        bytes.insert(b'-');
                        range = Range::ForbiddenStarted;
                        continue;
                    }
                    _ => Ok(c),
                }
            };
            range = match self.class_item(item, &mut bytes, &mut set, range_of(&range))? {
                Some(c) => Range::Possible(c),
                None if item.is_err() => Range::Forbidden,
                None => Range::No,
            };
        }
        if f.caseless {
            bytes = bytes.with_other_case();
        }
        set.union(&bytes);
        return Ok(if negate { set.inverted() } else { set });

        /// Whether a range has started, and with which byte: `Err` if none may.
        fn range_of(r: &Range) -> std::result::Result<Option<u8>, ()> {
            match r {
                Range::Started(from) => Ok(Some(*from)),
                Range::ForbiddenStarted => Err(()),
                _ => Ok(None),
            }
        }
    }

    /// Adds a byte, a range that ends with it, or a set. Returns the byte if a range can start with it.
    fn class_item(
        &mut self,
        item: std::result::Result<u8, Set>,
        bytes: &mut Set,
        set: &mut Set,
        range: std::result::Result<Option<u8>, ()>,
    ) -> Parse<Option<u8>> {
        let range = range.ok().ok_or(E_CLASS_INVALID_RANGE)?;
        match (item, range) {
            (Err(_), Some(_)) => Err(E_CLASS_INVALID_RANGE),
            (Err(s), None) => {
                set.union(&s);
                Ok(None)
            }
            (Ok(c), Some(from)) if c < from => Err(E_CLASS_RANGE),
            (Ok(c), Some(from)) => {
                self.has_newline |= matches!(c, b'\r' | b'\n');
                (from..=c).for_each(|c| bytes.insert(c));
                Ok(None)
            }
            (Ok(c), None) => {
                self.has_newline |= matches!(c, b'\r' | b'\n');
                bytes.insert(c);
                Ok(Some(c))
            }
        }
    }

    /// `(?[...])`, whose operands are classes, escapes and named classes. The first bracket is consumed.
    fn extended_class(&mut self, f: &Flags) -> Parse<Set> {
        let f = Flags {
            extended_more: true,
            ..*f
        };
        let s = self.set_expression(&f, b']', 0)?;
        if self.eat(b")") {
            Ok(s)
        } else {
            Err(E_CLASS_END)
        }
    }

    fn set_expression(&mut self, f: &Flags, end: u8, depth: usize) -> Parse<Set> {
        if depth >= CLASS_NEST_LIMIT {
            return Err(E_CLASS_DEPTH);
        }
        // What `&` binds is one operand for the others.
        let mut sum: Option<(Set, u8)> = None;
        let mut product: Option<Set> = None;
        let mut operator = None;
        let mut negate = false;
        let apply = |sum: Option<(Set, u8)>, right: Set| match sum {
            None => right,
            Some((left, b'-')) => left.combined(&right, |a, b| a & !b),
            Some((left, b'^')) => left.combined(&right, |a, b| a ^ b),
            Some((left, _)) => left.combined(&right, |a, b| a | b),
        };
        loop {
            let Some(c) = self.peek() else {
                return Err(E_UNTERMINATED_CLASS);
            };
            self.at += 1;
            let is_operand = operator.is_none() && !negate && product.is_some();
            let operand = match c {
                c if is_blank(c) => continue,
                b')' | b']' if c != end => {
                    return Err(if c == b')' {
                        E_UNMATCHED_PARENTHESIS
                    } else {
                        E_MISSING_PARENTHESIS
                    });
                }
                b')' | b']' => {
                    return match product {
                        Some(p) if is_operand => Ok(apply(sum, p)),
                        None if operator.is_none() && !negate => Err(E_CLASS_EMPTY),
                        _ => Err(E_CLASS_NO_RIGHT),
                    };
                }
                b'+' | b'|' | b'-' | b'&' | b'^' => {
                    let Some(p) = product.filter(|_| is_operand) else {
                        return Err(E_CLASS_NO_LEFT);
                    };
                    if c != b'&' {
                        sum = Some((apply(sum, p), c));
                        product = None;
                    }
                    operator = Some(c);
                    continue;
                }
                b'!' if is_operand => return Err(E_CLASS_NO_OPERATOR),
                b'!' => {
                    negate = !negate;
                    continue;
                }
                b'\\' if self.eat(b"E") || self.eat(b"Q\\E") => continue,
                b'\\' if self.peek() == Some(b'Q') => return Err(E_CLASS_CHARACTER),
                b'\\' => match self.escape_in_class(f)? {
                    Err(s) => s,
                    Ok(c) => {
                        let mut s = Set::EMPTY;
                        s.insert(c);
                        if f.caseless { s.with_other_case() } else { s }
                    }
                },
                b'(' if self.peek().is_none() => return Err(E_MISSING_PARENTHESIS),
                b'(' if !is_operand => self.set_expression(f, b')', depth + 1)?,
                b'[' => {
                    self.at -= 1;
                    match self.posix_class(f) {
                        Some(_) if is_operand => return Err(E_CLASS_NO_OPERATOR),
                        Some(s) => s?,
                        None if is_operand => return Err(E_CLASS_NO_OPERATOR),
                        None if depth + 1 >= CLASS_NEST_LIMIT => return Err(E_CLASS_DEPTH),
                        None => {
                            self.at += 1;
                            self.class_contents(f)?
                        }
                    }
                }
                b'(' => return Err(E_CLASS_NO_OPERATOR),
                _ => return Err(E_CLASS_CHARACTER),
            };
            if is_operand {
                return Err(E_CLASS_NO_OPERATOR);
            }
            let operand = if std::mem::take(&mut negate) {
                operand.inverted()
            } else {
                operand
            };
            product = Some(match product {
                Some(p) => p.combined(&operand, |a, b| a & b),
                None => operand,
            });
            operator = None;
        }
    }
}

/// In brackets a lookaround is not the same if it is repeated, and a verb does not concern what comes after them.
fn bracketed(body: Node) -> Node {
    match body {
        Node::Look(..) | Node::Scan(..) | Node::Verb(_) => Node::Cat(vec![body]),
        body => body,
    }
}

fn alternation(mut branches: Vec<Node>) -> Node {
    if branches.len() > 1 {
        return Node::Alt(branches);
    }
    branches.remove(0)
}
