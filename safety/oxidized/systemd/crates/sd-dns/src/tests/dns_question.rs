//! test-dns-question.c

use std::net::Ipv4Addr;

use sd_basic::log::LOG_DEBUG;

use super::*;
use crate::idn_util::dlopen_idn;

const IN: u16 = DNS_CLASS_IN;
const NONE: DnsQuestionFlags = DnsQuestionFlags::empty();

fn key(type_: u16, name: &str) -> Rc<DnsResourceKey> {
    dns_resource_key_new(IN, type_, name)
}

fn question(keys: &[(u16, &str)]) -> DnsQuestion {
    let mut q = dns_question_new(keys.len());
    for (type_, name) in keys {
        dns_question_add(&mut q, &key(*type_, name), NONE).unwrap();
    }
    q
}

fn address(family: i32, name: &str) -> DnsQuestion {
    dns_question_new_address(family, name, false).unwrap()
}

/// The question has just these keys.
#[track_caller]
fn has(q: &DnsQuestion, keys: &[(u16, &str)]) {
    assert_eq!(dns_question_size(q), keys.len());
    for (type_, name) in keys {
        assert_eq!(
            dns_question_contains_key(q, &key(*type_, name)),
            Ok(true),
            "{type_} {name}"
        );
    }
}

#[test]
fn dns_question_add_() {
    let key = key(DNS_TYPE_A, "www.example.com");

    let q = DnsQuestion::default();
    assert!(dns_question_size(&q) == 0 && dns_question_isempty(&q));

    let mut q = dns_question_new(0);
    assert_eq!(dns_question_add(&mut q, &key, NONE), Err(Errno::ENOSPC));
    assert_eq!(dns_question_contains_key(&q, &key), Ok(false));
    assert!(dns_question_size(&q) == 0 && dns_question_isempty(&q));

    let mut q = dns_question_new(1);
    assert_eq!(dns_question_add(&mut q, &key, NONE), Ok(()));
    assert_eq!(dns_question_contains_key(&q, &key), Ok(true));
    assert!(dns_question_size(&q) == 1 && !dns_question_isempty(&q));
}

#[test]
fn dns_question_new_address_() {
    let (key4, key6) = (
        key(DNS_TYPE_A, "www.example.com"),
        key(DNS_TYPE_AAAA, "www.example.com"),
    );
    for (family, has4) in [(libc::AF_INET, true), (libc::AF_INET6, false)] {
        let q = address(family, "www.example.com");
        assert_eq!(dns_question_size(&q), 1);
        assert_eq!(dns_question_contains_key(&q, &key4), Ok(has4));
        assert_eq!(dns_question_contains_key(&q, &key6), Ok(!has4));
    }
}

#[test]
fn dns_question_new_address_convert_idna() {
    if dlopen_idn(LOG_DEBUG).is_err() {
        eprintln!("skipped: no libidn2.so.0");
        return;
    }
    let q = dns_question_new_address(libc::AF_INET, "www.\u{1F631}.com", true).unwrap();
    has(&q, &[(DNS_TYPE_A, "www.xn--s38h.com")]);
    assert_eq!(
        dns_question_new_address(libc::AF_INET, "www.example.com", true).err(),
        Some(Errno::EALREADY)
    );
}

#[test]
fn dns_question_new_reverse_() {
    let q = dns_question_new_reverse(Ipv4Addr::new(192, 168, 1, 127).into()).unwrap();
    has(&q, &[(DNS_TYPE_PTR, "127.1.168.192.in-addr.arpa")]);
}

#[test]
fn dns_question_new_service_() {
    let (xmpp, example) = (Some("_xmpp._tcp"), Some("example.com"));
    let fails = |service, type_, domain| {
        let q = dns_question_new_service(service, type_, domain, false, false);
        assert_eq!(q.err(), Some(Errno::EINVAL), "{service:?} {type_:?}");
    };
    let new = |service, type_, domain, with_txt, idna| {
        dns_question_new_service(service, type_, Some(domain), with_txt, idna).unwrap()
    };

    fails(None, xmpp, None);
    has(
        &new(None, None, "www.example.com", false, false),
        &[(DNS_TYPE_SRV, "www.example.com")],
    );
    // Not converted without a type.
    has(
        &new(None, None, "\u{1F631}.com", false, true),
        &[(DNS_TYPE_SRV, "\u{1F631}.com")],
    );
    has(
        &new(None, xmpp, "example.com", false, false),
        &[(DNS_TYPE_SRV, "_xmpp._tcp.example.com")],
    );
    if dlopen_idn(LOG_DEBUG).is_err() {
        eprintln!("partly skipped: no libidn2.so.0");
    } else {
        let name = "_xmpp._tcp.xn--s38h.com";
        has(
            &new(None, xmpp, "\u{1F631}.com", false, true),
            &[(DNS_TYPE_SRV, name)],
        );
        has(
            &new(None, xmpp, "\u{1F631}.com", true, true),
            &[(DNS_TYPE_SRV, name), (DNS_TYPE_TXT, name)],
        );
    }
    // Invalid, too short, too long.
    fails(None, Some("_xmpp.tcp"), example);
    fails(None, Some("_xmpp"), example);
    fails(None, Some("_xmpp._tcp._extra"), example);
    has(
        &new(Some("service"), xmpp, "example.com", false, false),
        &[(DNS_TYPE_SRV, "service._xmpp._tcp.example.com")],
    );
    fails(Some("service"), None, example);
}

