//! `src/xkbcomp/scanner.c` of libxkbcommon

use crate::ast::Name;
use crate::scanner::{Scanner, decimal, hexadecimal, is_space};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyword {
    Action,
    Alias,
    AlphanumericKeys,
    AlternateGroup,
    Alternate,
    Augment,
    Default,
    FunctionKeys,
    Group,
    Hidden,
    Include,
    Indicator,
    Interpret,
    KeypadKeys,
    Key,
    Keys,
    Logo,
    ModifierKeys,
    ModifierMap,
    Outline,
    Overlay,
    Override,
    Partial,
    Replace,
    Row,
    Section,
    Shape,
    Solid,
    Text,
    Type,
    VirtualModifiers,
    Virtual,
    XkbCompatibility,
    XkbGeometry,
    XkbKeycodes,
    XkbKeymap,
    XkbLayout,
    XkbSemantics,
    XkbSymbols,
    XkbTypes,
}

/// The first name of each is the one for messages.
const KEYWORDS: [(&str, Keyword); 45] = [
    ("action", Keyword::Action),
    ("alias", Keyword::Alias),
    ("alphanumeric_keys", Keyword::AlphanumericKeys),
    ("alternate_group", Keyword::AlternateGroup),
    ("alternate", Keyword::Alternate),
    ("augment", Keyword::Augment),
    ("default", Keyword::Default),
    ("function_keys", Keyword::FunctionKeys),
    ("group", Keyword::Group),
    ("hidden", Keyword::Hidden),
    ("include", Keyword::Include),
    ("indicator", Keyword::Indicator),
    ("interpret", Keyword::Interpret),
    ("keypad_keys", Keyword::KeypadKeys),
    ("key", Keyword::Key),
    ("keys", Keyword::Keys),
    ("logo", Keyword::Logo),
    ("modifier_keys", Keyword::ModifierKeys),
    ("modifier_map", Keyword::ModifierMap),
    ("mod_map", Keyword::ModifierMap),
    ("modmap", Keyword::ModifierMap),
    ("outline", Keyword::Outline),
    ("overlay", Keyword::Overlay),
    ("override", Keyword::Override),
    ("partial", Keyword::Partial),
    ("replace", Keyword::Replace),
    ("row", Keyword::Row),
    ("section", Keyword::Section),
    ("shape", Keyword::Shape),
    ("solid", Keyword::Solid),
    ("text", Keyword::Text),
    ("type", Keyword::Type),
    ("virtual_modifiers", Keyword::VirtualModifiers),
    ("virtual", Keyword::Virtual),
    ("xkb_compatibility", Keyword::XkbCompatibility),
    ("xkb_compatibility_map", Keyword::XkbCompatibility),
    ("xkb_compat_map", Keyword::XkbCompatibility),
    ("xkb_compat", Keyword::XkbCompatibility),
    ("xkb_geometry", Keyword::XkbGeometry),
    ("xkb_keycodes", Keyword::XkbKeycodes),
    ("xkb_keymap", Keyword::XkbKeymap),
    ("xkb_layout", Keyword::XkbLayout),
    ("xkb_semantics", Keyword::XkbSemantics),
    ("xkb_symbols", Keyword::XkbSymbols),
    ("xkb_types", Keyword::XkbTypes),
];

impl Keyword {
    pub fn name(self) -> &'static str {
        KEYWORDS
            .iter()
            .find(|(_, keyword)| *keyword == self)
            .map_or("", |(name, _)| name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    EndOfFile,
    /// There was a message already.
    Error,
    Keyword(Keyword),
    /// `;{}=[]().,+-*/!~`
    Sign(u8),
    String(Name),
    /// A single decimal digit, which may be the name of a key symbol.
    Digit(i64),
    Integer(i64),
    Float,
    Ident(Name),
    /// `<NAME>`
    KeyName(Name),
}

impl Token {
    /// How the parser of libxkbcommon calls it.
    pub fn name(&self) -> String {
        match self {
            Self::EndOfFile => "end of file".into(),
            Self::Error => "invalid token".into(),
            Self::Keyword(keyword) => keyword.name().into(),
            Self::Sign(sign) => char::from(*sign).into(),
            Self::String(_) => "string literal".into(),
            Self::Digit(_) => "decimal digit".into(),
            Self::Integer(_) => "integer literal".into(),
            Self::Float => "float literal".into(),
            Self::Ident(_) => "identifier".into(),
            Self::KeyName(_) => "key name".into(),
        }
    }
}

/// The buffer for strings, with a NUL at the end.
const MAX_STRING: usize = 1024;

/// `scanner_oct()` after a backslash: up to four digits, which may not be more than a byte.
fn octal(s: &mut Scanner<'_>) -> Option<u8> {
    let mut value = 0u8;
    for i in 0..4 {
        let digit = match s.peek() {
            b @ b'0'..=b'7' => b - b'0',
            _ => return (i > 0).then_some(value),
        };
        s.next();
        if value >= 0o40 {
            return None;
        }
        value = value * 8 + digit;
    }
    Some(value)
}

/// `scanner_unicode_code_point()`: `{XXXX}` after `\u`. Half of a surrogate pair is no character, but no error either.
fn code_point(s: &mut Scanner<'_>) -> Option<char> {
    if !s.take(b'{') {
        return None;
    }
    let number = hexadecimal(s.rest(), u32::MAX.into());
    let len = number.map_or(0, |(_, len)| len);
    s.pos += len;
    let last_valid = s.pos;
    s.take_while(|b| !matches!(b, b'\n' | b'"' | b'}'));
    if !s.take(b'}') {
        s.pos = last_valid;
        return None;
    }
    let (value, _) = number.filter(|_| len > 0 && s.pos == last_valid + 1)?;
    let value = u32::try_from(value)
        .ok()
        .filter(|v| *v <= char::MAX.into())?;
    Some(char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER))
}

