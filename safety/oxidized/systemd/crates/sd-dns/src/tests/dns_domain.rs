//! test-dns-domain.c. There are no buffers here that could be too small, and no names that are NULL or no UTF-8.

use sd_basic::in_addr_util::in_addr_from_string_auto;
use sd_basic::log::LOG_DEBUG;

use super::*;
use crate::idn_util::dlopen_idn;

const EINVAL: Errno = Errno::EINVAL;

#[test]
fn dns_label_unescape_() {
    for (what, expect, valid, valid_ldh) in [
        ("hallo", "hallo", true, true),
        ("", "", true, true),
        ("hallo\\.foobar", "hallo.foobar", true, false),
        ("hallo.foobar", "hallo", true, true),
        ("hallo\n.foobar", "hallo", false, false),
        ("hallo\\", "hallo", false, false),
        ("hallo\\032 ", "hallo  ", true, false),
        (".", "", true, true),
        ("..", "", false, false),
        (".foobar", "", false, false),
        ("foobar.", "foobar", true, true),
        ("foobar..", "foobar", false, false),
        ("foo-bar", "foo-bar", true, true),
        ("foo-", "foo-", true, false),
        ("-foo", "-foo", true, false),
        ("-foo-", "-foo-", true, false),
        ("foo-.", "foo-", true, false),
        ("foo.-", "foo", true, true),
        ("foo\\032", "foo ", true, false),
        ("foo\\045", "foo-", true, false),
        ("głąb", "głąb", true, false),
    ] {
        for (flags, valid) in [
            (NONE, valid),
            (DnsLabelFlags::LDH, valid_ldh),
            (DnsLabelFlags::NO_ESCAPES, valid && !what.contains('\\')),
        ] {
            let expect = valid.then(|| expect.as_bytes().to_vec()).ok_or(EINVAL);
            let r = dns_label_unescape(&mut &*what, flags);
            assert_eq!(r, expect, "{what}, {flags:?}");
        }
    }
}

/// 25 labels of 9 characters, and one more.
fn long(last: &str) -> String {
    "a12345678.".repeat(25) + last
}

fn long_wire(n: usize) -> Vec<u8> {
    [&b"\x09a12345678".repeat(n)[..], b"\x03a12\0"].concat()
}

#[test]
fn dns_name_to_wire_format_() {
    let hallo = &b"\x05hallo\x03foo\x03bar\0"[..];
    for (what, expect, size) in [
        ("", Ok(&b"\0"[..]), 1),
        ("foo", Ok(b"\x03foo\0"), 5),
        ("foo", Ok(b"\x03foo\0"), 6),
        ("foo", Err(Errno::ENOBUFS), 4),
        ("hallo.foo.bar", Ok(hallo), hallo.len()),
        ("hallo.foo..bar", Err(EINVAL), 32),
        ("\\032foo.bar", Ok(b"\x04 foo\x03bar\0"), 10),
        (&long("a123"), Err(EINVAL), 500),
        (&long("a12"), Ok(&long_wire(25)), 255),
    ] {
        let r = dns_name_to_wire_format(what, size, false);
        assert_eq!(r, expect.map(<[u8]>::to_vec), "{what}, {size}");
    }
}

#[test]
fn dns_name_from_wire_format_() {
    for (what, expect) in [
        (&b"\0"[..], Ok("")),
        (b"\x03foo\0", Ok("foo")),
        (b"\x03foo", Ok("foo")),
        (b"\x05hallo\x03foo\x03bar\0", Ok("hallo.foo.bar")),
        (b"\x05hallo\x03foo\0bar\0", Ok("hallo.foo")),
        (b"\x04 foo\x03bar\0", Ok("\\032foo.bar")),
        (&long_wire(26), Err(Errno::EMSGSIZE)),
        (&long_wire(25), Ok(&long("a12"))),
    ] {
        let r = dns_name_from_wire_format(&mut &*what);
        assert_eq!(r.as_deref(), expect.as_ref().copied(), "{what:?}");
    }
}