/// Not in upstream's test.
#[test]
fn dns_question_new_service_pointer_() {
    let new = |type_, domain| dns_question_new_service_pointer(type_, domain, false);
    has(
        &new(Some("_xmpp._tcp"), Some("local")).unwrap(),
        &[(DNS_TYPE_PTR, "_xmpp._tcp.local")],
    );
    has(
        &new(None, Some("a.local")).unwrap(),
        &[(DNS_TYPE_PTR, "a.local")],
    );
    assert_eq!(new(Some("_xmpp._tcp"), None).err(), Some(Errno::EINVAL));
}

fn rr(type_: u16, name: &str, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    dns_resource_record_new_full(IN, type_, name, rdata)
}

fn a(name: &str) -> Rc<DnsResourceRecord> {
    rr(DNS_TYPE_A, name, DnsRData::A(Ipv4Addr::UNSPECIFIED))
}

fn alias(type_: u16, name: &str, target: &str) -> Rc<DnsResourceRecord> {
    rr(type_, name, DnsRData::Ptr(target.into()))
}

#[test]
fn dns_question_matches_rr_() {
    let q = question(&[
        (DNS_TYPE_A, "www.example.com"),
        (DNS_TYPE_A, "mail.example.com"),
    ]);
    let matches = |rr: &DnsResourceRecord| dns_question_matches_rr(&q, rr, None);
    assert_eq!(matches(&a("www.example.com")), Ok(true));
    assert_eq!(matches(&a("mail.example.com")), Ok(true));
    assert_eq!(
        matches(&alias(DNS_TYPE_CNAME, "mail.example.com", "")),
        Ok(false)
    );
}

#[test]
fn dns_question_matches_cname_or_dname_() {
    let q = question(&[(DNS_TYPE_A, "www.example.com")]);
    let cname = alias(DNS_TYPE_CNAME, "www.example.com", "");
    let matches = |q: &_, rr: &_| dns_question_matches_cname_or_dname(q, rr, None);
    assert_eq!(matches(&q, &cname), Ok(true));
    assert_eq!(
        matches(&q, &alias(DNS_TYPE_DNAME, "example.com", "")),
        Ok(true)
    );
    assert_eq!(matches(&q, &a("www.example.com")), Ok(false));

    // Refused if the question has a CNAME.
    let q = question(&[
        (DNS_TYPE_CNAME, "example.com"),
        (DNS_TYPE_A, "www.example.com"),
    ]);
    assert_eq!(matches(&q, &cname), Ok(false));
}

#[test]
fn dns_question_is_valid_for_query_() {
    for (keys, expected) in [
        (&[][..], false),
        (&[(DNS_TYPE_A, "www.example.com")], true),
        (&[(DNS_TYPE_OPT, "www.example.com")], false),
        (
            &[
                (DNS_TYPE_A, "www.example.com"),
                (DNS_TYPE_AAAA, "www.EXAMPLE.com"),
            ],
            true,
        ),
        (
            &[
                (DNS_TYPE_A, "www.example.com"),
                (DNS_TYPE_AAAA, "www.example.org"),
            ],
            false,
        ),
    ] {
        assert_eq!(
            dns_question_is_valid_for_query(&question(keys)),
            Ok(expected),
            "{keys:?}"
        );
    }
    assert_eq!(
        dns_question_is_valid_for_query(&DnsQuestion::default()),
        Ok(false)
    );
}

#[test]
fn dns_question_is_equal_() {
    #[track_caller]
    fn equal(a: &DnsQuestion, b: &DnsQuestion, expected: bool) {
        assert_eq!(dns_question_is_equal(a, b), Ok(expected));
        assert_eq!(dns_question_is_equal(b, a), Ok(expected));
    }
    let null = DnsQuestion::default();
    let (a, b) = (dns_question_new(0), dns_question_new(0));
    equal(&null, &null, true);
    equal(&a, &null, true);
    equal(&a, &a, true);
    equal(&a, &b, true);

    let a = address(libc::AF_INET, "www.example.com");
    equal(&a, &null, false);
    equal(&a, &a, true);
    equal(&a, &b, false);
    equal(&a, &address(libc::AF_INET, "www.EXAMPLE.com"), true);
    equal(&a, &address(libc::AF_INET, "www.EXAMPLE.org"), false);
    equal(&a, &address(libc::AF_INET6, "www.example.com"), false);

    let b = question(&[
        (DNS_TYPE_A, "www.example.com"),
        (DNS_TYPE_AAAA, "www.example.com"),
    ]);
    equal(&a, &b, false);
    let a = question(&[
        (DNS_TYPE_AAAA, "www.example.com"),
        (DNS_TYPE_A, "www.example.com"),
    ]);
    equal(&a, &b, true);
}

