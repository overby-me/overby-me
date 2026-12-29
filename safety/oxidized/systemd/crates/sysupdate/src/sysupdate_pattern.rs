//! `src/sysupdate/sysupdate-pattern.c`: the names of the versions of a resource, with markers like `@v` for the parts
//! that differ.

use std::fmt::Write;

use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::id128::sd_id128_from_string;
use sd_basic::parse_util::{parse_boolean, parse_mode, safe_atou64, safe_atoux64};
use sd_basic::path_util::last_path_component;
use sd_basic::string_util::{VersionFlags, one_zero, version_is_valid};
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug, log_debug_errno_field};

use crate::sysupdate_instance::InstanceMetadata;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Version,
    PartitionUuid,
    PartitionFlags,
    Mtime,
    Mode,
    Size,
    TriesDone,
    TriesLeft,
    NoAuto,
    ReadOnly,
    Growfs,
    Sha256sum,
}

impl Field {
    /// `pattern_element_type_from_char()`
    fn from_char(c: char) -> Option<Self> {
        Some(match c {
            'v' => Self::Version,
            'u' => Self::PartitionUuid,
            'f' => Self::PartitionFlags,
            't' => Self::Mtime,
            'm' => Self::Mode,
            's' => Self::Size,
            'd' => Self::TriesDone,
            'l' => Self::TriesLeft,
            'a' => Self::NoAuto,
            'r' => Self::ReadOnly,
            'g' => Self::Growfs,
            'h' => Self::Sha256sum,
            _ => return None,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PatternElement {
    Literal(String),
    Field(Field),
    Slash,
}

/// Refuses control characters, and reserves those that are typical for pattern languages for later use.
fn valid_char(x: char) -> bool {
    !x.is_ascii_control() && !"$*?[]!\\|".contains(x)
}

fn pattern_split(pattern: &str) -> Result<Vec<PatternElement>> {
    let mut elements: Vec<PatternElement> = Vec::new();
    let mut at = false;
    let mut found = Vec::new();

    for e in pattern.chars() {
        if e == '@' {
            // Two in a sequence stand for one.
            at = !at;
            if at {
                continue;
            }
        } else if at {
            let Some(t) = Field::from_char(e) else {
                log_debug_errno_field!(Errno::EINVAL, "Unknown pattern field marker '@{e}'.");
                return Err(Errno::EINVAL);
            };
            if found.contains(&t) {
                log_debug!("Pattern field marker '@{e}' appears twice in pattern.");
                return Err(Errno::EINVAL);
            }
            // The literal between them is what tells where the first one ends.
            if matches!(elements.last(), Some(PatternElement::Field(_))) {
                log_debug!("Found two pattern field markers without separating literal.");
                return Err(Errno::EINVAL);
            }
            elements.push(PatternElement::Field(t));
            found.push(t);
            at = false;
            continue;
        }

        if e == '/' {
            elements.push(PatternElement::Slash);
            continue;
        }
        if !valid_char(e) {
            log_debug!("Invalid character 0x{:x} in pattern, refusing.", e as u32);
            return Err(Errno::EBADRQC);
        }
        if let Some(PatternElement::Literal(l)) = elements.last_mut() {
            l.push(e);
        } else {
            elements.push(PatternElement::Literal(e.into()));
        }
    }

    if at {
        log_debug!("Trailing @ character found, refusing.");
        return Err(Errno::EINVAL);
    }
    if !found.contains(&Field::Version) {
        log_debug!("Version field marker '@v' not specified in pattern, refusing.");
        return Err(Errno::EINVAL);
    }
    Ok(elements)
}

/// `u64::MAX` means not known, so it cannot be a value.
fn parse_u64(t: &str) -> Option<u64> {
    safe_atou64(t).ok().filter(|u| *u != u64::MAX)
}

/// `None` if the text is not a valid value.
fn parse_field(field: Field, t: &str, found: &mut InstanceMetadata) -> Option<()> {
    match field {
        Field::Version => {
            if !version_is_valid(t, VersionFlags::ALLOW_UNDERSCORE | VersionFlags::ALLOW_PLUS) {
                log_debug!("Version string is not valid, refusing: {t}");
                return None;
            }
            found.version = Some(t.to_string());
        }
        Field::PartitionUuid => found.partition_uuid = Some(sd_id128_from_string(t).ok()?),
        Field::PartitionFlags => found.partition_flags = Some(safe_atoux64(t).ok()?),
        Field::Mtime => {
            // It has to fit into a struct timespec as well.
            found.mtime = safe_atou64(t)
                .ok()
                .filter(|v| *v != USEC_INFINITY && i64::try_from(v / 1_000_000).is_ok())?;
        }
        Field::Mode => {
            // World-writable and suid files are not generated this way.
            found.mode = Some(parse_mode(t).ok().filter(|m| m & !0o775 == 0)?);
        }
        Field::Size => found.size = parse_u64(t)?,
        Field::TriesDone => found.tries_done = parse_u64(t)?,
        Field::TriesLeft => found.tries_left = parse_u64(t)?,
        Field::NoAuto => found.no_auto = Some(parse_boolean(t).ok()?),
        Field::ReadOnly => found.read_only = Some(parse_boolean(t).ok()?),
        Field::Growfs => found.growfs = Some(parse_boolean(t).ok()?),
        Field::Sha256sum => {
            let digest = (t.len() == 64).then(|| unhexmem(t).ok()).flatten()?;
            found.sha256sum = Some(digest.try_into().ok()?);
        }
    }
    Some(())
}

/// `PATTERN_MATCH_NO` and so on.
#[derive(Debug, PartialEq, Eq)]
pub enum PatternMatch {
    No,
    Yes(InstanceMetadata),
    /// Something in this directory might match.
    Retry,
    YesAndRetry(InstanceMetadata),
}

pub fn pattern_match(pattern: &str, s: &str) -> Result<PatternMatch> {
    let elements = pattern_split(pattern)?;
    let mut found = InstanceMetadata::default();
    let mut p = s;

    for (i, e) in elements.iter().enumerate() {
        match e {
            PatternElement::Slash => match p.strip_prefix('/') {
                Some(rest) => p = rest,
                None if p.is_empty() => return Ok(PatternMatch::Retry),
                None => return Ok(PatternMatch::No),
            },
            PatternElement::Literal(l) => match p.strip_prefix(l.as_str()) {
                Some(rest) => p = rest,
                None => return Ok(PatternMatch::No),
            },
            PatternElement::Field(field) => {
                let n = match elements.get(i + 1) {
                    Some(PatternElement::Literal(l)) => match p.find(l.as_str()) {
                        Some(n) => n,
                        None => return Ok(PatternMatch::No),
                    },
                    Some(PatternElement::Slash) => p.find('/').unwrap_or(p.len()),
                    // Two fields never follow each other.
                    Some(PatternElement::Field(_)) | None => p.len(),
                };
                let (t, rest) = p.split_at(n);
                if parse_field(*field, t, &mut found).is_none() {
                    return Ok(PatternMatch::No);
                }
                p = rest;
            }
        }
    }

    // Refuse a string that continues over the end of the pattern.
    Ok(if p.is_empty() {
        PatternMatch::Yes(found)
    } else {
        PatternMatch::No
    })
}

/// Combines the results of all patterns: a direct match wins and provides the fields. If another pattern would descend
/// into a subdirectory this is reported too, for the case that the direct match is no valid candidate.
pub fn pattern_match_many(patterns: &[String], s: &str) -> Result<PatternMatch> {
    let mut matched = None;
    let mut retry_descent = false;

    for p in patterns {
        if matched.is_some() && retry_descent {
            break;
        }
        // With the glob directory prefix the rest is only about the last component of the path.
        let (pattern, input_path) = match pattern_skip_glob_directory_prefix(p) {
            Some(rest) => (rest, last_path_component(s)),
            None => (p.as_str(), s),
        };
        match pattern_match(pattern, input_path)? {
            PatternMatch::Yes(found) => matched = matched.or(Some(found)),
            PatternMatch::Retry => retry_descent = true,
            PatternMatch::No | PatternMatch::YesAndRetry(_) => {}
        }
    }

    Ok(match (matched, retry_descent) {
        (Some(found), true) => PatternMatch::YesAndRetry(found),
        (Some(found), false) => PatternMatch::Yes(found),
        (None, true) => PatternMatch::Retry,
        (None, false) => PatternMatch::No,
    })
}

/// What follows the prefix, `None` if the pattern has none.
pub fn pattern_skip_glob_directory_prefix(pattern: &str) -> Option<&str> {
    pattern.strip_prefix("**/")
}

pub fn pattern_valid(pattern: &str) -> Result<bool> {
    match pattern_split(pattern) {
        Ok(_) => Ok(true),
        Err(Errno::EINVAL) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn pattern_format(pattern: &str, fields: &InstanceMetadata) -> Result<String> {
    let known = |v: u64| {
        if v == u64::MAX {
            None
        } else {
            Some(v.to_string())
        }
    };
    let boolean = |b: Option<bool>| b.map(|b| one_zero(b).to_string());

    let mut j = String::new();
    for e in pattern_split(pattern)? {
        let text = match e {
            PatternElement::Slash => Some("/".to_string()),
            PatternElement::Literal(l) => Some(l),
            PatternElement::Field(field) => match field {
                Field::Version => fields.version.clone(),
                Field::PartitionUuid => fields.partition_uuid.map(|id| id.to_string()),
                Field::PartitionFlags => fields.partition_flags.map(|f| format!("{f:x}")),
                Field::Mtime => known(fields.mtime),
                Field::Mode => fields.mode.map(|m| format!("{m:03o}")),
                Field::Size => known(fields.size),
                Field::TriesDone => known(fields.tries_done),
                Field::TriesLeft => known(fields.tries_left),
                Field::NoAuto => boolean(fields.no_auto),
                Field::ReadOnly => boolean(fields.read_only),
                Field::Growfs => boolean(fields.growfs),
                Field::Sha256sum => fields.sha256sum.map(hexmem),
            },
        };
        let _ = write!(j, "{}", text.ok_or(Errno::ENXIO)?);
    }
    Ok(j)
}

#[cfg(test)]
#[path = "tests/pattern.rs"]
mod tests;