#[test]
fn dns_label_unescape_suffix_() {
    for (what, first, second) in [
        ("hallo", Some("hallo"), Some("")),
        ("", Some(""), Some("")),
        ("hallo\\.foobar", Some("hallo.foobar"), Some("")),
        ("hallo.foobar", Some("foobar"), Some("hallo")),
        ("hallo.foobar\n", None, None),
        ("hallo\\", None, None),
        ("hallo\\032 ", Some("hallo  "), Some("")),
        (".", Some(""), Some("")),
        ("..", Some(""), None),
        (".foobar", Some("foobar"), None),
        ("foobar.", Some("foobar"), Some("")),
        ("foo\\\\bar", Some("foo\\bar"), Some("")),
        ("foo.bar", Some("bar"), Some("foo")),
        ("foo..bar", Some("bar"), None),
        ("foo...bar", Some("bar"), None),
        ("foo\\.bar", Some("foo.bar"), Some("")),
        ("foo\\\\.bar", Some("bar"), Some("foo\\")),
        ("foo\\\\\\.bar", Some("foo\\.bar"), Some("")),
    ] {
        let mut label = Some(what.len());
        for expect in [first, second] {
            let expect = expect.map(|e| e.as_bytes().to_vec()).ok_or(EINVAL);
            assert_eq!(
                dns_label_unescape_suffix(what, &mut label),
                expect,
                "{what}"
            );
        }
    }
}

#[test]
fn dns_label_escape_() {
    for (what, expect) in [
        (&b""[..], Err(EINVAL)),
        (b"hallo", Ok("hallo")),
        (b"hallo\0", Ok("hallo\\000")),
        (
            b"hallo hallo.foobar,waldi",
            Ok("hallo\\032hallo\\.foobar\\044waldi"),
        ),
    ] {
        assert_eq!(
            dns_label_escape(what).as_deref(),
            expect.as_ref().copied(),
            "{what:?}"
        );
    }
}

#[test]
fn dns_name_normalize_() {
    for (what, expect) in [
        ("", Ok(".")),
        ("f", Ok("f")),
        ("f.waldi", Ok("f.waldi")),
        ("f \\032.waldi", Ok("f\\032\\032.waldi")),
        ("\\000", Ok("\\000")),
        ("..", Err(EINVAL)),
        (".foobar", Err(EINVAL)),
        ("foobar.", Ok("foobar")),
        (".", Ok(".")),
    ] {
        let r = dns_name_normalize(what, NONE);
        assert_eq!(r.as_deref(), expect.as_ref().copied(), "{what}");
    }
}

#[test]
fn dns_name_equal_() {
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
        ("..", "..", Err(EINVAL)),
    ] {
        assert_eq!(dns_name_equal(a, b), expect, "{a} {b}");
        assert_eq!(dns_name_equal(b, a), expect, "{b} {a}");
    }
}

/// RFC 4034, section 6.1, with "\033" in place of "\001".
#[test]
fn dns_name_between_() {
    for (a, b, c, expect) in [
        ("example", "a.example", "yljkjljk.a.example", true),
        ("a.example", "yljkjljk.a.example", "Z.a.example", true),
        ("yljkjljk.a.example", "Z.a.example", "zABC.a.EXAMPLE", true),
        ("Z.a.example", "zABC.a.EXAMPLE", "z.example", true),
        ("zABC.a.EXAMPLE", "z.example", "\\033.z.example", true),
        ("z.example", "\\033.z.example", "*.z.example", true),
        ("\\033.z.example", "*.z.example", "\\200.z.example", true),
        ("*.z.example", "\\200.z.example", "example", true),
        ("\\200.z.example", "example", "a.example", true),
        ("example", "a.example", "example", true),
        ("example", "example", "example", false),
        ("example", "example", "yljkjljk.a.example", false),
        ("example", "yljkjljk.a.example", "yljkjljk.a.example", false),
        (
            "hkps.pool.sks-keyservers.net",
            "_pgpkey-https._tcp.hkps.pool.sks-keyservers.net",
            "ipv4.pool.sks-keyservers.net",
            true,
        ),
    ] {
        assert_eq!(dns_name_between(a, b, c), expect, "{a} {b} {c}");
        assert!(!dns_name_between(c, b, a) || dns_name_equal(a, c) == Ok(true));
    }
}