/// Whether a string may have this character, which NUL would end.
fn is_valid(value: u32) -> bool {
    value != 0
}

/// What is behind a backslash. What is wrong is left out.
fn escape(s: &mut Scanner<'_>, out: &mut Vec<u8>) {
    let simple = match s.peek() {
        b'\\' => b'\\',
        b'"' => b'"',
        b'n' => b'\n',
        b't' => b'\t',
        b'r' => b'\r',
        b'b' => 0x08,
        b'f' => 0x0c,
        b'v' => 0x0b,
        b'e' => 0x1b,
        b'u' => {
            s.next();
            if let Some(c) = code_point(s).filter(|c| is_valid(u32::from(*c))) {
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
            return;
        }
        _ => {
            if let Some(b) = octal(s).filter(|b| is_valid(u32::from(*b))) {
                out.push(b);
            }
            return;
        }
    };
    s.next();
    out.push(simple);
}

fn string(s: &mut Scanner<'_>) -> Token {
    let mut out = Vec::new();
    while !s.is_eof() && !s.is_eol() && s.peek() != b'"' {
        if s.take(b'\\') {
            escape(s, &mut out);
        } else {
            out.push(s.next());
        }
    }
    if out.len() + 1 >= MAX_STRING || !s.take(b'"') {
        s.plain_error("unterminated string literal");
        return Token::Error;
    }
    // In C it ends there.
    if let Some(end) = out.iter().position(|b| *b == 0) {
        out.truncate(end);
    }
    Token::String(out)
}

fn number(s: &mut Scanner<'_>) -> Option<Token> {
    const MAX: u64 = i64::MAX as u64;
    let start = s.pos;
    if s.take_text(b"0x") {
        return match hexadecimal(s.rest(), MAX) {
            Some((_, 0)) => {
                s.pos = start;
                None
            }
            Some((value, len)) => {
                s.pos += len;
                Some(Token::Integer(value as i64))
            }
            None => Some(Token::Error),
        };
    }
    let Some((value, len)) = decimal(s.rest(), MAX) else {
        return Some(Token::Error);
    };
    if len == 0 {
        return None;
    }
    s.pos += len;
    if s.take(b'.') {
        let Some((_, len)) = decimal(s.rest(), MAX) else {
            return Some(Token::Error);
        };
        s.pos += len;
        return Some(Token::Float);
    }
    Some(if len == 1 {
        Token::Digit(value as i64)
    } else {
        Token::Integer(value as i64)
    })
}

pub fn lex(s: &mut Scanner<'_>) -> Token {
    loop {
        s.take_while(is_space);
        // Marks for the direction of the text.
        if s.take_text(b"\xe2\x80\x8e") || s.take_text(b"\xe2\x80\x8f") {
            continue;
        }
        if s.take_text(b"//") || s.take(b'#') {
            s.skip_to_eol();
            continue;
        }
        break;
    }
    if s.is_eof() {
        return Token::EndOfFile;
    }

    s.token_pos = s.pos;
    let b = s.peek();
    if s.take(b'"') {
        return string(s);
    }
    if s.take(b'<') {
        let name = s.take_while(|b| b.is_ascii_graphic() && b != b'>');
        if !s.take(b'>') {
            s.plain_error("unterminated key name literal");
            return Token::Error;
        }
        return Token::KeyName(name.to_vec());
    }
    if b";{}=[]().,+-*/!~".contains(&b) {
        s.next();
        return Token::Sign(b);
    }
    if b.is_ascii_alphabetic() || b == b'_' {
        let name = s.take_while(|b| b.is_ascii_alphanumeric() || b == b'_');
        return KEYWORDS
            .iter()
            .find(|(keyword, _)| keyword.as_bytes().eq_ignore_ascii_case(name))
            .map_or_else(|| Token::Ident(name.to_vec()), |(_, k)| Token::Keyword(*k));
    }
    match number(s) {
        Some(Token::Error) => {
            s.error(34, "malformed number literal");
            Token::Error
        }
        Some(token) => token,
        None => {
            s.plain_error("unrecognized token");
            Token::Error
        }
    }
}
