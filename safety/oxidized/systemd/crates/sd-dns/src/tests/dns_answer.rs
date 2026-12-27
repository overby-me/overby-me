//! Upstream's test-dns-answer.c

use std::net::Ipv4Addr;

use super::*;
use crate::dns_type::{DNS_CLASS_ANY, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_ANY, DNS_TYPE_TXT};

const NONE: DnsAnswerFlags = DnsAnswerFlags::empty();
const CACHEABLE: DnsAnswerFlags = DnsAnswerFlags::CACHEABLE;
const HOSTS: [&str; 3] = ["a.example.com", "b.example.com", "c.example.com"];

fn key(class: u16, type_: u16, name: &str) -> Rc<DnsResourceKey> {
    dns_resource_key_new(class, type_, name)
}

fn a_key(name: &str) -> Rc<DnsResourceKey> {
    key(DNS_CLASS_IN, DNS_TYPE_A, name)
}

fn rr(type_: u16, name: &str, ttl: u32, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    let rr = DnsResourceRecord::new(key(DNS_CLASS_IN, type_, name), rdata);
    rr.ttl.set(ttl);
    Rc::new(rr)
}

fn a(name: &str, ttl: u32, address: u32) -> Rc<DnsResourceRecord> {
    let address = Ipv4Addr::from_bits(address);
    rr(DNS_TYPE_A, name, ttl, DnsRData::A(address))
}

fn alias(type_: u16, name: &str, ttl: u32, target: &str) -> Rc<DnsResourceRecord> {
    rr(type_, name, ttl, DnsRData::Ptr(target.into()))
}

fn matches(answer: &DnsAnswer, key: &DnsResourceKey) -> bool {
    dns_answer_match_key(answer, key).unwrap().is_some()
}

fn add(answer: &mut DnsAnswer, rr: &Rc<DnsResourceRecord>, ifindex: i32, flags: DnsAnswerFlags) {
    assert!(dns_answer_add(answer, rr, ifindex, flags, None).unwrap());
}

fn dump(answer: &DnsAnswer) -> String {
    let mut f = Vec::new();
    dns_answer_dump(answer, &mut f).unwrap();
    String::from_utf8(f).unwrap()
}

#[test]
fn add_a() {
    let mut answer = dns_answer_new(0);
    let rr = a("www.example.com", 0, 0xc0a8017f);
    add(&mut answer, &rr, 1, CACHEABLE);
    assert!(dns_answer_contains(&answer, &rr));
}

#[test]
fn match_key_single() {
    let mut answer = dns_answer_new(0);
    let rr = a("www.example.com", 0, 0xc0a8017f);
    add(&mut answer, &rr, 1, CACHEABLE);
    assert_eq!(dns_answer_size(&answer), 1);

    assert_eq!(dns_answer_match_key(&answer, &rr.key), Ok(Some(CACHEABLE)));
    for (key, expect) in [
        (key(DNS_CLASS_ANY, DNS_TYPE_A, "www.example.com"), true),
        (key(DNS_CLASS_IN, DNS_TYPE_ANY, "www.example.com"), true),
        (key(DNS_CLASS_IN, DNS_TYPE_CNAME, "www.example.com"), false),
        (a_key("WWW.EXAMPLE.COM"), true),
        (a_key("example.com"), false),
    ] {
        assert_eq!(matches(&answer, &key), expect, "{key}");
    }
    assert_eq!(
        dns_answer_match_key(&answer, &a_key("www.\\example.com")),
        Err(Errno::EINVAL)
    );
}

#[test]
fn match_key_multiple() {
    use DnsAnswerFlags as F;

    let mut answer = dns_answer_new(0);
    add(
        &mut answer,
        &rr(
            DNS_TYPE_TXT,
            "www.example.com",
            0,
            DnsRData::Txt(Vec::new()),
        ),
        1,
        F::SECTION_ANSWER | F::AUTHENTICATED,
    );
    add(
        &mut answer,
        &a("www.example.com", 0, 0xc0a8017f),
        1,
        F::SECTION_ANSWER | F::CACHEABLE,
    );
    assert_eq!(dns_answer_size(&answer), 2);

    assert_eq!(
        dns_answer_match_key(&answer, &a_key("www.example.com")),
        Ok(Some(F::SECTION_ANSWER | F::CACHEABLE))
    );
    assert_eq!(
        dns_answer_match_key(&answer, &key(DNS_CLASS_IN, DNS_TYPE_ANY, "www.example.com")),
        Ok(Some(F::SECTION_ANSWER))
    );
}

