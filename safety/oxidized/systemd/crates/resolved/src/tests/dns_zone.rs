//! `src/resolve/test-dns-zone.c`

use sd_dns::dns_answer::dns_answer_match_key;
use sd_dns::dns_rr::{DnsRData, dns_resource_record_new_full};
use sd_dns::dns_type::*;

use super::*;
use crate::dns_scope::tests::{ScopeEnv, with_env};
use crate::dns_scope::{DnsScopeOrigin, dns_scope_free, dns_scope_new};
use crate::mdns::tests::make_reply;
use crate::mdns::{MDNS_PORT, mdns_scope_process_reply};

fn with_scope(f: impl FnOnce(&mut Manager, &Rc<DnsScope>)) {
    let mut m = Manager::new_for_test();
    let scope = dns_scope_new(
        &mut m,
        DnsScopeOrigin::Global,
        None,
        None,
        DnsProtocol::Dns,
        AF_INET,
    )
    .unwrap();
    f(&mut m, &scope);
    dns_scope_free(&mut m, &scope);
    assert!(dns_zone_is_empty(&scope.zone));
    assert!(m.dns_scopes.is_empty());
}

fn new_rr(class: u16, type_: u16, name: &str) -> Rc<DnsResourceRecord> {
    let rdata = match type_ {
        DNS_TYPE_AAAA => DnsRData::Aaaa(Ipv6Addr::UNSPECIFIED),
        DNS_TYPE_CNAME => DnsRData::Ptr("www.example.com".into()),
        DNS_TYPE_NS => DnsRData::Ptr("ns1.app.example.com".into()),
        _ => DnsRData::A(Ipv4Addr::UNSPECIFIED),
    };
    dns_resource_record_new_full(class, type_, name, rdata)
}

fn a_rr(address: u32) -> Rc<DnsResourceRecord> {
    let rdata = DnsRData::A(Ipv4Addr::from(address));
    dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com", rdata)
}

fn put(m: &mut Manager, s: &Rc<DnsScope>, rr: &Rc<DnsResourceRecord>) -> Result {
    dns_zone_put(m, &s.zone, s, rr, false)
}