#[test]
fn dns_name_endswith_() {
    for (a, b, expect) in [
        ("", "", Ok(true)),
        ("", "xxx", Ok(false)),
        ("xxx", "", Ok(true)),
        ("x", "x", Ok(true)),
        ("x", "y", Ok(false)),
        ("x.y", "y", Ok(true)),
        ("x.y", "Y", Ok(true)),
        ("x.y", "x", Ok(false)),
        ("x.y.z", "Z", Ok(true)),
        ("x.y.z", "y.Z", Ok(true)),
        ("x.y.z", "x.y.Z", Ok(true)),
        ("x.y.z", "waldo", Ok(false)),
        ("x.y.z.u.v.w", "y.z", Ok(false)),
        ("x.y.z.u.v.w", "u.v.w", Ok(true)),
        ("x.y\x01.z", "waldo", Err(EINVAL)),
    ] {
        assert_eq!(dns_name_endswith(a, b), expect, "{a} {b}");
    }
}

#[test]
fn dns_name_startswith_() {
    for (a, b, expect) in [
        ("", "", true),
        ("", "xxx", false),
        ("xxx", "", true),
        ("x", "x", true),
        ("x", "y", false),
        ("x.y", "x.y", true),
        ("x.y", "y.x", false),
        ("x.y", "x", true),
        ("x.y", "X", true),
        ("x.y", "y", false),
        ("x.y", "", true),
    ] {
        assert_eq!(dns_name_startswith(a, b), Ok(expect), "{a} {b}");
    }
}

#[test]
fn dns_name_is_root_() {
    assert!(["", "."].into_iter().all(dns_name_is_root));
    assert!(!["xxx", "xxx.", ".."].into_iter().any(dns_name_is_root));
}

#[test]
fn dns_name_is_single_label_() {
    assert!(["x", "x."].into_iter().all(dns_name_is_single_label));
    assert!(
        !["", ".", "..", "xx.yy"]
            .into_iter()
            .any(dns_name_is_single_label)
    );
}

#[test]
fn dns_name_reverse_() {
    for (address, name) in [
        ("47.11.8.15", "15.8.11.47.in-addr.arpa"),
        (
            "fe80::47",
            "7.4.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.e.f.ip6.arpa",
        ),
        ("127.0.0.1", "1.0.0.127.in-addr.arpa"),
        (
            "::1",
            "1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.ip6.arpa",
        ),
    ] {
        let a = in_addr_from_string_auto(address).unwrap();
        assert_eq!(dns_name_reverse(a), name);
        assert_eq!(dns_name_address(name), Ok(Some(a)));
    }
    // Not in upstream's test: too short, too long, too large, and something else.
    for (name, expect) in [
        ("1.0.0.in-addr.arpa", Err(EINVAL)),
        ("9.1.0.0.127.in-addr.arpa", Ok(None)),
        ("256.0.0.127.in-addr.arpa", Err(Errno::ERANGE)),
        ("1.0.ip6.arpa", Err(EINVAL)),
        ("example.com", Ok(None)),
    ] {
        assert_eq!(dns_name_address(name), expect, "{name}");
    }
}

#[test]
fn dns_name_concat_() {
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
        let r = dns_name_concat(a, b, NONE);
        assert_eq!(r.as_deref(), Ok(expect), "{a:?} {b:?}");
    }
}

#[test]
fn dns_name_is_valid_() {
    let brackets = |n| "[".repeat(n) + "._qotd._tcp.local";
    let label = |last| "a123456789".repeat(6) + last;
    for (s, valid, valid_ldh) in [
        (&brackets(63)[..], true, false),
        (&brackets(64), false, false),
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
        ("foo.dash-.bar", true, false),
        ("foo.-dash.bar", true, false),
        ("foo.dash-dash.bar", true, true),
        ("dash-.bar", true, false),
        ("-dash.bar", true, false),
        ("dash-dash.bar", true, true),
        ("-.bar", true, false),
        ("foo.-", true, false),
        (&long("a12345"), false, false),
        (&long("a1234"), false, false),
        (&long("a123"), false, false),
        (&long("a12"), true, true),
        (&label("a123"), false, false),
        (&label("a12"), true, true),
    ] {
        assert_eq!(
            (dns_name_is_valid(s), dns_name_is_valid_ldh(s)),
            (valid, valid_ldh),
            "{s}"
        );
    }
}

