//! `NAME=VALUE` in lines, as in os-release.

use sd_basic::json::Map;

use crate::error::{Error, Result};
use crate::python::{repr, rstrip, splitlines};

/// What belongs to a word after it has begun with quotes, for Python's shlex
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || c == '_'
        || matches!(c, 'ß'..='ö' | 'ø'..='ÿ' | 'À'..='Ö' | 'Ø'..='Þ')
}

/// The first word of `value`, which begins with quotes. That is what `shlex.shlex(value, posix=True)` gives first.
fn unquote(value: &str) -> Result<String> {
    let mut word = String::new();
    let mut chars = value.chars();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"') | None, '\\') => {
                let escaped = chars
                    .next()
                    .ok_or_else(|| Error::value("No escaped character"))?;
                if quote.is_some() && escaped != '\\' && escaped != '"' {
                    word.push('\\');
                }
                word.push(escaped);
            }
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (None, c) if is_word(c) => word.push(c),
            (None, _) => break,
        }
    }
    if quote.is_some() {
        return Err(Error::value("No closing quotation"));
    }
    Ok(word)
}

pub(crate) fn read_env_file(text: &str) -> Result<Map<String, String>> {
    let mut result = Map::new();
    for line in splitlines(text, false) {
        let line = rstrip(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let valid = |name: &str| {
            name.len() > 1
                && name.starts_with(|c: char| c.is_ascii_uppercase())
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        };
        let Some((name, value)) = line.split_once('=').filter(|(name, _)| valid(name)) else {
            eprintln!("bad line {}", repr(line));
            continue;
        };
        let value = if value.starts_with(['"', '\'']) {
            unquote(value)?
        } else {
            value.into()
        };
        result.insert(name.into(), value);
    }
    Ok(result)
}
