use super::value::Repeated;
use super::{Kind, Map, Position, Value, check_string};
use crate::Errno;
use std::io::Read;
use std::sync::Arc;

use crate::utf8::utf8_encoded_valid_unichar;
const DEPTH_MAX: usize = 2048;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ParseFlags: u32 {
        /// Refuse anything but an object, or an array if that flag is set too.
        const MUST_BE_OBJECT = 1 << 1;
        /// Refuse anything but an array, or an object if that flag is set too.
        const MUST_BE_ARRAY = 1 << 2;
    }
}

/// `ENODATA` if there was no text at all, `ELNRNG` if it is nested too deeply, `EUCLEAN` for an
/// escape sequence that is no character, and mostly `EINVAL` otherwise. The position is that of
/// the token that did not fit, or for `EUCLEAN` the one after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub errno: Errno,
    pub line: u32,
    pub column: u32,
}

impl crate::log::ToErrno for ParseError {
    fn to_errno(&self) -> Errno {
        self.errno
    }
}

impl From<ParseError> for Errno {
    fn from(e: ParseError) -> Errno {
        e.errno
    }
}

enum Token {
    End,
    Colon,
    Comma,
    ObjectOpen,
    ObjectClose,
    ArrayOpen,
    ArrayClose,
    Scalar(Value),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenizerState {
    Value,
    ValuePost,
}

struct Tokenizer<'a> {
    rest: &'a [u8],
    state: TokenizerState,
    line: u32,
    column: u32,
    /// Where the last token was.
    token: (u32, u32),
}

type Result<T> = std::result::Result<T, Errno>;

impl<'a> Tokenizer<'a> {
    fn new(text: &'a [u8]) -> Self {
        // Upstream's text is a C string.
        let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
        Tokenizer {
            rest: &text[..end],
            state: TokenizerState::Value,
            line: 1,
            column: 1,
            token: (0, 0),
        }
    }

    fn advance(&mut self, n: usize) {
        let (taken, rest) = self.rest.split_at(n);
        for c in taken {
            match *c {
                b'\n' => {
                    self.line += 1;
                    self.column = 1;
                }
                // Continuation bytes belong to the character counted before them.
                0x80..=0xBF => {}
                _ => self.column += 1,
            }
        }
        self.rest = rest;
    }

    fn next(&mut self) -> Result<Token> {
        let n = self
            .rest
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
            .count();
        self.advance(n);
        self.token = (self.line, self.column);

        let Some(c) = self.rest.first() else {
            return Ok(Token::End);
        };

        let (token, state, n) = match (c, self.state) {
            (b'}', _) => (Token::ObjectClose, TokenizerState::ValuePost, 1),
            (b']', _) => (Token::ArrayClose, TokenizerState::ValuePost, 1),
            (b':', TokenizerState::ValuePost) => (Token::Colon, TokenizerState::Value, 1),
            (b',', TokenizerState::ValuePost) => (Token::Comma, TokenizerState::Value, 1),
            (_, TokenizerState::ValuePost) => return Err(Errno::EINVAL),
            (b'{', _) => (Token::ObjectOpen, TokenizerState::Value, 1),
            (b'[', _) => (Token::ArrayOpen, TokenizerState::Value, 1),
            _ => {
                let (value, n) = self.scalar()?;
                (Token::Scalar(value), TokenizerState::ValuePost, n)
            }
        };
        self.advance(n);
        self.state = state;
        Ok(token)
    }

    fn scalar(&self) -> Result<(Value, usize)> {
        let text = self.rest;
        for (word, value) in [
            ("true", Value::from(true)),
            ("false", Value::from(false)),
            ("null", Value::NULL),
        ] {
            if text.starts_with(word.as_bytes()) {
                return Ok((value, word.len()));
            }
        }
        match text[0] {
            b'"' => parse_string(text).map(|(s, n)| (Value::from(s), n)),
            b'-' | b'0'..=b'9' => parse_number(text),
            _ => Err(Errno::EINVAL),
        }
    }
}