#[test]
fn dns_service_name_is_valid_() {
    for name in ["Lennart's Compüter", "piff.paff"] {
        assert!(dns_service_name_is_valid(name) && dns_subtype_name_is_valid(name));
    }
    for name in [
        "",
        "foo\nbar",
        "foo\0bar",
        "this is an overly long string that is certainly longer than 63 characters",
    ] {
        assert!(!dns_service_name_is_valid(name) && !dns_subtype_name_is_valid(name));
    }
}

const VALID_TYPES: [&str; 5] = [
    "_http._tcp",
    "_foo-bar._tcp",
    "_w._udp",
    "_a800._tcp",
    "_a-800._tcp",
];
const INVALID_TYPES: [&str; 12] = [
    "",
    "x",
    "_foo",
    "_tcp",
    "_",
    "_foo.",
    "_föo._tcp",
    "_f\no._tcp",
    "_800._tcp",
    "_-800._tcp",
    "_-foo._tcp",
    "_piep._foo._udp",
];

#[test]
fn dns_srv_type_is_valid_() {
    assert!(VALID_TYPES.into_iter().all(dns_srv_type_is_valid));
    assert!(!INVALID_TYPES.into_iter().any(dns_srv_type_is_valid));
}

#[test]
fn dnssd_srv_type_is_valid_() {
    assert!(VALID_TYPES.into_iter().all(dnssd_srv_type_is_valid));
    assert!(!INVALID_TYPES.into_iter().any(dnssd_srv_type_is_valid));
    assert!(!dnssd_srv_type_is_valid("_foo._unknown"));
    assert!(dns_srv_type_is_valid("_foo._unknown"));
}

#[test]
fn dns_service_join_() {
    for (name, type_, domain, expect) in [
        (Some(""), "", "", Err(EINVAL)),
        (Some(""), "_http._tcp", "", Err(EINVAL)),
        (Some(""), "_http._tcp", "foo", Err(EINVAL)),
        (Some("foo"), "", "foo", Err(EINVAL)),
        (Some("foo"), "foo", "foo", Err(EINVAL)),
        (Some("foo"), "_http._tcp", "", Ok("foo._http._tcp")),
        (None, "_http._tcp", "", Ok("_http._tcp")),
        (Some("foo"), "_http._tcp", "foo", Ok("foo._http._tcp.foo")),
        (None, "_http._tcp", "foo", Ok("_http._tcp.foo")),
        (
            Some("Lennart's PC"),
            "_pc._tcp",
            "foo.bar.com",
            Ok("Lennart\\039s\\032PC._pc._tcp.foo.bar.com"),
        ),
        (None, "_pc._tcp", "foo.bar.com", Ok("_pc._tcp.foo.bar.com")),
    ] {
        let t = dns_service_join(name, type_, domain);
        assert_eq!(t.as_deref(), expect.as_ref().copied());
        if let Ok(t) = t {
            let (x, y, z) = dns_service_split(&t).unwrap();
            assert_eq!((x.as_deref(), y.as_deref()), (name, Some(type_)));
            assert_eq!(dns_name_equal(domain, &z), Ok(true));
        }
    }
}

#[test]
fn dns_service_split_() {
    const LONG: &str = "_Q._Q-------------------------------------------------------------";
    for (joined, name, type_, domain) in [
        ("", None, None, "."),
        ("foo", None, None, "foo"),
        ("foo.bar", None, None, "foo.bar"),
        ("_foo.bar", None, None, "_foo.bar"),
        ("_foo._bar", None, Some("_foo._bar"), "."),
        ("_meh._foo._bar", Some("_meh"), Some("_foo._bar"), "."),
        (
            "Wuff\\032Wuff._foo._bar.waldo.com",
            Some("Wuff Wuff"),
            Some("_foo._bar"),
            "waldo.com",
        ),
        (LONG, None, Some(LONG), "."),
    ] {
        let (x, y, z) = dns_service_split(joined).unwrap();
        assert_eq!(
            (x.as_deref(), y.as_deref(), &z[..]),
            (name, type_, domain),
            "{joined}"
        );
        let again = match &y {
            Some(y) => dns_service_join(x.as_deref(), y, &z).unwrap(),
            None => z,
        };
        assert_eq!(dns_name_equal(joined, &again), Ok(true));
    }
}