#[test]
fn find_soa() {
    let mut answer = dns_answer_new(0);
    let find = |answer: &DnsAnswer, key: &DnsResourceKey| {
        let soa = dns_answer_find_soa(answer, key)?;
        Ok(soa.map(|(rr, flags)| (rr.key.to_string(), flags)))
    };
    assert_eq!(find(&answer, &a_key("www.example.com")), Ok(None));

    assert_eq!(
        dns_answer_add_soa(&mut answer, "example.com", 3600, 1),
        Ok(true)
    );
    let soa = key(DNS_CLASS_IN, DNS_TYPE_SOA, "example.com");
    let found = Ok(Some((soa.to_string(), DnsAnswerFlags::AUTHENTICATED)));

    for (key, expect) in [
        // It is not its own SOA.
        (soa, Ok(None)),
        (a_key("www.example.com"), found.clone()),
        (a_key("foo.www.example.com"), found),
        (a_key("fooexample.com"), Ok(None)),
        (a_key("com"), Ok(None)),
        (a_key("www.\\example.com"), Err(Errno::EINVAL)),
    ] {
        assert_eq!(find(&answer, &key), expect, "{key}");
    }
}

#[test]
fn find_soa_multi() {
    let mut answer = dns_answer_new(0);
    for zone in ["example.com", "example.org"] {
        assert_eq!(dns_answer_add_soa(&mut answer, zone, 3600, 1), Ok(true));
    }
    for zone in ["example.com", "example.org"] {
        let (rr, flags) = dns_answer_find_soa(&answer, &a_key(&format!("www.{zone}")))
            .unwrap()
            .unwrap();
        assert_eq!(flags, DnsAnswerFlags::AUTHENTICATED);
        let key = key(DNS_CLASS_IN, DNS_TYPE_SOA, zone);
        assert_eq!(dns_resource_key_equal(&rr.key, &key), Ok(true));
    }
}

#[test]
fn merge() {
    let mut a = dns_answer_new(0);
    assert!(dns_answer_merge(&a, &a).unwrap().is_same(&a));

    let mut b = dns_answer_new(0);
    assert_eq!(dns_answer_add_soa(&mut b, "example.com", 3600, 1), Ok(true));
    assert!(dns_answer_merge(&a, &b).unwrap().is_same(&b));
    assert!(dns_answer_merge(&b, &a).unwrap().is_same(&b));

    let rr_a = super::tests::a("a.example.com", 0, 0xc0a8017f);
    let rr_b = super::tests::a("b.example.com", 0, 0xc0a80180);
    add(&mut a, &rr_a, 1, CACHEABLE);
    add(&mut b, &rr_b, 1, CACHEABLE);

    let ret = dns_answer_merge(&a, &b).unwrap();
    assert!(!ret.is_same(&a) && !ret.is_same(&b));

    assert!(matches(&a, &rr_a.key) && !matches(&a, &rr_b.key));
    assert!(!matches(&b, &rr_a.key) && matches(&b, &rr_b.key));
    assert!(matches(&ret, &rr_a.key) && matches(&ret, &rr_b.key));
}

#[test]
fn extend() {
    let (mut a, mut b) = (dns_answer_new(0), dns_answer_new(0));
    let rr_a = super::tests::a("a.example.com", 0, 0xc0a8017f);
    let rr_b = super::tests::a("b.example.com", 0, 0xc0a80180);
    add(&mut a, &rr_a, 1, CACHEABLE);
    add(&mut b, &rr_b, 1, CACHEABLE);

    dns_answer_extend(&mut a, &b).unwrap();
    assert!(!a.is_same(&b));
    assert!(matches(&a, &rr_a.key) && matches(&a, &rr_b.key));
}

fn prepare_answer() -> DnsAnswer {
    let mut answer = dns_answer_new(0);
    for h in HOSTS {
        add(&mut answer, &a(h, 0, 0xc0a8017f), 1, CACHEABLE);
    }
    answer
}

#[test]
fn remove_by_key() {
    let mut answer = prepare_answer();
    for key in [
        key(DNS_CLASS_ANY, DNS_TYPE_A, "b.example.com"),
        key(DNS_CLASS_IN, DNS_TYPE_AAAA, "b.example.com"),
        a_key("z.example.com"),
    ] {
        assert_eq!(dns_answer_remove_by_key(&mut answer, &key), Ok(false));
        assert_eq!(dns_answer_size(&answer), 3);
    }

    for (n, h) in [2, 1, 0].into_iter().zip(HOSTS) {
        let key = a_key(h);
        assert!(matches(&answer, &key));
        assert_eq!(dns_answer_remove_by_key(&mut answer, &key), Ok(true));
        assert_eq!(dns_answer_size(&answer), n);

        assert!(!matches(&answer, &key));
        assert_eq!(dns_answer_remove_by_key(&mut answer, &key), Ok(false));
        assert_eq!(dns_answer_size(&answer), n);
    }
    assert!(answer.is_null());
}