fn unhex_ucs2(p: &[u8]) -> Result<u16> {
    let digits = p.get(..4).ok_or(Errno::EINVAL)?;
    if !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(Errno::EINVAL);
    }
    let x = digits.iter().fold(0u16, |x, c| {
        x << 4 | (*c as char).to_digit(16).unwrap_or_default() as u16
    });
    // Strings with NUL bytes in them are not supported.
    if x == 0 { Err(Errno::EINVAL) } else { Ok(x) }
}

/// The string at the start of `text` and how many bytes it took, quotes included.
fn parse_string(text: &[u8]) -> Result<(String, usize)> {
    let mut s = Vec::new();
    let mut i = 1;
    loop {
        match *text.get(i).ok_or(Errno::EINVAL)? {
            0..=0x1f | 0x7f => return Err(Errno::EINVAL),
            b'"' => break,
            b'\\' => {
                i += 1;
                let c = match *text.get(i).ok_or(Errno::EINVAL)? {
                    c @ (b'"' | b'\\' | b'/') => c,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'u' => {
                        let x = unhex_ucs2(&text[i + 1..])?;
                        i += 5;
                        let c = if (0xD800..0xDC00).contains(&x) {
                            if !text[i..].starts_with(b"\\u") {
                                return Err(Errno::EINVAL);
                            }
                            let y = unhex_ucs2(&text[i + 2..])?;
                            i += 6;
                            char::decode_utf16([x, y]).next()
                        } else {
                            char::decode_utf16([x]).next()
                        };
                        let c = c.and_then(|c| c.ok()).ok_or(Errno::EINVAL)?;
                        s.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                        continue;
                    }
                    _ => return Err(Errno::EINVAL),
                };
                s.push(c);
            }
            _ => {
                let n = utf8_encoded_valid_unichar(&text[i..])?;
                s.extend_from_slice(&text[i..i + n]);
                i += n;
                continue;
            }
        }
        i += 1;
    }
    let s = String::from_utf8(s).ok().ok_or(Errno::EINVAL)?;
    Ok((s, i + 1))
}

fn xexp10i(n: i32) -> f64 {
    const TABLE: [f64; 23] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
        1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
    ];
    let k = n.unsigned_abs().min(309) as usize;
    let r = (TABLE.len() - 1..k).fold(TABLE[k.min(TABLE.len() - 1)], |r, _| r * 10.0);
    if n < 0 { 1.0 / r } else { r }
}

/// Computes real numbers the way upstream does, which is not always the closest value there is:
/// the difference would show, as they are printed with 21 digits.
fn parse_number(text: &[u8]) -> Result<(Value, usize)> {
    let at = |i: usize| text.get(i).copied().unwrap_or_default();
    let digits = |i: &mut usize| -> Result<&[u8]> {
        let start = *i;
        while at(*i).is_ascii_digit() {
            *i += 1;
        }
        if *i == start {
            return Err(Errno::EINVAL);
        }
        Ok(&text[start..*i])
    };
    let accumulate = |d: &[u8]| {
        d.iter()
            .fold(0.0, |x: f64, c| 10.0 * x + f64::from(c - b'0'))
    };

    let mut i = 0;
    let negative = at(0) == b'-';
    if negative {
        i += 1;
    }

    let integral: &[u8] = if at(i) == b'0' {
        i += 1;
        b"0"
    } else {
        digits(&mut i)?
    };
    let magnitude = std::str::from_utf8(integral)
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    let whole: Option<Value> = if negative {
        magnitude
            .and_then(|u| 0i64.checked_sub_unsigned(u))
            .map(Value::from)
    } else {
        magnitude.map(Value::from)
    };

    let mut is_real = false;
    let mut y = 0.0;
    let mut shift = 1.0;
    if at(i) == b'.' {
        is_real = true;
        i += 1;
        let d = digits(&mut i)?;
        y = accumulate(d);
        shift = d.iter().fold(1.0, |s: f64, _| 10.0 * s);
    }

    let mut exponent = 0;
    if matches!(at(i), b'e' | b'E') {
        is_real = true;
        i += 1;
        let exponent_negative = at(i) == b'-';
        if matches!(at(i), b'-' | b'+') {
            i += 1;
        }
        let e = accumulate(digits(&mut i)?).min(f64::from(i32::MAX)) as i32;
        exponent = if exponent_negative { -e } else { e };
    }

    if !is_real && let Some(v) = whole {
        return Ok((v, i));
    }
    let sign = if negative { -1.0 } else { 1.0 };
    let d = sign * (accumulate(integral) + y / shift) * xexp10i(exponent);
    Ok((super::real(d), i))
}