#[test]
fn dns_name_change_suffix_() {
    for (name, old, new, expect) in [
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
        let s = dns_name_change_suffix(name, old, new).unwrap();
        assert_eq!(s.as_deref(), expect, "{name}, {old:?}, {new:?}");
    }
}

#[test]
fn dns_name_suffix_() {
    for (name, n_labels, expect) in [
        ("foo.bar", 2, Ok((0, "foo.bar"))),
        ("foo.bar", 1, Ok((1, "bar"))),
        ("foo.bar", 0, Ok((2, ""))),
        ("foo.bar", 3, Err(EINVAL)),
        ("foo.bar", 4, Err(EINVAL)),
        ("bar", 1, Ok((0, "bar"))),
        ("bar", 0, Ok((1, ""))),
        ("bar", 2, Err(EINVAL)),
        ("bar", 3, Err(EINVAL)),
        ("", 0, Ok((0, ""))),
        ("", 1, Err(EINVAL)),
        ("", 2, Err(EINVAL)),
    ] {
        assert_eq!(dns_name_suffix(name, n_labels), expect, "{name} {n_labels}");
    }
}

#[test]
fn dns_name_count_labels_() {
    for (name, n) in [
        ("foo.bar.quux.", Ok(3)),
        ("foo.bar.quux", Ok(3)),
        ("foo.bar.", Ok(2)),
        ("foo.bar", Ok(2)),
        ("foo.", Ok(1)),
        ("foo", Ok(1)),
        ("", Ok(0)),
        (".", Ok(0)),
        ("..", Err(EINVAL)),
    ] {
        assert_eq!(dns_name_count_labels(name), n, "{name}");
    }
    // Not in upstream's test: the longest name, and one that is too long.
    assert_eq!(dns_name_count_labels(&"a.".repeat(127)), Ok(127));
    assert_eq!(dns_name_count_labels(&"a.".repeat(128)), Err(EINVAL));
    assert_eq!(dns_name_suffix(&"a.".repeat(127), 1), Ok((126, "a.")));
    assert_eq!(dns_name_suffix(&"a.".repeat(128), 1), Err(EINVAL));
}

#[test]
fn dns_name_equal_skip_() {
    for (a, n_labels, b, expect) in [
        ("foo", 0, "bar", false),
        ("foo", 0, "foo", true),
        ("foo", 1, "foo", false),
        ("foo", 2, "foo", false),
        ("foo.bar", 0, "foo.bar", true),
        ("foo.bar", 1, "foo.bar", false),
        ("foo.bar", 2, "foo.bar", false),
        ("foo.bar", 3, "foo.bar", false),
        ("foo.bar", 0, "bar", false),
        ("foo.bar", 1, "bar", true),
        ("foo.bar", 2, "bar", false),
        ("foo.bar", 3, "bar", false),
        ("foo.bar", 0, "", false),
        ("foo.bar", 1, "", false),
        ("foo.bar", 2, "", true),
        ("foo.bar", 3, "", false),
        ("", 0, "", true),
        ("", 1, "", false),
        ("", 1, "foo", false),
        ("", 2, "foo", false),
    ] {
        assert_eq!(
            dns_name_equal_skip(a, n_labels, b),
            Ok(expect),
            "{a} {n_labels} {b}"
        );
    }
}

#[test]
fn dns_name_compare_func_() {
    for (a, b) in [
        ("", ""),
        ("", "."),
        (".", ""),
        ("foo", "foo."),
        ("foo.", "foo"),
        ("foo", "foo"),
        ("foo.", "foo."),
        ("heise.de", "HEISE.DE."),
    ] {
        assert!(dns_name_compare_func(a, b).is_eq(), "{a} {b}");
        assert!(DnsName::from(a) == DnsName::from(b));
    }
    assert!(dns_name_compare_func("de.", "heise.de").is_ne());

    // Not in upstream's test: maps find a name in all its forms.
    let map = std::collections::HashMap::from([(DnsName::from("foo\\.b.De"), 1)]);
    assert_eq!(map.get(&"foo\\046B.de.".into()), Some(&1));
    assert_eq!(map.get(&"foo.b.de".into()), None);
}

