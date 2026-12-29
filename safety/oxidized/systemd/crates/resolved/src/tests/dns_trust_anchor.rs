//! There is no upstream test for this file.

use std::fs;

use super::*;
use crate::dns_dnssec::tests::{Zone, answer};
use crate::dns_dnssec_crypto::active_tests::skip;

/// The trust anchors with these files.
fn load(test: &str, files: &[(&str, &str)]) -> DnsTrustAnchor {
    let dir = std::env::temp_dir().join(format!("trust-anchor-{test}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for (name, contents) in files {
        fs::write(dir.join(name), contents).unwrap();
    }
    let mut d = DnsTrustAnchor::default();
    load_from(&mut d, &[dir.to_str().unwrap().into()]).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    d
}

fn lookup(d: &DnsTrustAnchor, type_: u16, name: &str) -> Vec<String> {
    let key = DnsResourceKey::new(DNS_CLASS_IN, type_, name);
    let answer = dns_trust_anchor_lookup_positive(d, &key).unwrap();
    let answer = answer.iter().flatten();
    answer.map(|item| item.rr.to_string()).collect()
}

const ROOT: [&str; 2] = [
    ". IN DS 20326 8 2 e06d44b80b8f1d39a95c0b0d7c65d08458e880409bbc683457104237c7f8ec8d",
    ". IN DS 38696 8 2 683d2d0acb8c9b712a1948b27f741219298d0a450d612c483af444a4c0fb2b16",
];

#[test]
fn builtin() {
    let mut d = load("builtin", &[]);
    assert_eq!(lookup(&d, DNS_TYPE_DS, "."), ROOT);
    assert_eq!(lookup(&d, DNS_TYPE_DS, ""), ROOT);
    assert!(lookup(&d, DNS_TYPE_DNSKEY, ".").is_empty());
    assert!(lookup(&d, DNS_TYPE_A, ".").is_empty());

    for (name, negative) in [
        ("local", true),
        ("Foo.LOCAL.", true),
        ("3.2.168.192.in-addr.arpa", true),
        ("169.192.in-addr.arpa", false),
        ("home.arpa", true),
        ("arpa", false),
        ("example.com", false),
        (".", false),
    ] {
        let r = dns_trust_anchor_lookup_negative(&d, name);
        assert_eq!(r, Ok(negative), "{name}");
    }
    assert_eq!(
        dns_trust_anchor_lookup_negative(&d, "foo..bar"),
        Err(Errno::EINVAL)
    );

    dns_trust_anchor_flush(&mut d);
    assert!(lookup(&d, DNS_TYPE_DS, ".").is_empty());
    assert_eq!(dns_trust_anchor_lookup_negative(&d, "local"), Ok(false));
}

#[test]
fn files() {
    let d = load(
        "files",
        &[
            (
                "a.positive",
                "; a comment\n\n\
                 example.com IN DS 1234 RSASHA256 SHA-256 AABB\n\
                 \t\"example.com\" in ds 5 13 2   cc dd\n\
                 example.org IN DNSKEY 257 3 8 AAEC Aw==\n\
                 LOCAL IN DS 1 8 2 00\n",
            ),
            (
                "invalid.positive",
                "a..b IN DS 1 8 2 00\n\
                 a IN\n\
                 a CH DS 1 8 2 00\n\
                 a IN A 1.2.3.4\n\
                 a IN DS 1 8\n\
                 a IN DS 65536 8 2 00\n\
                 a IN DS 1 256 2 00\n\
                 a IN DS 1 8 FOO 00\n\
                 a IN DS 1 8 2\n\
                 a IN DS 1 8 2 0x\n\
                 a IN DNSKEY 257 3\n\
                 a IN DNSKEY 257 4 8 AAEC\n\
                 a IN DNSKEY x 3 8 AAEC\n\
                 a IN DNSKEY 1 3 8 AAEC\n\
                 a IN DNSKEY 385 3 8 AAEC\n\
                 a IN DNSKEY 257 3 FOO AAEC\n\
                 a IN DNSKEY 257 3 8\n\
                 a IN DNSKEY 257 3 8 A\n",
            ),
            ("a.negative", ";\nfoo.example.com\nb.example.net c\n x..y\n"),
            ("a.conf", "a IN DS 1 8 2 00\n"),
        ],
    );
    assert_eq!(
        lookup(&d, DNS_TYPE_DS, "EXAMPLE.com"),
        [
            "example.com IN DS 1234 8 2 aabb",
            "example.com IN DS 5 13 2 ccdd"
        ]
    );
    let key = lookup(&d, DNS_TYPE_DNSKEY, "example.org");
    assert_eq!(key.len(), 1);
    assert!(key[0].starts_with("example.org IN DNSKEY 257 3 RSASHA256 AAECAw=="));
    for type_ in [DNS_TYPE_DS, DNS_TYPE_DNSKEY] {
        assert!(lookup(&d, type_, "a").is_empty());
    }
    assert_eq!(lookup(&d, DNS_TYPE_DS, "."), ROOT);

    // Those that are built in are not used if there is one in a file.
    for (name, negative) in [
        ("foo.example.com", true),
        ("a.foo.example.com", true),
        ("example.com", false),
        ("home.arpa", false),
        ("b.example.net", false),
    ] {
        let r = dns_trust_anchor_lookup_negative(&d, name);
        assert_eq!(r, Ok(negative), "{name}");
    }

    // A positive one takes the place of what is built in.
    let d = load(
        "override",
        &[("a.positive", ". IN DS 1 8 2 00\nLOCAL IN DS 1 8 2 00\n")],
    );
    assert_eq!(lookup(&d, DNS_TYPE_DS, "."), [". IN DS 1 8 2 00"]);
    assert_eq!(dns_trust_anchor_lookup_negative(&d, "a.local"), Ok(false));
    assert_eq!(dns_trust_anchor_lookup_negative(&d, "a.test"), Ok(true));
}

/// The key as it was before it was revoked.
fn unrevoked(rr: &Rc<DnsResourceRecord>) -> Rc<DnsResourceRecord> {
    let mut rr = (**rr).clone();
    let DnsRData::Dnskey(d) = &mut rr.rdata else {
        unreachable!()
    };
    d.flags &= !DNSKEY_FLAG_REVOKE;
    Rc::new(rr)
}

#[test]
fn revoked() {
    if skip() {
        return;
    }
    let zone = Zone::new("example.com", 257 | DNSKEY_FLAG_REVOKE);
    let other = Zone::new("example.com", 257);
    let (dnskey, ds) = (&zone.dnskey, zone.ds());
    let key = unrevoked(dnskey);

    let anchor = |rrs: &[&Rc<DnsResourceRecord>]| {
        let mut d = DnsTrustAnchor::default();
        for rr in rrs {
            let a = d.positive_by_key.entry(rr.key.clone()).or_default();
            dns_answer_add(a, rr, 0, DnsAnswerFlags::AUTHENTICATED, None).unwrap();
        }
        d
    };
    let rrs = answer(&[dnskey, &zone.sign(&[dnskey])]);

    // Both the key and the DS record are removed, those of another key stay.
    let mut d = anchor(&[&key, &other.dnskey, &ds]);
    assert_eq!(dns_trust_anchor_is_revoked(&d, &key), Ok(false));
    assert_eq!(
        dns_trust_anchor_check_revoked(&mut d, dnskey, &rrs),
        Ok(true)
    );
    assert_eq!(
        lookup(&d, DNS_TYPE_DNSKEY, "example.com"),
        [other.dnskey.to_string()]
    );
    assert!(lookup(&d, DNS_TYPE_DS, "example.com").is_empty());
    for (rr, revoked) in [(&key, true), (&ds, true), (&other.dnskey, false)] {
        assert_eq!(dns_trust_anchor_is_revoked(&d, rr), Ok(revoked));
    }

    // Not if the key is not revoked, is of a domain that we do not know, or is not signed by itself.
    let mut d = anchor(&[&key, &ds]);
    let mut check = |dnskey, rrs: &[&Rc<DnsResourceRecord>]| {
        dns_trust_anchor_check_revoked(&mut d, dnskey, &answer(rrs))
    };
    assert_eq!(check(&key, &[&key, &zone.sign(&[&key])]), Ok(false));
    let org = Zone::new("example.org", 257 | DNSKEY_FLAG_REVOKE);
    assert_eq!(
        check(&org.dnskey, &[&org.dnskey, &org.sign(&[&org.dnskey])]),
        Ok(false)
    );
    assert_eq!(check(dnskey, &[dnskey]), Ok(false));
    assert_eq!(check(dnskey, &[dnskey, &other.sign(&[dnskey])]), Ok(false));
    assert_eq!(check(&ds, &[&ds]), Ok(false));
    assert_eq!(lookup(&d, DNS_TYPE_DS, "example.com").len(), 1);
}