#[test]
fn dns_question_cname_redirect_() {
    let redirect = |q: &DnsQuestion, rr| dns_question_cname_redirect(q, rr).unwrap();
    let is = |q: Option<DnsQuestion>, expected: &DnsQuestion| {
        assert_eq!(dns_question_is_equal(&q.unwrap(), expected), Ok(true));
    };

    let rr = alias(DNS_TYPE_CNAME, "www.example.com", "example.com");
    let expected = address(libc::AF_INET, "example.com");
    assert!(redirect(&DnsQuestion::default(), &rr).is_none());
    assert!(redirect(&dns_question_new(0), &rr).is_none());
    is(
        redirect(&address(libc::AF_INET, "www.example.com"), &rr),
        &expected,
    );
    assert!(redirect(&address(libc::AF_INET, "example.com"), &rr).is_none());
    // Whether the CNAME is for the name of the question is not looked at.
    is(
        redirect(&address(libc::AF_INET, "mail.example.com"), &rr),
        &expected,
    );
    is(
        redirect(&address(libc::AF_INET, "www.example.org"), &rr),
        &expected,
    );

    let rr = alias(DNS_TYPE_DNAME, "example.com", "v2.example.com");
    is(
        redirect(&address(libc::AF_INET, "www.example.com"), &rr),
        &address(libc::AF_INET, "www.v2.example.com"),
    );
    let q = question(&[
        (DNS_TYPE_A, "www.example.com"),
        (DNS_TYPE_A, "mail.example.com"),
    ]);
    has(
        &redirect(&q, &rr).unwrap(),
        &[
            (DNS_TYPE_A, "www.v2.example.com"),
            (DNS_TYPE_A, "mail.v2.example.com"),
        ],
    );
}

#[test]
fn dns_question_dump_() {
    let q = question(&[DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_TXT].map(|t| (t, "www.example.com")));
    assert_eq!(dns_question_size(&q), 3);
    let mut buf = Vec::new();
    dns_question_dump(&q, &mut buf).unwrap();
    assert_eq!(
        String::from_utf8(buf).unwrap(),
        "\twww.example.com IN A\n\twww.example.com IN AAAA\n\twww.example.com IN TXT\n"
    );
}

#[test]
fn dns_question_first_name_() {
    assert_eq!(dns_question_first_name(&DnsQuestion::default()), None);
    assert_eq!(dns_question_first_name(&dns_question_new(0)), None);
    let q = question(&[
        (DNS_TYPE_A, "www.example.com"),
        (DNS_TYPE_A, "mail.example.com"),
    ]);
    assert_eq!(dns_question_first_name(&q), Some("www.example.com"));
}

#[test]
fn dns_question_merge_empty_first() {
    let merge = |a, b| dns_question_merge(a, b).unwrap();
    let null = DnsQuestion::default();
    let (a, b) = (dns_question_new(0), dns_question_new(0));
    assert!(merge(&null, &null).is_empty() && merge(&null, &a).is_empty());
    for other in [&null, &a, &b] {
        assert!(merge(&a, other).is_same(&a));
    }

    let a = address(libc::AF_INET, "www.example.com");
    for other in [&null, &a, &b] {
        assert!(merge(&a, other).is_same(&a) && merge(other, &a).is_same(&a));
    }

    let b = question(&[
        (DNS_TYPE_AAAA, "www.example.com"),
        (DNS_TYPE_TXT, "www.example.com"),
    ]);
    let types: Vec<_> = merge(&a, &b).keys().map(|k| k.type_).collect();
    assert_eq!(types, [DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_TXT]);
}

/// Not in upstream's test.
#[test]
fn json() {
    let parse = |s: &str| {
        let mut q = DnsQuestion::default();
        let v = json::parse(s, json::ParseFlags::empty()).unwrap();
        dns_json_dispatch_question("question", &v, DispatchFlags::empty(), &mut q).map(|()| q)
    };
    let q =
        parse(r#"[{"key":{"type":1,"name":"foo"}},{"key":{"class":1,"type":1,"name":"FOO."}}]"#);
    has(&q.unwrap(), &[(DNS_TYPE_A, "foo")]);
    assert!(parse("[]").unwrap().is_empty());
    for (invalid, e) in [
        ("1", Errno::EINVAL),
        (r#"[{"key":{"type":1}}]"#, Errno::EINVAL),
        (r#"[{"key":{"type":1,"name":"a..b"}}]"#, Errno::EINVAL),
        ("[{}]", Errno::ENXIO),
        ("[1]", Errno::EINVAL),
    ] {
        assert_eq!(parse(invalid).err(), Some(e), "{invalid}");
    }
    let many = |n| {
        let keys = vec![r#"{"key":{"type":1,"name":"foo"}}"#; n].join(",");
        parse(&format!("[{keys}]"))
    };
    has(&many(128).unwrap(), &[(DNS_TYPE_A, "foo")]);
    assert_eq!(many(129).err(), Some(Errno::E2BIG));
}
