//! Name validation, path helpers and pattern matching (bus-internal.c, bus-label.c, bus-path.c).

pub use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::{Errno, Result};

pub const SD_BUS_MAXIMUM_NAME_LENGTH: usize = 255;
/// The specification sets no limit, but truly unbounded strings are a security problem.
pub const BUS_PATH_SIZE_MAX: usize = 64 * 1024;

pub fn object_path_is_valid(p: &str) -> bool {
    let Some(rest) = p.strip_prefix('/') else {
        return false;
    };

    rest.is_empty()
        || (p.len() <= BUS_PATH_SIZE_MAX
            && rest.split('/').all(|e| {
                !e.is_empty() && e.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            }))
}

/// What follows the prefix `b` in the path `a`, without the slash.
pub fn object_path_startswith<'a>(a: &'a str, b: &str) -> Option<&'a str> {
    if !object_path_is_valid(a) || !object_path_is_valid(b) {
        return None;
    }

    if b == "/" {
        return Some(&a[1..]);
    }

    let p = a.strip_prefix(b)?;
    if p.is_empty() {
        return Some(p);
    }
    p.strip_prefix('/')
}

/// `OBJECT_PATH_FOREACH_PREFIX`: the parents of `path`, the nearest first and `/` last.
pub fn object_path_prefixes(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(object_path_parent(path), |p| object_path_parent(p))
}

fn object_path_parent(path: &str) -> Option<&str> {
    if path == "/" {
        return None;
    }
    path.rfind('/')
        .map(|i| if i == 0 { "/" } else { &path[..i] })
}

fn dotted_name_is_valid(p: &str, element: impl Fn(&str) -> bool) -> bool {
    p.len() <= SD_BUS_MAXIMUM_NAME_LENGTH && p.contains('.') && p.split('.').all(element)
}

pub fn interface_name_is_valid(p: &str) -> bool {
    dotted_name_is_valid(p, |e| {
        !e.starts_with(|c: char| c.is_ascii_digit()) && member_name_is_valid(e)
    })
}

pub use interface_name_is_valid as error_name_is_valid;

pub fn service_name_is_valid(p: &str) -> bool {
    let unique = p.starts_with(':');
    p.len() <= SD_BUS_MAXIMUM_NAME_LENGTH
        && dotted_name_is_valid(if unique { &p[1..] } else { p }, |e| {
            !e.is_empty()
                && (unique || !e.starts_with(|c: char| c.is_ascii_digit()))
                && e.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        })
}

pub fn member_name_is_valid(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= SD_BUS_MAXIMUM_NAME_LENGTH
        && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Either string is a prefix of the other and that prefix ends with the separator, or they are equal.
fn complex_pattern_check(c: u8, a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    a == b || (long.starts_with(short) && short.as_bytes().last() == Some(&c))
}

pub fn namespace_complex_pattern(pattern: &str, value: &str) -> bool {
    complex_pattern_check(b'.', pattern, value)
}

pub fn path_complex_pattern(pattern: &str, value: &str) -> bool {
    complex_pattern_check(b'/', pattern, value)
}

/// `a` is a prefix of `b` that ends at a label boundary.
fn simple_pattern_check(c: u8, a: &str, b: &str) -> bool {
    a == b || (b.starts_with(a) && (b.as_bytes()[a.len()] == c || a.as_bytes().last() == Some(&c)))
}

pub fn namespace_simple_pattern(pattern: &str, value: &str) -> bool {
    simple_pattern_check(b'.', pattern, value)
}

pub fn path_simple_pattern(pattern: &str, value: &str) -> bool {
    simple_pattern_check(b'/', pattern, value)
}

pub fn bus_address_escape(v: &str) -> String {
    let mut r = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"_-/.".contains(&b) {
            r.push(b as char);
        } else {
            r.push_str(&format!("%{b:02x}"));
        }
    }
    r
}

/// `sd_bus_path_encode()`: appends an arbitrary string to the path `prefix`.
pub fn bus_path_encode(prefix: &str, external_id: &str) -> Result<String> {
    if !object_path_is_valid(prefix) {
        return Err(Errno::EINVAL);
    }
    let e = bus_label_escape(external_id);
    Ok(if prefix == "/" {
        format!("/{e}")
    } else {
        format!("{prefix}/{e}")
    })
}

/// `sd_bus_path_decode()`: `None` if `path` is not below `prefix`.
pub fn bus_path_decode(path: &str, prefix: &str) -> Result<Option<String>> {
    if !object_path_is_valid(path) || !object_path_is_valid(prefix) {
        return Err(Errno::EINVAL);
    }
    // An empty string stands for the prefix itself.
    Ok(object_path_startswith(path, prefix).map(bus_label_unescape))
}

