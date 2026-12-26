//! `src/basic/syslog-util.c`

use crate::id128::Id128;
use crate::log::LOG_DEBUG;
use crate::parse_util::safe_atou;
use crate::path_util::NAME_MAX;
use crate::string_util::{StringSafeFlags, string_is_safe};
use crate::unit_name::unit_instance_is_valid;
use crate::{Errno, Result};

const LOG_FACILITY_MAX: i32 = libc::LOG_FACMASK >> 3;

/// Parses a `<N>` in front of a line, and returns the new priority and the length of the prefix.
/// Without `with_facility` only the level is accepted, and the facility of `priority` stays.
pub fn syslog_parse_priority(
    p: impl AsRef<[u8]>,
    priority: i32,
    with_facility: bool,
) -> Option<(i32, usize)> {
    let digits = p.as_ref().strip_prefix(b"<")?;
    let k = digits.iter().take(4).position(|c| *c == b'>')?;
    let digits = &digits[..k];
    if k == 0 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value = digits.iter().fold(0, |v, d| v * 10 + i32::from(d - b'0'));
    if with_facility {
        return Some((value, k + 2));
    }
    (value <= 7).then_some((priority & libc::LOG_FACMASK | value, k + 2))
}

const LOG_FACILITY_UNSHIFTED_TABLE: [(i32, &str); 20] = [
    (0, "kern"),
    (1, "user"),
    (2, "mail"),
    (3, "daemon"),
    (4, "auth"),
    (5, "syslog"),
    (6, "lpr"),
    (7, "news"),
    (8, "uucp"),
    (9, "cron"),
    (10, "authpriv"),
    (11, "ftp"),
    (16, "local0"),
    (17, "local1"),
    (18, "local2"),
    (19, "local3"),
    (20, "local4"),
    (21, "local5"),
    (22, "local6"),
    (23, "local7"),
];

pub fn log_facility_unshifted_is_valid(facility: i32) -> bool {
    (0..=LOG_FACILITY_MAX).contains(&facility)
}

/// The name, or the number if there is none. `ERANGE` for one that is not valid.
pub fn log_facility_unshifted_to_string_alloc(facility: i32) -> Result<String> {
    if !log_facility_unshifted_is_valid(facility) {
        return Err(Errno::ERANGE);
    }
    let name = LOG_FACILITY_UNSHIFTED_TABLE
        .iter()
        .find(|(f, _)| *f == facility);
    Ok(name.map_or_else(|| facility.to_string(), |(_, name)| (*name).to_owned()))
}

/// Accepts a name or number.
pub fn log_facility_unshifted_from_string(s: &str) -> Option<i32> {
    let name = LOG_FACILITY_UNSHIFTED_TABLE
        .iter()
        .find(|(_, name)| *name == s);
    name.map(|(f, _)| *f)
        .or_else(|| number_up_to(s, LOG_FACILITY_MAX))
}

fn number_up_to(s: &str, max: i32) -> Option<i32> {
    safe_atou(s)
        .ok()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n <= max)
}

pub fn log_level_is_valid(level: i32) -> bool {
    (0..=LOG_DEBUG).contains(&level)
}

/// `ERANGE` for one that is not valid.
pub fn log_level_to_string_alloc(level: i32) -> Result<String> {
    crate::log::log_level_to_string(level)
        .filter(|_| log_level_is_valid(level))
        .map(str::to_owned)
        .ok_or(Errno::ERANGE)
}

/// Accepts a name or number, but not "null", unlike the function in [`crate::log`].
pub fn log_level_from_string(s: &str) -> Option<i32> {
    crate::log::log_level_from_string(s)
        .filter(|l| log_level_is_valid(*l))
        .or_else(|| number_up_to(s, LOG_DEBUG))
}

/// The journal of a namespace is in the directory MACHINE-ID.NAMESPACE.
const LOG_NAMESPACE_MAX: usize = NAME_MAX - Id128::STRING_LEN - 1;

/// Fits into a file name, and is the instance of units.
pub fn log_namespace_name_valid(s: &str) -> bool {
    string_is_safe(s, StringSafeFlags::FILENAME)
        && s.len() <= LOG_NAMESPACE_MAX
        && unit_instance_is_valid(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority() {
        // From upstream's test-journald-syslog.c.
        for (s, priority, with_facility, expected) in [
            ("<>", 0, false, None),
            ("<>aaa", 0, false, None),
            ("<aaaa>", 0, false, None),
            ("<aaaa>aaa", 0, false, None),
            (" <aaaa>", 0, false, None),
            (" <aaaa>aaa", 0, false, None),
            (" <aaaa>aaa", 0, true, None),
            (" <1>", 0, false, None),
            ("<1>", 0, false, Some((1, 3))),
            ("<7>", 0, false, Some((7, 3))),
            ("<8>", 0, false, None),
            ("<9>", 0, true, Some((9, 3))),
            ("<22>", 0, false, None),
            ("<111>", 0, false, None),
            ("<111>", 0, true, Some((111, 5))),
            ("<1111>", 0, true, None),
            ("<3>x", 8 | 6, false, Some((8 | 3, 3))),
        ] {
            assert_eq!(
                syslog_parse_priority(s, priority, with_facility),
                expected,
                "{s}"
            );
        }
    }

    #[test]
    fn tables() {
        assert_eq!(log_facility_unshifted_from_string("authpriv"), Some(10));
        assert_eq!(
            log_facility_unshifted_from_string("local7"),
            Some(libc::LOG_LOCAL7 >> 3)
        );
        assert_eq!(log_facility_unshifted_from_string("127"), Some(127));
        assert_eq!(log_facility_unshifted_from_string("128"), None);
        assert_eq!(
            log_facility_unshifted_to_string_alloc(12).as_deref(),
            Ok("12")
        );
        assert_eq!(
            log_facility_unshifted_to_string_alloc(-1),
            Err(Errno::ERANGE)
        );
        assert_eq!(log_level_from_string("err"), Some(3));
        assert_eq!(log_level_from_string("7"), Some(7));
        assert_eq!(log_level_from_string("null"), None);
        assert_eq!(log_level_to_string_alloc(-1), Err(Errno::ERANGE));
    }

    #[test]
    fn namespace_names() {
        assert!(log_namespace_name_valid("foobar"));
        assert!(log_namespace_name_valid("foobar@.foo"));
        assert!(!log_namespace_name_valid(""));
        assert!(!log_namespace_name_valid("foo/bar") && !log_namespace_name_valid("."));
        assert!(!log_namespace_name_valid("foo*") && !log_namespace_name_valid("foo bar"));
        assert!(
            log_namespace_name_valid(&"a".repeat(222))
                && !log_namespace_name_valid(&"a".repeat(223))
        );
    }
}

/// Whether the journal accepts a field of this name. The ones that start with an underscore can only
/// be set by the journal itself.
pub fn journal_field_valid(name: &str, allow_protected: bool) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && (allow_protected || !name.starts_with('_'))
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}
