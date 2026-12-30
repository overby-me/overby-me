//! `src/shared/pcre2-util.c`, with a matcher of its own for the syntax of PCRE2, whose test suite is part of ours.
//!
//! Upstream sets no options, so a pattern is about bytes and ASCII letters unless it begins with `(*UTF)` or `(*UCP)`.

use std::ops::Range;

use crate::{Errno, Result};

pub use matcher::Pattern;

mod matcher;
mod program;
mod property;
mod set;
mod syntax;
mod tables;
mod unicode;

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
type Parse<T> = std::result::Result<T, Error>;

const E_TOO_LARGE: Error = "regular expression is too large";

#[cfg(test)]
#[path = "../tests/pcre2_util.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/pcre2_oracle.rs"]
mod oracle;

#[cfg(test)]
#[path = "../tests/pcre2_unicode.rs"]
mod unicode_data;

#[cfg(test)]
#[path = "../tests/pcre2_testdata.rs"]
mod testdata;