/// `sd_bus_path_encode_many()`: every `%` of the template takes one label.
pub fn bus_path_encode_many(path_template: &str, labels: &[&str]) -> Result<String> {
    let mut labels = labels.iter();
    let mut out = String::new();
    for c in path_template.chars() {
        if c == '%' {
            out.push_str(&bus_label_escape(labels.next().ok_or(Errno::EINVAL)?));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// `sd_bus_path_decode_many()`: every `%` of the template stands for a part of a label, at most one per
/// label. `None` if the path does not match.
pub fn bus_path_decode_many(path: &str, path_template: &str) -> Result<Option<Vec<String>>> {
    let mut path = path;
    let mut template = path_template;
    let mut labels = Vec::new();
    while let Some((verbatim, rest)) = template.split_once('%') {
        let Some(p) = path.strip_prefix(verbatim) else {
            return Ok(None);
        };
        let (suffix, rest) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (label, p) = p.split_at(p.find('/').unwrap_or(p.len()));
        let Some(label) = label.strip_suffix(suffix) else {
            return Ok(None);
        };
        labels.push(bus_label_unescape(label));
        path = p;
        template = rest;
    }

    Ok((path == template).then_some(labels))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The following are from test-bus-marshal.c.

    #[test]
    fn path_encode() {
        assert_eq!(
            bus_path_encode("/foo/bar", "waldo").as_deref(),
            Ok("/foo/bar/waldo")
        );
        assert_eq!(bus_path_decode("/foo/bar/waldo", "/waldo"), Ok(None));
        assert_eq!(
            bus_path_decode("/foo/bar/waldo", "/foo/bar"),
            Ok(Some("waldo".into()))
        );
        assert_eq!(bus_path_encode("xxxx", "waldo"), Err(Errno::EINVAL));
        assert_eq!(bus_path_encode("/foo/", "waldo"), Err(Errno::EINVAL));
        assert_eq!(bus_path_encode("/foo/bar", "").as_deref(), Ok("/foo/bar/_"));
        assert_eq!(
            bus_path_decode("/foo/bar/_", "/foo/bar"),
            Ok(Some("".into()))
        );
        assert_eq!(
            bus_path_encode("/foo/bar", "foo.bar").as_deref(),
            Ok("/foo/bar/foo_2ebar")
        );
        assert_eq!(
            bus_path_decode("/foo/bar/foo_2ebar", "/foo/bar"),
            Ok(Some("foo.bar".into()))
        );
        assert_eq!(bus_path_decode("/waldo", "/waldo"), Ok(Some("".into())));
    }

    #[test]
    fn path_encode_many() {
        for (path, template, labels) in [
            ("/foo/bar", "/prefix/%", None),
            ("/prefix/bar", "/prefix/%bar", Some(vec![""])),
            ("/foo/bar", "/prefix/%/suffix", None),
            (
                "/prefix/foobar/suffix",
                "/prefix/%/suffix",
                Some(vec!["foobar"]),
            ),
            (
                "/prefix/one_foo_two/mid/three_bar_four/suffix",
                "/prefix/one_%_two/mid/three_%_four/suffix",
                Some(vec!["foo", "bar"]),
            ),
            ("/foo/bar", "/foo/bar/%", None),
            ("/foo/bar/suffix", "/foo/bar%", None),
            ("/foo/bar/suffix", "/foo/%/bar", None),
            ("/foo/bar/suffix", "/foo/%bar", None),
            ("/foo/bar/suffix", "/foo/bar/suffix", Some(vec![])),
            ("/foo/bar/suffix", "/foo/%%/suffix", None),
            ("/foo/bar/suffix", "/foo/%/suffi", None),
            ("/foo/bar/suffix", "/foo/%/suffix", Some(vec!["bar"])),
            ("/foo/bar/suffix", "/foo/%/%", Some(vec!["bar", "suffix"])),
            (
                "/foo/bar/suffix",
                "/%/%/%",
                Some(vec!["foo", "bar", "suffix"]),
            ),
            ("/foo/bar/suffix", "%/%/%", None),
            ("/foo/bar/suffix", "/%/%", None),
            ("/foo/bar/suffix", "/%/%/", None),
            ("/foo/bar/suffix", "/%/", None),
            ("/foo/bar/suffix", "/%", None),
            ("/foo/bar/suffix", "%", None),
        ] {
            let l = bus_path_decode_many(path, template).unwrap();
            let l = l.as_ref().map(|l| l.iter().map(String::as_str).collect());
            assert_eq!(l, labels, "{path} {template}");
        }
        assert_eq!(
            bus_path_encode_many("/prefix/one_%_two/mid/three_%_four/suffix", &["foo", "bar"])
                .as_deref(),
            Ok("/prefix/one_foo_two/mid/three_bar_four/suffix")
        );
        assert_eq!(bus_path_encode_many("/%/%", &["foo"]), Err(Errno::EINVAL));
    }

    #[test]
    fn label_escape() {
        for (a, b) in [
            ("foo123bar", "foo123bar"),
            ("foo.bar", "foo_2ebar"),
            ("foo_2ebar", "foo_5f2ebar"),
            ("", "_"),
            ("_", "_5f"),
            ("1", "_31"),
            (":1", "_3a1"),
            (
                "dbus-org.freedesktop.login1.service",
                "dbus_2dorg_2efreedesktop_2elogin1_2eservice",
            ),
        ] {
            assert_eq!(bus_label_escape(a), b);
            assert_eq!(bus_label_unescape(b), a);
        }
        assert_eq!(bus_label_unescape("a_xb_2"), "a_xb_2");
    }

    #[test]
    fn names() {
        for n in ["a.b", "org.freedesktop.systemd1", "_a._1", "A.b2"] {
            assert!(
                interface_name_is_valid(n) && service_name_is_valid(n),
                "{n}"
            );
        }
        for n in [
            "", "a", ".a", "a.", "a..b", "a.1b", "a.b c", "1.b", ":", ":1", "ä.b",
        ] {
            assert!(
                !interface_name_is_valid(n) && !service_name_is_valid(n),
                "{n}"
            );
        }
        assert!(service_name_is_valid(":1.42") && !interface_name_is_valid(":1.42"));
        assert!(service_name_is_valid("a-b.c") && !interface_name_is_valid("a-b.c"));
        let long = format!("a.{}", "b".repeat(254));
        assert!(!service_name_is_valid(&long) && service_name_is_valid(&long[..255]));
        assert!(member_name_is_valid("Foo1") && member_name_is_valid("1Foo"));
        assert!(!member_name_is_valid("Foo.Bar") && !member_name_is_valid(""));
        assert_eq!(bus_address_escape("/a b:c"), "/a%20b%3ac");
    }
}