enum Container {
    Array(Vec<Value>),
    Object {
        map: Map,
        repeated: Vec<Repeated>,
        key: String,
    },
}

/// The token expected next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    TopLevel,
    End,
    FirstKey,
    NextKey,
    Colon,
    Value,
    ObjectComma,
    FirstElement,
    NextElement,
    ArrayComma,
}

struct Level {
    container: Container,
    /// What comes after it.
    after: Expect,
    /// Where it began.
    token: (u32, u32),
}

struct Parser<'a> {
    source: Option<Arc<str>>,
    tokenizer: Tokenizer<'a>,
    stack: Vec<Level>,
    top: Option<Value>,
}

impl Parser<'_> {
    /// What is expected after a value where `expect` was, or an error if none may be there.
    fn after_value(expect: Expect) -> Result<Expect> {
        match expect {
            Expect::TopLevel => Ok(Expect::End),
            Expect::Value => Ok(Expect::ObjectComma),
            Expect::FirstElement | Expect::NextElement => Ok(Expect::ArrayComma),
            _ => Err(Errno::EINVAL),
        }
    }

    fn add(&mut self, value: Value, (line, column): (u32, u32)) {
        let value = value.at(Position {
            source: self.source.clone(),
            line,
            column,
        });
        match self.stack.last_mut().map(|l| &mut l.container) {
            None => self.top = Some(value),
            Some(Container::Array(a)) => a.push(value),
            Some(Container::Object { map, repeated, key }) => {
                let name = std::mem::take(key);
                // The first one counts, also in upstream's lookups.
                if map.contains_key(&name) {
                    repeated.push(Repeated {
                        before: map.len(),
                        name,
                        value,
                    });
                } else {
                    map.insert(name, value);
                }
            }
        }
    }

    fn run(&mut self, flags: ParseFlags, continue_end: bool) -> Result<()> {
        let restricted = flags.intersects(ParseFlags::MUST_BE_OBJECT | ParseFlags::MUST_BE_ARRAY);
        let mut expect = Expect::TopLevel;

        loop {
            if continue_end && expect == Expect::End {
                return Ok(());
            }
            let toplevel = self.stack.is_empty();

            match self.tokenizer.next()? {
                Token::End => {
                    return if expect == Expect::End {
                        Ok(())
                    } else {
                        Err(Errno::EINVAL)
                    };
                }
                Token::Colon if expect == Expect::Colon => expect = Expect::Value,
                Token::Comma if expect == Expect::ObjectComma => expect = Expect::NextKey,
                Token::Comma if expect == Expect::ArrayComma => expect = Expect::NextElement,
                Token::Colon | Token::Comma => return Err(Errno::EINVAL),

                t @ (Token::ObjectOpen | Token::ArrayOpen) => {
                    let after = Self::after_value(expect)?;
                    let is_object = matches!(t, Token::ObjectOpen);
                    let wanted = if is_object {
                        ParseFlags::MUST_BE_OBJECT
                    } else {
                        ParseFlags::MUST_BE_ARRAY
                    };
                    if toplevel && restricted && !flags.contains(wanted) {
                        return Err(Errno::EINVAL);
                    }
                    if self.stack.len() >= DEPTH_MAX {
                        return Err(Errno::ELNRNG);
                    }
                    let (container, first) = if is_object {
                        let container = Container::Object {
                            map: Map::new(),
                            repeated: Vec::new(),
                            key: String::new(),
                        };
                        (container, Expect::FirstKey)
                    } else {
                        (Container::Array(Vec::new()), Expect::FirstElement)
                    };
                    self.stack.push(Level {
                        container,
                        after,
                        token: self.tokenizer.token,
                    });
                    expect = first;
                }
                t @ (Token::ObjectClose | Token::ArrayClose) => {
                    let ok = match t {
                        Token::ObjectClose => {
                            matches!(expect, Expect::FirstKey | Expect::ObjectComma)
                        }
                        _ => matches!(expect, Expect::FirstElement | Expect::ArrayComma),
                    };
                    let (true, Some(level)) = (ok, self.stack.pop()) else {
                        return Err(Errno::EINVAL);
                    };
                    let value = match level.container {
                        Container::Array(a) => Kind::Array(a).into(),
                        Container::Object { map, repeated, .. } => {
                            Value::from(map).with_repeated(repeated)
                        }
                    };
                    self.add(value, level.token);
                    expect = level.after;
                }
                Token::Scalar(value) => {
                    if matches!(expect, Expect::FirstKey | Expect::NextKey) {
                        let container = self.stack.last_mut().map(|l| &mut l.container);
                        let (Kind::String(s), Some(Container::Object { key, .. })) =
                            (value.into_kind(), container)
                        else {
                            return Err(Errno::EINVAL);
                        };
                        check_string(&s)?;
                        *key = s;
                        expect = Expect::Colon;
                        continue;
                    }
                    let after = Self::after_value(expect)?;
                    if toplevel && restricted {
                        return Err(Errno::EINVAL);
                    }
                    if let Some(s) = value.as_str() {
                        check_string(s)?;
                    }
                    self.add(value, self.tokenizer.token);
                    expect = after;
                }
            }
        }
    }
}