#[test]
fn remove_by_rr() {
    let mut answer = prepare_answer();
    for (n, h) in [2, 1, 0].into_iter().zip(HOSTS) {
        assert!(matches(&answer, &a_key(h)));

        let other = a(h, 0, 0x01020304);
        assert_eq!(dns_answer_remove_by_rr(&mut answer, &other), Ok(false));
        assert_eq!(dns_answer_size(&answer), n + 1);

        let same = a(h, 0, 0xc0a8017f);
        assert_eq!(dns_answer_remove_by_rr(&mut answer, &same), Ok(true));
        assert_eq!(dns_answer_size(&answer), n);

        assert!(!matches(&answer, &a_key(h)));
    }
    assert!(answer.is_null());
}

#[test]
fn remove_shared() {
    let mut answer = prepare_answer();
    let alias = answer.clone();
    assert!(alias.is_same(&answer));

    let rr = a("b.example.com", 0, 0xc0a8017f);
    assert_eq!(dns_answer_remove_by_rr(&mut answer, &rr), Ok(true));
    assert_eq!((answer.len(), alias.len()), (2, 3));
    assert!(!dns_answer_contains(&answer, &rr));
    assert!(dns_answer_contains(&alias, &rr));
}

#[test]
fn remove_by_answer_keys() {
    let (mut a, mut b) = (prepare_answer(), prepare_answer());
    dns_answer_remove_by_answer_keys(&mut a, &b).unwrap();
    assert!(a.is_null());

    a = prepare_answer();
    assert_eq!(
        dns_answer_remove_by_key(&mut b, &a_key("b.example.com")),
        Ok(true)
    );
    assert_eq!((a.len(), b.len()), (3, 2));

    dns_answer_remove_by_answer_keys(&mut a, &b).unwrap();
    assert_eq!((a.len(), b.len()), (1, 2));
    assert_eq!(HOSTS.map(|h| matches(&a, &a_key(h))), [false, true, false]);
}

#[test]
fn copy_by_key() {
    let (mut source, mut target) = (dns_answer_new(0), dns_answer_new(0));
    add(
        &mut source,
        &a("a.example.com", 0, 0xc0a8017f),
        1,
        CACHEABLE,
    );

    for key in [
        key(DNS_CLASS_ANY, DNS_TYPE_A, "a.example.com"),
        key(DNS_CLASS_IN, DNS_TYPE_AAAA, "a.example.com"),
        a_key("b.example.com"),
    ] {
        dns_answer_copy_by_key(&mut target, &source, &key, NONE, None).unwrap();
        assert_eq!(dns_answer_size(&target), 0);
    }

    let key = a_key("a.example.com");
    dns_answer_copy_by_key(&mut target, &source, &key, NONE, None).unwrap();
    assert_eq!(dns_answer_size(&target), 1);
    assert!(matches(&target, &key));

    // Another record with the same key, and what is there already is not copied twice.
    add(
        &mut source,
        &a("a.example.com", 0, 0x7f000001),
        1,
        CACHEABLE,
    );
    dns_answer_copy_by_key(&mut target, &source, &key, NONE, None).unwrap();
    assert_eq!(dns_answer_size(&target), 2);
    assert!(matches(&target, &key));

    target = DnsAnswer::default();
    dns_answer_copy_by_key(&mut target, &source, &key, NONE, None).unwrap();
    assert_eq!(dns_answer_size(&target), 2);
    assert!(matches(&target, &key));

    add(
        &mut source,
        &a("b.example.com", 0, 0x7f000001),
        1,
        CACHEABLE,
    );
    let key = a_key("b.example.com");
    dns_answer_copy_by_key(
        &mut target,
        &source,
        &key,
        DnsAnswerFlags::SECTION_ANSWER,
        None,
    )
    .unwrap();
    assert_eq!(dns_answer_size(&target), 3);
    assert_eq!(
        dns_answer_match_key(&target, &key),
        Ok(Some(CACHEABLE | DnsAnswerFlags::SECTION_ANSWER))
    );
}

