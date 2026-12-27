//! What `src/shared/dns-domain.c` has beyond the module of sd-shared, which is reexported.

pub use sd_shared::dns_domain::*;

use sd_basic::{Errno, Result};

pub const DNS_WIRE_FORMAT_HOSTNAME_MAX: usize = 255;

pub fn dns_name_is_root(name: &str) -> bool {
    matches!(name, "" | ".")
}

pub fn dns_name_is_single_label(name: &str) -> bool {
    let mut rest = name;
    dns_label_unescape(&mut rest, DnsLabelFlags::empty()).is_ok_and(|l| !l.is_empty())
        && dns_name_is_root(rest)
}

pub fn dns_name_equal(x: &str, y: &str) -> Result<bool> {
    let (mut x, mut y) = (x, y);
    loop {
        let a = dns_label_unescape(&mut x, DnsLabelFlags::empty())?;
        let b = dns_label_unescape(&mut y, DnsLabelFlags::empty())?;
        if !a.eq_ignore_ascii_case(&b) {
            return Ok(false);
        }
        if a.is_empty() {
            return Ok(true);
        }
    }
}

/// Puts `new_suffix` in place of `old_suffix`. `None` if the name does not end with that.
pub fn dns_name_change_suffix(
    name: &str,
    old_suffix: Option<&str>,
    new_suffix: Option<&str>,
) -> Result<Option<String>> {
    let old_suffix = old_suffix.unwrap_or_default();
    let (mut n, mut s) = (name, old_suffix);
    // Where the labels that match so far begin, and what follows the first of them.
    let mut saved = None;
    let suffix = loop {
        let before = n;
        let ln = dns_label_unescape(&mut n, DnsLabelFlags::empty())?;
        let (saved_before, saved_after) = *saved.get_or_insert((before, n));
        let ls = dns_label_unescape(&mut s, DnsLabelFlags::empty())?;
        if ln.is_empty() && ls.is_empty() {
            break saved_before;
        }
        if ln.is_empty() && saved_after.len() == n.len() {
            return Ok(None);
        }
        if !ln.eq_ignore_ascii_case(&ls) {
            // Again with the next label.
            (n, s) = (saved_after, old_suffix);
            saved = None;
        }
    };
    dns_name_concat(
        name.strip_suffix(suffix),
        new_suffix,
        DnsLabelFlags::empty(),
    )
    .map(Some)
}

/// According to RFC 1035 section 3.1, without compression. `ENOBUFS` if that takes more than `size` bytes.
pub fn dns_name_to_wire_format(domain: &str, size: usize, canonical: bool) -> Result<Vec<u8>> {
    let mut domain = domain;
    let mut out = Vec::new();
    loop {
        if out.len() >= size {
            return Err(Errno::ENOBUFS);
        }
        let mut label = dns_label_unescape(&mut domain, DnsLabelFlags::empty())?;
        if label.len() >= size - out.len() {
            return Err(Errno::ENOBUFS);
        }
        if canonical {
            label.make_ascii_lowercase();
        }
        out.push(label.len() as u8);
        out.extend_from_slice(&label);
        if label.is_empty() {
            break;
        }
    }
    if out.len() > DNS_WIRE_FORMAT_HOSTNAME_MAX {
        Err(Errno::EINVAL)
    } else {
        Ok(out)
    }
}

/// The counterpart. Takes the name from the front of `data`. A name does not have to end with an empty label, many
/// DHCPv6 servers leave it out.
pub fn dns_name_from_wire_format(data: &mut &[u8]) -> Result<String> {
    let mut rest = *data;
    let mut labels = Vec::new();
    loop {
        if rest.is_empty() {
            break;
        }
        if data.len() - rest.len() > DNS_WIRE_FORMAT_HOSTNAME_MAX {
            return Err(Errno::EMSGSIZE);
        }
        let Some((&n, tail)) = rest.split_first() else {
            break;
        };
        rest = tail;
        if n == 0 {
            break;
        }
        if usize::from(n) > DNS_LABEL_MAX {
            return Err(Errno::EBADMSG);
        }
        let (label, tail) = rest.split_at_checked(n.into()).ok_or(Errno::EMSGSIZE)?;
        rest = tail;
        labels.push(dns_label_escape(label)?);
    }
    *data = rest;
    Ok(labels.join("."))
}

/// With the vectors of upstream's test-dns-domain.c.
#[cfg(test)]
mod tests {
    use super::*;

    /// 255 bytes on the wire with `n` = 25, as a name and encoded.
    fn long(n: usize, last: &str) -> (String, Vec<u8>) {
        let name = "a12345678.".repeat(n) + last;
        let mut wire = b"\x09a12345678".repeat(n);
        wire.push(last.len() as u8);
        wire.extend(last.bytes());
        wire.push(0);
        (name, wire)
    }