/// Parses the value at the start of `text` and returns it with the text after it. With
/// `continue_end` that may be anything, otherwise only whitespace.
fn parse_internal<'a>(
    text: &'a [u8],
    source: Option<&str>,
    flags: ParseFlags,
    continue_end: bool,
) -> std::result::Result<(Value, &'a [u8]), ParseError> {
    let mut p = Parser {
        source: source.map(Arc::from),
        tokenizer: Tokenizer::new(text),
        stack: Vec::new(),
        top: None,
    };
    let r = p.run(flags, continue_end);
    let error = |errno| ParseError {
        errno,
        line: p.tokenizer.line,
        column: p.tokenizer.column,
    };
    r.map_err(error)?;
    let value = p.top.take().ok_or_else(|| error(Errno::EINVAL))?;
    Ok((value, p.tokenizer.rest))
}

fn parse_whole(
    text: &[u8],
    source: Option<&str>,
    flags: ParseFlags,
) -> std::result::Result<Value, ParseError> {
    if text.first().is_none_or(|c| *c == 0) {
        return Err(ParseError {
            errno: Errno::ENODATA,
            line: 0,
            column: 0,
        });
    }
    parse_internal(text, source, flags, false).map(|(v, _)| v)
}

pub fn parse(text: impl AsRef<[u8]>, flags: ParseFlags) -> std::result::Result<Value, ParseError> {
    parse_whole(text.as_ref(), None, flags)
}

/// `source` is what messages about the values call the text.
pub fn parse_with_source(
    text: impl AsRef<[u8]>,
    source: &str,
    flags: ParseFlags,
) -> std::result::Result<Value, ParseError> {
    parse_whole(text.as_ref(), Some(source), flags)
}

/// Parses one value and moves `text` to what follows it, for a text of several values.
pub fn parse_continue(
    text: &mut &[u8],
    flags: ParseFlags,
) -> std::result::Result<Value, ParseError> {
    let (value, rest) = parse_internal(text, None, flags, true)?;
    *text = rest;
    Ok(value)
}

/// `path` is what messages call the file.
pub fn parse_file(
    f: &mut impl Read,
    path: Option<&str>,
    flags: ParseFlags,
) -> std::result::Result<Value, ParseError> {
    let mut text = Vec::new();
    f.read_to_end(&mut text).map_err(|e| ParseError {
        errno: crate::errno::errno_of(&e),
        line: 0,
        column: 0,
    })?;
    // Upstream reads files as strings, and those may not have NUL bytes in the middle.
    if text.contains(&0) {
        return Err(ParseError {
            errno: Errno::EBADMSG,
            line: 0,
            column: 0,
        });
    }
    parse_whole(&text, path, flags)
}