#[test]
fn move_by_key() {
    let (mut source, mut target) = (dns_answer_new(0), dns_answer_new(0));
    add(
        &mut source,
        &a("a.example.com", 0, 0xc0a8017f),
        1,
        CACHEABLE,
    );

    for key in [
        key(DNS_CLASS_ANY, DNS_TYPE_A, "a.example.com"),
        key(DNS_CLASS_IN, DNS_TYPE_AAAA, "a.example.com"),
        a_key("b.example.com"),
    ] {
        assert_eq!(
            dns_answer_move_by_key(&mut target, &mut source, &key, NONE, None),
            Ok(false)
        );
        assert_eq!((source.len(), target.len()), (1, 0));
    }

    let key = a_key("a.example.com");
    assert_eq!(
        dns_answer_move_by_key(&mut target, &mut source, &key, NONE, None),
        Ok(true)
    );
    assert!(source.is_null());
    assert_eq!(dns_answer_size(&target), 1);
    assert!(matches(&target, &key));

    source = std::mem::take(&mut target);
    add(
        &mut source,
        &a("b.example.com", 0, 0x7f000001),
        1,
        CACHEABLE,
    );
    assert_eq!(
        dns_answer_move_by_key(&mut target, &mut source, &key, NONE, None),
        Ok(true)
    );
    assert_eq!((source.len(), target.len()), (1, 1));
    assert!(!matches(&source, &key) && matches(&target, &key));

    assert_eq!(
        dns_answer_move_by_key(&mut source, &mut target, &key, NONE, None),
        Ok(true)
    );
    assert_eq!((source.len(), target.len()), (2, 0));

    add(
        &mut source,
        &a("a.example.com", 0, 0xc0a80180),
        1,
        CACHEABLE,
    );
    assert_eq!(
        dns_answer_move_by_key(&mut target, &mut source, &key, NONE, None),
        Ok(true)
    );
    assert_eq!((source.len(), target.len()), (1, 2));
    assert!(!matches(&source, &key) && matches(&target, &key));
}

#[test]
fn has_dname_for_cname() {
    let has = |dname: Option<&str>, cname: &DnsResourceRecord| {
        let mut answer = dns_answer_new(0);
        if let Some(dname) = dname {
            let dname = alias(DNS_TYPE_DNAME, "example.com", 0, dname);
            add(&mut answer, &dname, 1, CACHEABLE);
        }
        dns_answer_has_dname_for_cname(&answer, cname)
    };

    let cname = alias(DNS_TYPE_CNAME, "www.example.com", 0, "www.v2.example.com");
    assert_eq!(has(None, &cname), Ok(false));
    // Upstream's test does not look at this case.
    assert_eq!(has(Some("v2.example.com"), &cname), Ok(true));
    // Neither the old suffix nor the new one.
    assert_eq!(has(Some("www.v2.examples.com"), &cname), Ok(false));
    let cname = alias(DNS_TYPE_CNAME, "www.example.com", 0, "www.v3.example.com");
    assert_eq!(has(Some("www.v2.example.com"), &cname), Ok(false));

    let a = a("www.example.com", 0, 0xc0a8017f);
    assert_eq!(has(Some("www.v2.example.com"), &a), Ok(false));
}

#[test]
fn dump_flags() {
    use DnsAnswerFlags as F;

    let mut answer = dns_answer_new(0);
    add(
        &mut answer,
        &a("a.example.com", 1200, 0xc0a8017f),
        1,
        F::CACHEABLE | F::SECTION_ADDITIONAL,
    );
    add(&mut answer, &a("b.example.com", 2400, 0xc0a80180), 2, NONE);
    add(
        &mut answer,
        &a("c.example.com", 3600, 0xc0a80181),
        3,
        F::AUTHENTICATED | F::SHARED_OWNER | F::SECTION_AUTHORITY | F::CACHE_FLUSH,
    );
    add(
        &mut answer,
        &alias(DNS_TYPE_CNAME, "d.example.com", 4800, "www.example.com"),
        4,
        F::GOODBYE | F::SECTION_ANSWER,
    );
    assert_eq!(dns_answer_size(&answer), 4);

    assert_eq!(
        dump(&answer),
        "\ta.example.com IN A 192.168.1.127\t; ttl=1200 ifindex=1 cacheable section-additional\n\
         \tb.example.com IN A 192.168.1.128\t; ttl=2400 ifindex=2\n\
         \tc.example.com IN A 192.168.1.129\t; ttl=3600 ifindex=3 authenticated shared-owner cache-flush section-authority\n\
         \td.example.com IN CNAME www.example.com\t; ttl=4800 ifindex=4 goodbye section-answer\n"
    );
}

