//! What the parsers have in common.

use sd_basic::conf_parser::ParseContext;
use sd_basic::extract_word::{
    ExtractFlags, extract_first_word, extract_first_word_and_warn, extract_first_word_bytes,
};
use sd_basic::log::LOG_WARNING;
use sd_basic::utf8::utf8_escape_invalid;
use sd_basic::{Result, conf_log, conf_log_errno, conf_log_errno_field};

use crate::unit::Unit;

/// Where a parser that is used for several settings puts the value.
pub type Field<T> = fn(&mut Unit) -> &mut T;

/// The text with its specifiers replaced, or `None` if that failed, which was logged then.
pub(super) fn expanded(c: &ParseContext<'_>, r: Result<String>, text: &str) -> Option<String> {
    r.map_err(|e| {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to resolve unit specifiers in '{text}', ignoring"
        )
    })
    .ok()
}

/// Like [`expanded`], for the settings whose messages do not have the quotes.
pub(super) fn expanded_unquoted(
    c: &ParseContext<'_>,
    r: Result<String>,
    text: &str,
) -> Option<String> {
    r.map_err(|e| {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to resolve unit specifiers in {text}, ignoring"
        )
    })
    .ok()
}

/// The next word. `None` at the end, or if there is none due to an error, which was logged with
/// `complaint` then.
pub(super) fn next_word(
    c: &ParseContext<'_>,
    p: &mut Option<&str>,
    flags: ExtractFlags,
    complaint: &str,
) -> Option<String> {
    extract_first_word(p, None, flags).unwrap_or_else(|e| {
        conf_log_errno_field!(c, LOG_WARNING, e, "{complaint}, ignoring: {}", c.rvalue);
        None
    })
}

/// Like [`next_word`], for assignments of variables. Escapes can make up words that are not text, which
/// are skipped with the message `invalid`, like others that are not valid.
pub(super) fn next_assignment(
    c: &ParseContext<'_>,
    p: &mut Option<&str>,
    complaint: &str,
    invalid: &str,
) -> Option<String> {
    loop {
        let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE;
        let r = extract_first_word_bytes(p, None, flags);
        let Ok(word) = r else {
            conf_log_errno_field!(c, LOG_WARNING, r, "{complaint}, ignoring: {}", c.rvalue);
            return None;
        };
        match String::from_utf8(word?) {
            Ok(word) => return Some(word),
            Err(e) => conf_log!(
                c,
                LOG_WARNING,
                "{invalid}, ignoring: {}",
                utf8_escape_invalid(e.as_bytes())
            ),
        }
    }
}

pub(super) const INVALID_SYNTAX: &str = "Invalid syntax";

/// `extract_first_word_and_warn()`
pub(super) fn next_word_and_warn(
    c: &ParseContext<'_>,
    p: &mut Option<&str>,
    flags: ExtractFlags,
    rvalue: &str,
) -> Result<Option<String>> {
    extract_first_word_and_warn(p, None, flags, rvalue, &mut |w| {
        conf_log!(c, w.level, "{}", w.message)
    })
}
