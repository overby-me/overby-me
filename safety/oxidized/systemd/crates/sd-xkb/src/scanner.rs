//! `src/scanner-utils.h` and `src/utils-numbers.h` of libxkbcommon

use std::fmt;

use crate::context::{Context, id, lossy};

/// A decimal number at the start, and its length, which may be zero. `None` if it is larger than `max`.
pub fn decimal(text: &[u8], max: u64) -> Option<(u64, usize)> {
    let len = text.iter().take_while(|b| b.is_ascii_digit()).count();
    number(&text[..len], 10, max)
}

pub fn hexadecimal(text: &[u8], max: u64) -> Option<(u64, usize)> {
    let len = text.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    number(&text[..len], 16, max)
}

fn number(digits: &[u8], radix: u32, max: u64) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for b in digits {
        let digit = char::from(*b).to_digit(radix)?;
        value = value
            .checked_mul(radix.into())?
            .checked_add(digit.into())
            .filter(|v| *v <= max)?;
    }
    Some((value, digits.len()))
}

/// `is_space()`
pub fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

pub struct Scanner<'a> {
    pub text: &'a [u8],
    pub pos: usize,
    /// Where the last token started.
    pub token_pos: usize,
    pub file_name: &'a str,
    pub ctx: &'a Context<'a>,
}

impl<'a> Scanner<'a> {
    pub fn new(ctx: &'a Context<'a>, text: &'a [u8], file_name: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            token_pos: 0,
            file_name,
            ctx,
        }
    }

    /// Zero at the end, as if a NUL was there.
    pub fn peek(&self) -> u8 {
        self.text.get(self.pos).copied().unwrap_or(0)
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.text[self.pos..]
    }

    pub fn is_eof(&self) -> bool {
        self.pos >= self.text.len()
    }

    pub fn is_eol(&self) -> bool {
        self.peek() == b'\n'
    }

    pub fn skip_to_eol(&mut self) {
        let rest = self.rest();
        self.pos += rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
    }

    pub fn next(&mut self) -> u8 {
        let b = self.peek();
        if !self.is_eof() {
            self.pos += 1;
        }
        b
    }

    /// Whether this character is next, which is taken then.
    pub fn take(&mut self, b: u8) -> bool {
        self.take_text(&[b])
    }

    pub fn take_text(&mut self, text: &[u8]) -> bool {
        let found = self.rest().starts_with(text);
        if found {
            self.pos += text.len();
        }
        found
    }

    pub fn take_while(&mut self, is_wanted: impl Fn(u8) -> bool) -> &'a [u8] {
        let rest = self.rest();
        let len = rest.iter().take_while(|b| is_wanted(**b)).count();
        self.pos += len;
        &rest[..len]
    }

    /// A message with the place of the last token.
    pub fn error(&self, id: u16, text: impl fmt::Display) {
        self.ctx.error(id, format_args!("{}{text}", self.place()));
    }

    pub fn plain_error(&self, text: impl fmt::Display) {
        self.ctx.plain_error(format_args!("{}{text}", self.place()));
    }

    fn place(&self) -> String {
        let before = &self.text[..self.token_pos];
        let line = before.iter().filter(|b| **b == b'\n').count() + 1;
        let start = before
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        let column = self.token_pos - start + 1;
        format!("{}:{line}:{column}: ", self.file_name)
    }

    /// `scanner_check_supported_char_encoding()`: neither UTF-16 nor UTF-32.
    pub fn check_encoding(&mut self) -> bool {
        if self.take_text(b"\xef\xbb\xbf") || self.text.len() < 2 {
            return true;
        }
        if self.text[..2].contains(&0) {
            self.error(id::INVALID_FILE_ENCODING, "unexpected NULL character.");
            return false;
        }
        if !self.text[0].is_ascii() {
            self.error(id::INVALID_FILE_ENCODING, "unexpected non-ASCII character.");
            return false;
        }
        true
    }
}

/// `expand_path()`: `%H` is the home directory, `%S` and `%E` are the directories of the system and of the administrator
/// for this kind of file, and `%%` is a single one. `None` after a message, `Some(None)` if there is nothing to expand.
pub fn expand_path(
    ctx: &Context<'_>,
    parent: &str,
    name: &[u8],
    directory: &str,
) -> Option<Option<Vec<u8>>> {
    /// The buffer of the scanner, with a NUL.
    const MAX: usize = 1024;

    let Some(start) = name.iter().position(|b| *b == b'%') else {
        return Some(None);
    };
    let mut out = Vec::new();
    let mut scanner = Scanner::new(ctx, &name[start..], parent);
    let too_long = |scanner: &Scanner<'_>, what: &str| {
        scanner.error(
            id::INSUFFICIENT_BUFFER_SIZE,
            format_args!("include path after expanding {what} is too long"),
        );
    };
    while !scanner.is_eof() && !scanner.is_eol() {
        let b = scanner.next();
        if b != b'%' {
            out.push(b);
            continue;
        }
        let what = scanner.next();
        let text = match what {
            b'%' => "%".into(),
            b'H' => {
                let Some(home) = sd_basic::env_util::secure_getenv("HOME") else {
                    scanner.plain_error(
                        "%H was used in an include statement, but the HOME environment variable is not set",
                    );
                    return None;
                };
                home
            }
            b'S' => format!("{}/{directory}", ctx.paths.root.display()),
            b'E' => format!("{}/{directory}", ctx.paths.extra.display()),
            _ => {
                scanner.error(
                    id::INSUFFICIENT_BUFFER_SIZE,
                    format_args!("unknown % format ({}) in include statement", lossy(&[what])),
                );
                return None;
            }
        };
        out.extend(text.bytes());
        if out.len() >= MAX {
            too_long(&scanner, &format!("%{}", lossy(&[what])));
            return None;
        }
    }
    if out.len() >= MAX {
        scanner.error(
            id::INSUFFICIENT_BUFFER_SIZE,
            format_args!("include path is too long; max: {MAX}"),
        );
        return None;
    }
    Some(Some([&name[..start], &out].concat()))
}
