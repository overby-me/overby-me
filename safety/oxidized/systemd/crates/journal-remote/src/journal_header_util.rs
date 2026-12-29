//! Additional headers for the requests of systemd-journal-upload.

use indexmap::IndexMap;
use sd_basic::conf_parser::ParseContext;
use sd_basic::escape::{UnescapeFlags, cunescape};
use sd_basic::log::LOG_WARNING;
use sd_basic::string_util::{WHITESPACE, skip_leading_chars, strstrip};
use sd_basic::{Errno, Result, log_syntax, log_syntax_errno_field};

/// From name to all values.
pub type Headers = IndexMap<String, Vec<String>>;

const HEADER_NAME_LENGTH_MAX: usize = 40;

/// No RFC defines this limit, added for safety
const HEADER_VALUE_LENGTH_MAX: usize = 8000;

pub fn header_name_is_valid(e: &str) -> bool {
    !e.is_empty()
        && e.len() <= HEADER_NAME_LENGTH_MAX
        && e.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

pub fn header_value_is_valid(e: &str) -> bool {
    e.len() <= HEADER_VALUE_LENGTH_MAX
        && e.bytes().all(|c| {
            c.is_ascii_alphanumeric() || br#"_ :;.,\/'"?!(){}[]@<>=-+*#$&`|~^%"#.contains(&c)
        })
}

/// Returns whether the value is a new one.
pub fn header_put(headers: &mut Headers, name: &str, value: &str) -> Result<bool> {
    if !header_value_is_valid(value) || !header_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    let values = headers.entry(name.into()).or_default();
    if values.iter().any(|v| v == value) {
        return Ok(false);
    }
    values.push(value.into());
    Ok(true)
}

pub fn config_parse_header(c: &ParseContext<'_>, headers: &mut Headers) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        // an empty string clears the previous assignments.
        headers.clear();
        return Ok(true);
    }

    let unescaped = match cunescape(rvalue, UnescapeFlags::empty()) {
        Ok(v) => v,
        Err(e) => {
            log_syntax_errno_field!(
                c.at(),
                LOG_WARNING,
                e,
                "Failed to unescape headers, ignoring: {rvalue}"
            );
            return Ok(false);
        }
    };

    let Some((name, value)) = unescaped.split_once(':') else {
        log_syntax!(
            c.at(),
            LOG_WARNING,
            "Failed to parse header, name: value separator was not found, ignoring: {unescaped}"
        );
        return Ok(false);
    };

    if let Err(e) = header_put(
        headers,
        strstrip(name),
        skip_leading_chars(value, WHITESPACE),
    ) {
        log_syntax_errno_field!(
            c.at(),
            LOG_WARNING,
            e,
            "Failed to update headers, ignoring: {rvalue}"
        );
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
#[path = "tests/journal_header_util.rs"]
mod tests;