#[test]
fn dns_zone_put_simple() {
    with_scope(|m, scope| {
        let zone = &scope.zone;
        let rr = new_rr(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");

        assert!(dns_zone_is_empty(zone));

        put(m, scope, &rr).unwrap();

        assert!(!dns_zone_is_empty(zone));

        let item = dns_zone_get(zone, &rr).unwrap();
        assert_eq!(item.state.get(), DnsZoneItemState::Established);
    });
}

#[test]
fn dns_zone_put_any_class_is_invalid() {
    with_scope(|m, scope| {
        let rr = new_rr(DNS_CLASS_ANY, DNS_TYPE_A, "www.example.com");

        assert_eq!(put(m, scope, &rr), Err(Errno::EINVAL));

        assert!(dns_zone_is_empty(&scope.zone));
    });
}

#[test]
fn dns_zone_put_any_type_is_invalid() {
    with_scope(|m, scope| {
        let rr = new_rr(DNS_CLASS_IN, DNS_TYPE_ANY, "www.example.com");

        assert_eq!(put(m, scope, &rr), Err(Errno::EINVAL));

        assert!(dns_zone_is_empty(&scope.zone));
    });
}

#[test]
fn dns_zone_remove_rr_match() {
    with_scope(|m, scope| {
        let zone = &scope.zone;
        let rr_in = a_rr(0xc0a8017f);
        put(m, scope, &rr_in).unwrap();

        let rr_out = a_rr(0xc0a8017f);

        assert!(dns_zone_get(zone, &rr_in).is_some());
        dns_zone_remove_rr(m, zone, Some(&rr_out));
        assert!(dns_zone_get(zone, &rr_in).is_none());
    });
}

#[test]
fn dns_zone_remove_rr_match_one() {
    with_scope(|m, scope| {
        let zone = &scope.zone;
        put(m, scope, &a_rr(0xc0a8017f)).unwrap();

        let rr_in = new_rr(DNS_CLASS_IN, DNS_TYPE_CNAME, "example.com");
        put(m, scope, &rr_in).unwrap();

        let rr_out = a_rr(0xc0a8017f);

        assert!(dns_zone_get(zone, &rr_out).is_some());
        dns_zone_remove_rr(m, zone, Some(&rr_out));
        assert!(dns_zone_get(zone, &rr_out).is_none());
        assert!(dns_zone_get(zone, &rr_in).is_some());
    });
}

#[test]
fn dns_zone_remove_rr_different_payload() {
    with_scope(|m, scope| {
        let zone = &scope.zone;
        let rr_in = a_rr(0xc0a8017f);
        put(m, scope, &rr_in).unwrap();

        let rr_out = a_rr(0xc0a80180);

        assert!(dns_zone_get(zone, &rr_in).is_some());
        dns_zone_remove_rr(m, zone, Some(&rr_out));
        assert!(dns_zone_get(zone, &rr_in).is_some());
    });
}

#[test]
fn dns_zone_remove_rrs_by_key() {
    with_scope(|m, scope| {
        let zone = &scope.zone;
        let rr1 = new_rr(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
        let rr2 = new_rr(DNS_CLASS_IN, DNS_TYPE_AAAA, "www.example.com");
        let rr3 = new_rr(DNS_CLASS_IN, DNS_TYPE_CNAME, "example.com");
        for rr in [&rr1, &rr2, &rr3] {
            put(m, scope, rr).unwrap();
        }

        let mut remove = |type_, name| {
            let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
            super::dns_zone_remove_rrs_by_key(m, zone, &key).unwrap();
        };

        remove(DNS_TYPE_CNAME, "www.example.com");
        assert!(dns_zone_get(zone, &rr3).is_some());

        remove(DNS_TYPE_CNAME, "example.com");
        assert!(dns_zone_get(zone, &rr3).is_none());

        remove(DNS_TYPE_ANY, "www.example.com");
        assert!(dns_zone_get(zone, &rr1).is_none());
        assert!(dns_zone_get(zone, &rr2).is_none());
    });
}

/// Looks up a key in a zone with four records and checks how many records there are in the answer and in `soa`. Keys of the
/// given types and of that name have to be in the answer, or in `soa` if that is not empty.
#[track_caller]
fn check_lookup(type_: u16, name: &str, n_answer: usize, n_soa: usize, contained: &[u16]) {
    with_scope(|m, scope| {
        for (type_, name) in [
            (DNS_TYPE_A, "www.example.com"),
            (DNS_TYPE_AAAA, "www.example.com"),
            (DNS_TYPE_CNAME, "example.com"),
            (DNS_TYPE_NS, "app.example.com"),
        ] {
            put(m, scope, &new_rr(DNS_CLASS_IN, type_, name)).unwrap();
        }

        let qkey = dns_resource_key_new(DNS_CLASS_IN, type_, name);
        let found = dns_zone_lookup(&scope.zone, &qkey, 1).unwrap();
        assert_eq!(found.is_some(), n_answer + n_soa > 0);
        let Some(found) = found else { return };
        assert!(!found.tentative);

        assert_eq!(found.answer.len(), n_answer);
        assert_eq!(found.soa.len(), n_soa);

        let answer = if n_soa > 0 { &found.soa } else { &found.answer };
        for type_ in contained {
            let key = dns_resource_key_new(DNS_CLASS_IN, *type_, name);
            assert!(dns_answer_match_key(answer, &key).unwrap().is_some());
        }
        assert!(answer.iter().all(|i| i.ifindex == 1));
    });
}

#[test]
fn dns_zone_lookup_match_a() {
    check_lookup(DNS_TYPE_A, "www.example.com", 1, 0, &[DNS_TYPE_A]);
}

#[test]
fn dns_zone_lookup_match_cname() {
    check_lookup(DNS_TYPE_CNAME, "example.com", 1, 0, &[DNS_TYPE_CNAME]);
}

#[test]
fn dns_zone_lookup_match_any() {
    let types = [DNS_TYPE_A, DNS_TYPE_AAAA];
    check_lookup(DNS_TYPE_ANY, "www.example.com", 2, 0, &types);
}

#[test]
fn dns_zone_lookup_match_any_apex() {
    check_lookup(DNS_TYPE_ANY, "example.com", 1, 0, &[DNS_TYPE_CNAME]);
}

#[test]
fn dns_zone_lookup_match_nothing() {
    check_lookup(DNS_TYPE_A, "nope.example.com", 0, 0, &[]);
}

#[test]
fn dns_zone_lookup_match_nothing_with_soa() {
    check_lookup(DNS_TYPE_A, "example.com", 0, 1, &[DNS_TYPE_SOA]);
}

// What follows is not in upstream's test.

/// Puts a record into the zone of an mDNS scope, looks at the first packet that asks whether somebody else has it, and hands
/// over to `f`.
fn probe(f: impl FnOnce(&mut ScopeEnv, &Rc<DnsZoneItem>)) {
    with_env(DnsProtocol::Mdns, |env| {
        let scope = env.scope.clone();
        let rdata = DnsRData::A(Ipv4Addr::new(192, 0, 2, 1));
        let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_A, "host.local", rdata);
        dns_zone_put(&mut env.m, &scope.zone, &scope, &rr, true).unwrap();
        let item = dns_zone_get(&scope.zone, &rr).unwrap();
        assert_eq!(item.state.get(), DnsZoneItemState::Probing);

        while !env.has_sent() {
            sd_event::run(&mut env.m, USEC_PER_SEC).unwrap();
        }
        let (p, _) = env.take_sent();
        assert!(!p.qr());
        let question = p.question();
        let key = question.keys().next().unwrap();
        assert_eq!((key.type_, key.name()), (DNS_TYPE_ANY, "host.local"));
        assert_eq!((p.qdcount(), p.ancount(), p.nscount()), (1, 0, 1));
        assert_eq!(p.answer().iter().next().unwrap().rr, rr);

        f(env, &item);
    });
}

#[test]
fn a_record_is_established_if_nobody_objects() {
    probe(|env, item| {
        while item.state.get() == DnsZoneItemState::Probing {
            sd_event::run(&mut env.m, USEC_PER_SEC).unwrap();
        }
        assert_eq!(item.state.get(), DnsZoneItemState::Established);
        assert!(item.probe_transaction.is_none());
        assert!(env.scope.transactions.is_empty());

        // Another record of the name does not have to be probed.
        let scope = env.scope.clone();
        let rdata = DnsRData::Aaaa(Ipv6Addr::LOCALHOST);
        let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_AAAA, "host.local", rdata);
        dns_zone_put(&mut env.m, &scope.zone, &scope, &rr, true).unwrap();
        let item = dns_zone_get(&scope.zone, &rr).unwrap();
        assert_eq!(item.state.get(), DnsZoneItemState::Established);
    });
}

#[test]
fn a_record_is_withdrawn_if_somebody_has_the_name() {
    probe(|env, item| {
        let rdata = DnsRData::A(Ipv4Addr::new(192, 0, 2, 2));
        let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_A, "host.local", rdata);
        rr.ttl.set(120);
        let p = make_reply(&rr, MDNS_PORT);
        let scope = env.scope.clone();
        mdns_scope_process_reply(&mut env.m, &scope, &p).unwrap();

        assert_eq!(item.state.get(), DnsZoneItemState::Withdrawn);
        assert!(!dns_zone_contains_name(&scope.zone, "host.local"));
        let found = dns_zone_lookup(&scope.zone, &item.rr.key, 0).unwrap();
        assert!(found.is_none());
        assert!(env.scope.transactions.is_empty());
    });
}