#[test]
fn dns_name_common_suffix_() {
    for (a, b, expect) in [
        ("", "", ""),
        ("foo", "", ""),
        ("", "foo", ""),
        ("foo", "bar", ""),
        ("bar", "foo", ""),
        ("foo", "foo", "foo"),
        ("quux.foo", "foo", "foo"),
        ("foo", "quux.foo", "foo"),
        (
            "this.is.a.short.sentence",
            "this.is.another.short.sentence",
            "short.sentence",
        ),
        ("FOO.BAR", "tEST.bAR", "BAR"),
    ] {
        assert_eq!(dns_name_common_suffix(a, b), Ok(expect), "{a} {b}");
    }
}

#[test]
fn dns_name_apply_idna_() {
    if dlopen_idn(LOG_DEBUG).is_err() {
        eprintln!("skipped: no libidn2.so.0");
        return;
    }
    for (s, expect) in [
        ("", ""),
        ("foo", "foo"),
        ("foo.", "foo"),
        ("foo.bar", "foo.bar"),
        ("foo.bar.", "foo.bar"),
        ("föö", "xn--f-1gaa"),
        ("föö.", "xn--f-1gaa"),
        ("föö.bär", "xn--f-1gaa.xn--br-via"),
        ("föö.bär.", "xn--f-1gaa.xn--br-via"),
        ("xn--f-1gaa.xn--br-via", "xn--f-1gaa.xn--br-via"),
    ] {
        let r = dns_name_apply_idna(s).unwrap().unwrap();
        assert_eq!(dns_name_equal(&r, expect), Ok(true), "{s}: {r}");
    }
    // Versions of the library differ in whether they accept these.
    for s in [
        "_443._tcp.fedoraproject.org",
        "_443",
        "gateway",
        "_gateway",
        "r3---sn-ab5l6ne7.googlevideo.com",
    ] {
        assert!(dns_name_apply_idna(s).is_ok(), "{s}");
    }
}

#[test]
fn dns_name_is_valid_or_address_() {
    for (name, expect) in [
        ("", false),
        ("foobar", true),
        ("foobar.com", true),
        ("foobar..com", false),
        ("foobar.com.", true),
        ("127.0.0.1", true),
        ("::", true),
        ("::1", true),
    ] {
        assert_eq!(dns_name_is_valid_or_address(name), expect, "{name}");
    }
}

#[test]
fn dns_name_dot_suffixed_() {
    for (name, expect) in [
        ("", false),
        (".", true),
        ("foo", false),
        ("foo.", true),
        ("foo\\..", true),
        ("foo\\.", false),
        ("foo.bar.", true),
        ("foo.bar\\.\\.\\..", true),
        ("foo.bar\\.\\.\\.\\.", false),
    ] {
        assert_eq!(dns_name_dot_suffixed(name), Ok(expect), "{name}");
    }
}

#[test]
fn dns_name_parent_() {
    for dot in ["", "."] {
        let full = format!("hoge.hoge.foo.bar.example.com{dot}");
        let mut name = &full[..];
        for parent in [
            "hoge.foo.bar.example.com",
            "foo.bar.example.com",
            "bar.example.com",
            "example.com",
            "com",
        ] {
            assert_eq!(dns_name_parent(&mut name), Ok(true));
            assert_eq!(name, format!("{parent}{dot}"));
        }
        // The dot at the end goes with the last label.
        assert_eq!((dns_name_parent(&mut name), name), (Ok(true), ""));
        assert_eq!((dns_name_parent(&mut name), name), (Ok(false), ""));
    }
}

/// Not in upstream's test.
#[test]
fn dns_name_dont_resolve_() {
    for name in [
        "0.in-addr.arpa",
        "1.2.3.0.in-addr.arpa",
        "255.255.255.255.in-addr.arpa",
        "foo.invalid",
        "foo.ONION.",
        "alt",
    ] {
        assert!(dns_name_dont_resolve(name), "{name}");
    }
    for name in ["1.0.0.127.in-addr.arpa", "invalid.com", "foo..invalid", ""] {
        assert!(!dns_name_dont_resolve(name), "{name}");
    }
    assert!(dns_name_dont_resolve(&dns_name_reverse(
        Ipv6Addr::UNSPECIFIED.into()
    )));
}
