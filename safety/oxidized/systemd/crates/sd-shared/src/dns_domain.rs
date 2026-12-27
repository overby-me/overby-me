//! `src/shared/dns-domain.c`: names as DNS has them, made of labels of any bytes with an escaped textual form. Only what is
//! needed to check a name so far.

use sd_basic::in_addr_util::in_addr_from_string_auto;
use sd_basic::{Errno, Result};

pub const DNS_LABEL_MAX: usize = 63;
/// Without a trailing dot, as text without escapes.
pub const DNS_HOSTNAME_MAX: usize = 253;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DnsLabelFlags: u32 {
        /// Only letters, digits, and hyphens that are neither the first nor the last character.
        const LDH = 1 << 0;
        /// A backslash is nothing special.
        const NO_ESCAPES = 1 << 1;
        const LEAVE_TRAILING_DOT = 1 << 2;
    }
}

fn valid_ldh_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-'
}

/// Takes the first label from `name`, along with the dot after it. An empty one is the end of the name.
pub fn dns_label_unescape(name: &mut &str, flags: DnsLabelFlags) -> Result<Vec<u8>> {
    let ldh = flags.contains(DnsLabelFlags::LDH);
    let n = name.as_bytes();
    let (mut i, mut label) = (0, Vec::new());
    if n.is_empty() {
        return Ok(label);
    }

    while i < n.len() && n[i] != b'.' {
        if label.len() >= DNS_LABEL_MAX {
            return Err(Errno::EINVAL);
        }
        let (c, len) = match &n[i..] {
            [b'\\', ..] if flags.contains(DnsLabelFlags::NO_ESCAPES) => return Err(Errno::EINVAL),
            [b'\\', c @ (b'\\' | b'.'), ..] => (*c, 2),
            [b'\\', a, b, c, ..] if [a, b, c].iter().all(|d| d.is_ascii_digit()) => {
                let k = [a, b, c]
                    .iter()
                    .fold(0u32, |k, d| k * 10 + u32::from(**d - b'0'));
                (u8::try_from(k).ok().ok_or(Errno::EINVAL)?, 4)
            }
            [b'\\', ..] => return Err(Errno::EINVAL),
            [c, ..] if *c < b' ' || *c == 127 => return Err(Errno::EINVAL),
            [c, ..] => (*c, 1),
            [] => break,
        };
        if ldh && (!valid_ldh_char(c) || (label.is_empty() && c == b'-')) {
            return Err(Errno::EINVAL);
        }
        label.push(c);
        i += len;
    }
    if ldh && label.last() == Some(&b'-') {
        return Err(Errno::EINVAL);
    }
    // Behind the dot, unless it is the last character and to be left.
    if i < n.len() && (i + 1 < n.len() || !flags.contains(DnsLabelFlags::LEAVE_TRAILING_DOT)) {
        i += 1;
    }

    let rest = &n[i..];
    // An empty label can only be the root at the end.
    if label.is_empty() && !rest.is_empty() {
        return Err(Errno::EINVAL);
    }
    if rest.first() == Some(&b'.') && !flags.contains(DnsLabelFlags::LEAVE_TRAILING_DOT) {
        return Err(Errno::EINVAL);
    }
    *name = name.get(i..).ok_or(Errno::EINVAL)?;
    Ok(label)
}

pub fn dns_label_escape(label: &[u8]) -> Result<String> {
    if label.is_empty() || label.len() > DNS_LABEL_MAX {
        return Err(Errno::EINVAL);
    }
    Ok(label
        .iter()
        .map(|c| match c {
            b'.' | b'\\' => format!("\\{}", char::from(*c)),
            b'_' | b'-' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => char::from(*c).to_string(),
            c => format!("\\{c:03}"),
        })
        .collect())
}

/// One name after the other, in normal form: with as few escapes as possible and without a dot at the end, except for the
/// root, which is just a dot.
pub fn dns_name_concat(a: Option<&str>, b: Option<&str>, flags: DnsLabelFlags) -> Result<String> {
    let mut labels = Vec::new();
    let mut n_unescaped = 0;
    for mut p in a.into_iter().chain(b) {
        loop {
            let label = dns_label_unescape(&mut p, flags)?;
            if label.is_empty() {
                if !p.is_empty() {
                    return Err(Errno::EINVAL);
                }
                break;
            }
            n_unescaped += label.len() + usize::from(!labels.is_empty());
            labels.push(dns_label_escape(&label)?);
        }
    }
    if n_unescaped > DNS_HOSTNAME_MAX {
        return Err(Errno::EINVAL);
    }
    Ok(if labels.is_empty() {
        ".".into()
    } else {
        labels.join(".")
    })
}

pub fn dns_name_normalize(s: &str, flags: DnsLabelFlags) -> Result<String> {
    dns_name_concat(Some(s), None, flags)
}

pub fn dns_name_is_valid(s: &str) -> bool {
    dns_name_normalize(s, DnsLabelFlags::empty()).is_ok()
}

/// The same for the names of hosts.
pub fn dns_name_is_valid_ldh(s: &str) -> bool {
    dns_name_normalize(s, DnsLabelFlags::LDH | DnsLabelFlags::NO_ESCAPES).is_ok()
}