    #[test]
    fn to_wire_format() {
        let hallo = b"\x05hallo\x03foo\x03bar\0";
        let (name, wire) = long(25, "a12");
        assert_eq!(wire.len(), 255);
        for (what, expect, size) in [
            ("", Ok(&b"\0"[..]), 1),
            ("foo", Ok(b"\x03foo\0"), 5),
            ("foo", Ok(b"\x03foo\0"), 6),
            ("foo", Err(Errno::ENOBUFS), 4),
            ("hallo.foo.bar", Ok(hallo), hallo.len()),
            ("hallo.foo..bar", Err(Errno::EINVAL), 32),
            ("\\032foo.bar", Ok(b"\x04 foo\x03bar\0"), 10),
            (&long(25, "a123").0, Err(Errno::EINVAL), 500),
            (&name, Ok(&wire), wire.len()),
        ] {
            assert_eq!(
                dns_name_to_wire_format(what, size, false).as_deref(),
                expect.as_ref().copied(),
                "{what}, {size}"
            );
        }
    }

    #[test]
    fn from_wire_format() {
        let (name, wire) = long(25, "a12");
        for (what, expect) in [
            (&b"\0"[..], Ok("")),
            (b"\x03foo\0", Ok("foo")),
            (b"\x03foo", Ok("foo")),
            (b"\x05hallo\x03foo\x03bar\0", Ok("hallo.foo.bar")),
            (b"\x05hallo\x03foo\0bar\0", Ok("hallo.foo")),
            (b"\x04 foo\x03bar\0", Ok("\\032foo.bar")),
            (&long(26, "a12").1, Err(Errno::EMSGSIZE)),
            (&wire, Ok(&name)),
            (b"\x40", Err(Errno::EBADMSG)),
            (b"\x03fo", Err(Errno::EMSGSIZE)),
        ] {
            let mut data = what;
            assert_eq!(
                dns_name_from_wire_format(&mut data).as_deref(),
                expect.as_ref().copied(),
                "{what:?}"
            );
        }
        let mut data = &b"\x05hallo\x03foo\0bar\0"[..];
        assert!(dns_name_from_wire_format(&mut data).is_ok() && data == b"bar\0");
    }

    #[test]
    fn name_change_suffix() {
        for (name, old_suffix, new_suffix, expect) in [
            ("foo.bar", Some("bar"), Some("waldo"), Some("foo.waldo")),
            (
                "foo.bar.waldi.quux",
                Some("foo.bar.waldi.quux"),
                Some("piff.paff"),
                Some("piff.paff"),
            ),
            (
                "foo.bar.waldi.quux",
                Some("bar.waldi.quux"),
                Some("piff.paff"),
                Some("foo.piff.paff"),
            ),
            (
                "foo.bar.waldi.quux",
                Some("waldi.quux"),
                Some("piff.paff"),
                Some("foo.bar.piff.paff"),
            ),
            (
                "foo.bar.waldi.quux",
                Some("quux"),
                Some("piff.paff"),
                Some("foo.bar.waldi.piff.paff"),
            ),
            (
                "foo.bar.waldi.quux",
                Some(""),
                Some("piff.paff"),
                Some("foo.bar.waldi.quux.piff.paff"),
            ),
            ("", Some(""), Some("piff.paff"), Some("piff.paff")),
            ("", Some(""), Some(""), Some(".")),
            ("a", Some("b"), Some("c"), None),
            ("wau.wau", Some("wau"), None, Some("wau")),
            ("wau.wau", None, Some("wau"), Some("wau.wau.wau")),
            ("wau.wau", None, None, Some("wau.wau")),
        ] {
            let s = dns_name_change_suffix(name, old_suffix, new_suffix);
            assert_eq!(
                s.as_ref().map(Option::as_deref),
                Ok(expect),
                "{name}, {old_suffix:?}, {new_suffix:?}"
            );
        }
    }

    #[test]
    fn name_equal() {
        for (a, b, expect) in [
            ("", "", Ok(true)),
            ("x", "x", Ok(true)),
            ("x", "x.", Ok(true)),
            ("abc.def", "abc.def", Ok(true)),
            ("abc.def", "ABC.def", Ok(true)),
            ("abc.def", "CBA.def", Ok(false)),
            ("", "xxx", Ok(false)),
            ("ab", "a", Ok(false)),
            ("\\000", "\\000", Ok(true)),
            (".", "", Ok(true)),
            (".", ".", Ok(true)),
            ("..", "..", Err(Errno::EINVAL)),
        ] {
            assert_eq!(dns_name_equal(a, b), expect, "{a} {b}");
            assert_eq!(dns_name_equal(b, a), expect, "{b} {a}");
        }
    }

    #[test]
    fn root_and_single_label() {
        assert!(["", "."].into_iter().all(dns_name_is_root));
        assert!(!["xxx", "xxx.", ".."].into_iter().any(dns_name_is_root));
        assert!(["x", "x."].into_iter().all(dns_name_is_single_label));
        assert!(
            !["", ".", "..", "xx.yy"]
                .into_iter()
                .any(dns_name_is_single_label)
        );
    }
}
