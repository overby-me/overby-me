use super::{Map, Value, check_string};
use sd_basic::Errno;
use sd_basic::utf8::utf8_encoded_valid_unichar;
use std::io::Read;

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

impl From<ParseError> for Errno {
    fn from(e: ParseError) -> Errno {
        e.errno
    }
}

#[derive(Clone, Debug)]
pub struct Parsed {
    pub value: Value,
    /// Where an object had a key twice: the path of keys to the object, and the key itself.
    /// `value` has the first of the two, which is also what a lookup finds in upstream's objects.
    pub duplicate: Option<Vec<String>>,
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
            ("true", Value::Bool(true)),
            ("false", Value::Bool(false)),
            ("null", Value::Null),
        ] {
            if text.starts_with(word.as_bytes()) {
                return Ok((value, word.len()));
            }
        }
        match text[0] {
            b'"' => parse_string(text).map(|(s, n)| (Value::String(s), n)),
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
    Object(Map<String, Value>, Option<String>),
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

struct Parser<'a> {
    tokenizer: Tokenizer<'a>,
    stack: Vec<(Container, Expect)>,
    top: Option<Value>,
    duplicate: Option<Vec<String>>,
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

    fn add(&mut self, value: Value) {
        let path = |stack: &[(Container, Expect)]| -> Vec<String> {
            stack
                .iter()
                .filter_map(|(c, _)| match c {
                    Container::Object(_, key) => key.clone(),
                    Container::Array(_) => None,
                })
                .collect()
        };
        match self.stack.last_mut() {
            None => self.top = Some(value),
            Some((Container::Array(a), _)) => a.push(value),
            Some((Container::Object(m, key), _)) => {
                let k = key.clone().unwrap_or_default();
                if m.contains_key(&k) {
                    if self.duplicate.is_none() {
                        self.duplicate = Some(path(&self.stack));
                    }
                } else {
                    m.insert(k, value);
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
                        (Container::Object(Map::new(), None), Expect::FirstKey)
                    } else {
                        (Container::Array(Vec::new()), Expect::FirstElement)
                    };
                    self.stack.push((container, after));
                    expect = first;
                }
                t @ (Token::ObjectClose | Token::ArrayClose) => {
                    let ok = match t {
                        Token::ObjectClose => {
                            matches!(expect, Expect::FirstKey | Expect::ObjectComma)
                        }
                        _ => matches!(expect, Expect::FirstElement | Expect::ArrayComma),
                    };
                    let (true, Some((container, after))) = (ok, self.stack.pop()) else {
                        return Err(Errno::EINVAL);
                    };
                    self.add(match container {
                        Container::Array(a) => Value::Array(a),
                        Container::Object(m, _) => Value::Object(m),
                    });
                    expect = after;
                }
                Token::Scalar(value) => {
                    if matches!(expect, Expect::FirstKey | Expect::NextKey) {
                        let (Value::String(s), Some((Container::Object(_, key), _))) =
                            (value, self.stack.last_mut())
                        else {
                            return Err(Errno::EINVAL);
                        };
                        check_string(&s)?;
                        *key = Some(s);
                        expect = Expect::Colon;
                        continue;
                    }
                    let after = Self::after_value(expect)?;
                    if toplevel && restricted {
                        return Err(Errno::EINVAL);
                    }
                    if let Value::String(s) = &value {
                        check_string(s)?;
                    }
                    self.add(value);
                    expect = after;
                }
            }
        }
    }
}

/// Parses the value at the start of `text` and returns it with the text after it. With
/// `continue_end` that may be anything, otherwise only whitespace.
fn parse_internal(
    text: &[u8],
    flags: ParseFlags,
    continue_end: bool,
) -> std::result::Result<(Parsed, &[u8]), ParseError> {
    let mut p = Parser {
        tokenizer: Tokenizer::new(text),
        stack: Vec::new(),
        top: None,
        duplicate: None,
    };
    let r = p.run(flags, continue_end);
    let error = |errno| ParseError {
        errno,
        line: p.tokenizer.line,
        column: p.tokenizer.column,
    };
    r.map_err(error)?;
    let value = p.top.take().ok_or_else(|| error(Errno::EINVAL))?;
    Ok((
        Parsed {
            value,
            duplicate: p.duplicate,
        },
        p.tokenizer.rest,
    ))
}

pub fn parse_full(
    text: impl AsRef<[u8]>,
    flags: ParseFlags,
) -> std::result::Result<Parsed, ParseError> {
    let text = text.as_ref();
    if text.first().is_none_or(|c| *c == 0) {
        return Err(ParseError {
            errno: Errno::ENODATA,
            line: 0,
            column: 0,
        });
    }
    parse_internal(text, flags, false).map(|(p, _)| p)
}

pub fn parse(text: impl AsRef<[u8]>, flags: ParseFlags) -> std::result::Result<Value, ParseError> {
    parse_full(text, flags).map(|p| p.value)
}

/// Parses one value and moves `text` to what follows it, for a text of several values.
pub fn parse_continue(
    text: &mut &[u8],
    flags: ParseFlags,
) -> std::result::Result<Value, ParseError> {
    let (parsed, rest) = parse_internal(text, flags, true)?;
    *text = rest;
    Ok(parsed.value)
}

pub fn parse_file(f: &mut impl Read, flags: ParseFlags) -> std::result::Result<Value, ParseError> {
    let mut text = Vec::new();
    f.read_to_end(&mut text).map_err(|e| ParseError {
        errno: sd_basic::errno::errno_of(&e),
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
    parse(text, flags)
}