pub fn dns_name_is_valid_or_address(name: &str) -> bool {
    !name.is_empty() && (in_addr_from_string_auto(name).is_ok() || dns_name_is_valid(name))
}

/// With the vectors of upstream's test-dns-domain.c.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_unescape() {
        let one = |name: &str, expect: &str, valid: bool, valid_ldh: bool| {
            for (flags, valid) in [
                (DnsLabelFlags::empty(), valid),
                (DnsLabelFlags::LDH, valid_ldh),
            ] {
                let expect = if valid {
                    Ok(expect.as_bytes().to_vec())
                } else {
                    Err(Errno::EINVAL)
                };
                let mut n = name;
                assert_eq!(
                    dns_label_unescape(&mut n, flags),
                    expect,
                    "{name}, {flags:?}"
                );
            }
        };
        one("hallo", "hallo", true, true);
        one("", "", true, true);
        one("hallo\\.foobar", "hallo.foobar", true, false);
        one("hallo.foobar", "hallo", true, true);
        one("hallo\n.foobar", "hallo", false, false);
        one("hallo\\", "hallo", false, false);
        one("hallo\\032 ", "hallo  ", true, false);
        one(".", "", true, true);
        one("..", "", false, false);
        one(".foobar", "", false, false);
        one("foobar.", "foobar", true, true);
        one("foobar..", "foobar", false, false);
        one("foo-bar", "foo-bar", true, true);
        one("foo-", "foo-", true, false);
        one("-foo", "-foo", true, false);
        one("-foo-", "-foo-", true, false);
        one("foo-.", "foo-", true, false);
        one("foo.-", "foo", true, true);
        one("foo\\032", "foo ", true, false);
        one("foo\\045", "foo-", true, false);
        one("głąb", "głąb", true, false);
    }

    #[test]
    fn label_escape() {
        assert_eq!(dns_label_escape(b""), Err(Errno::EINVAL));
        assert_eq!(dns_label_escape(b"hallo").as_deref(), Ok("hallo"));
        assert_eq!(dns_label_escape(b"hallo\0").as_deref(), Ok("hallo\\000"));
        assert_eq!(
            dns_label_escape(b"hallo hallo.foobar,waldi").as_deref(),
            Ok("hallo\\032hallo\\.foobar\\044waldi")
        );
    }

    #[test]
    fn name_normalize() {
        for (what, expect) in [
            ("", Some(".")),
            ("f", Some("f")),
            ("f.waldi", Some("f.waldi")),
            ("f \\032.waldi", Some("f\\032\\032.waldi")),
            ("\\000", Some("\\000")),
            ("..", None),
            (".foobar", None),
            ("foobar.", Some("foobar")),
            (".", Some(".")),
        ] {
            assert_eq!(
                dns_name_normalize(what, DnsLabelFlags::empty())
                    .ok()
                    .as_deref(),
                expect,
                "{what}"
            );
        }
    }

    #[test]
    fn name_concat() {
        for (a, b, expect) in [
            (Some(""), Some(""), "."),
            (Some("."), Some(""), "."),
            (Some(""), Some("."), "."),
            (Some("."), Some("."), "."),
            (Some("foo"), Some("bar"), "foo.bar"),
            (Some("foo.foo"), Some("bar.bar"), "foo.foo.bar.bar"),
            (Some("foo"), None, "foo"),
            (Some("foo"), Some("."), "foo"),
            (Some("foo."), Some("bar."), "foo.bar"),
            (None, None, "."),
            (None, Some("."), "."),
            (None, Some("foo"), "foo"),
        ] {
            assert_eq!(
                dns_name_concat(a, b, DnsLabelFlags::empty()).as_deref(),
                Ok(expect),
                "{a:?} {b:?}"
            );
        }
    }

    #[test]
    fn name_is_valid() {
        let brackets = |n: usize| format!("{}._qotd._tcp.local", "[".repeat(n));
        assert!(dns_name_is_valid(&brackets(63)) && !dns_name_is_valid_ldh(&brackets(63)));
        assert!(!dns_name_is_valid(&brackets(64)));
        for (s, valid, valid_ldh) in [
            ("foo", true, true),
            ("foo.", true, true),
            ("foo..", false, false),
            ("Foo", true, true),
            ("foo.bar", true, true),
            ("foo.bar.baz", true, true),
            ("", true, true),
            ("foo..bar", false, false),
            (".foo.bar", false, false),
            ("foo.bar.", true, true),
            ("foo.bar..", false, false),
            ("\\zbar", false, false),
            ("ä", true, false),
            ("\n", false, false),
            ("dash-", true, false),
            ("-dash", true, false),
            ("dash-dash", true, true),
            ("foo.dash-", true, false),
            ("foo.-dash", true, false),
            ("foo.dash-dash", true, true),
        ] {
            assert_eq!(
                (dns_name_is_valid(s), dns_name_is_valid_ldh(s)),
                (valid, valid_ldh),
                "{s}"
            );
        }
        assert!(!dns_name_is_valid_or_address("") && dns_name_is_valid_or_address("::1"));
    }
}