#[test]
fn order_by_scope() {
    let mut answer = dns_answer_new(0);
    for (i, (host, address)) in HOSTS
        .into_iter()
        .zip([0xa9fe0100, 0xc0a80404, 0xa9fefeff])
        .enumerate()
    {
        add(
            &mut answer,
            &a(host, 3600, address),
            i as i32 + 1,
            CACHEABLE,
        );
    }

    dns_answer_order_by_scope(&mut answer, true);
    assert_eq!(
        dump(&answer),
        "\ta.example.com IN A 169.254.1.0\t; ttl=3600 ifindex=1 cacheable\n\
         \tc.example.com IN A 169.254.254.255\t; ttl=3600 ifindex=3 cacheable\n\
         \tb.example.com IN A 192.168.4.4\t; ttl=3600 ifindex=2 cacheable\n"
    );

    dns_answer_order_by_scope(&mut answer, false);
    assert_eq!(
        dump(&answer),
        "\tb.example.com IN A 192.168.4.4\t; ttl=3600 ifindex=2 cacheable\n\
         \ta.example.com IN A 169.254.1.0\t; ttl=3600 ifindex=1 cacheable\n\
         \tc.example.com IN A 169.254.254.255\t; ttl=3600 ifindex=3 cacheable\n"
    );
}

/// What follows is not in upstream's test.
#[test]
fn add_again() {
    let mut answer = dns_answer_new(0);
    let sig = |ttl| a("signature", ttl, 1);
    let flags = DnsAnswerFlags::AUTHENTICATED;
    let (short, long) = (a("foo", 10, 1), a("FOO", 20, 1));
    assert_eq!(
        dns_answer_add(&mut answer, &short, 1, NONE, Some(&sig(1))),
        Ok(true)
    );
    add(&mut answer, &a("foo", 10, 1), 2, NONE);

    // The one that lives longer wins, in the place of the other one, and the flags are merged.
    assert_eq!(
        dns_answer_add(&mut answer, &long, 1, flags, Some(&sig(2))),
        Ok(false)
    );
    assert_eq!(
        dns_answer_add(&mut answer, &short, 1, NONE, None),
        Ok(false)
    );
    assert_eq!(answer.len(), 2);
    let first = answer.iter().next().unwrap();
    assert!(Rc::ptr_eq(&first.rr, &long) && first.flags == flags);
    assert_eq!(first.rrsig.as_ref().unwrap().ttl.get(), 2);

    // A goodbye is merged too, unless one of both says not to.
    let bye = a("foo", 0, 1);
    assert_eq!(dns_answer_add(&mut answer, &bye, 1, NONE, None), Ok(false));
    let refuse = DnsAnswerFlags::REFUSE_TTL_NO_MATCH;
    assert_eq!(
        dns_answer_add(&mut answer, &bye, 1, refuse, None),
        Err(Errno::EINVAL)
    );
    assert_eq!(dns_answer_min_ttl(&answer), 10);
}

#[test]
fn copy_on_write_forgets_until() {
    let mut answer = dns_answer_new(0);
    let until = |answer: &DnsAnswer| answer.iter().map(|i| i.until).collect::<Vec<_>>();
    dns_answer_add_full(&mut answer, &a("foo", 1, 1), 0, NONE, None, 7).unwrap();
    dns_answer_add_full(&mut answer, &a("bar", 1, 1), 0, NONE, None, 8).unwrap();
    assert_eq!(until(&answer), [7, 8]);

    let other = answer.clone();
    dns_answer_add_full(&mut answer, &a("baz", 1, 1), 0, NONE, None, 9).unwrap();
    assert_eq!(until(&answer), [USEC_INFINITY, USEC_INFINITY, 9]);
    assert_eq!(until(&other), [7, 8]);
}

#[test]
fn randomize() {
    let mut answer = dns_answer_new(0);
    for i in 0..100 {
        add(&mut answer, &a("foo", 1, i), 0, NONE);
    }
    let addresses =
        |answer: &DnsAnswer| -> Vec<_> { answer.iter().map(|i| i.rr.address().unwrap()).collect() };
    let before = addresses(&answer);
    dns_answer_randomize(&mut answer);
    let mut after = addresses(&answer);
    assert_ne!(before, after);
    after.sort();
    assert_eq!(before, after);
}
