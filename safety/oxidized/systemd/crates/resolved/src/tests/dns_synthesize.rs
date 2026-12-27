//! `src/resolve/test-dns-synthesize.c`

use sd_dns::dns_answer::{dns_answer_contains, dns_answer_match_key};
use sd_dns::dns_packet::sd_resolved_flags_make;
use sd_dns::dns_question::{DnsQuestionFlags, dns_question_add, dns_question_new};
use sd_dns::dns_rr::dns_resource_key_new;

use super::*;

#[test]
fn dns_synthesize_family_and_protocol() {
    for (protocol, family, expected_family) in [
        (DnsProtocol::Dns, AF_INET, AF_UNSPEC),
        (DnsProtocol::Llmnr, AF_INET6, AF_INET6),
        (DnsProtocol::Mdns, AF_INET, AF_INET),
    ] {
        let flags = sd_resolved_flags_make(Some(protocol), family, false, false);
        assert_eq!(dns_synthesize_family(flags), expected_family);
        assert_eq!(dns_synthesize_protocol(flags), protocol);
    }
}

fn synthesize(m: &mut Manager, type_: u16, name: &str) -> Result<Option<DnsAnswer>> {
    let mut question = dns_question_new(1);
    let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();
    dns_synthesize_answer(m, &question, 0)
}

fn manager_with_hostnames() -> Manager {
    let mut m = Manager::new_for_test();
    m.full_hostname = Some("resolver.local".into());
    m.llmnr_hostname = Some("llmnr.resolver.local".into());
    m.mdns_hostname = Some("mdns.resolver.local".into());
    m
}

fn assert_ptr(answer: &DnsAnswer, name: &str, target: &str) {
    let rr = dns_resource_record_new_full(
        DNS_CLASS_IN,
        DNS_TYPE_PTR,
        name,
        DnsRData::Ptr(target.into()),
    );
    assert!(dns_answer_contains(answer, &rr), "{target}");
}

fn assert_has_key(answer: &DnsAnswer, type_: u16, name: &str) {
    let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
    assert!(dns_answer_match_key(answer, &key).unwrap().is_some());
}

#[test]
fn dns_synthesize_answer_empty() {
    let mut m = Manager::new_for_test();
    assert!(
        synthesize(&mut m, DNS_TYPE_A, "www.example.com")
            .unwrap()
            .is_none()
    );
}

#[test]
fn dns_synthesize_answer_reverse() {
    let mut m = Manager::new_for_test();
    let r = synthesize(&mut m, DNS_TYPE_A, "127.0.0.0.in-addr.arpa");
    assert_eq!(r.err(), Some(Errno::ENXIO));
}

#[test]
fn dns_synthesize_answer_localhost() {
    let mut m = Manager::new_for_test();
    let answer = synthesize(&mut m, DNS_TYPE_A, "localhost")
        .unwrap()
        .unwrap();
    let rr = dns_resource_record_new_full(
        DNS_CLASS_IN,
        DNS_TYPE_A,
        "localhost",
        DnsRData::A(Ipv4Addr::LOCALHOST),
    );
    assert!(dns_answer_contains(&answer, &rr));
}

#[test]
fn dns_synthesize_answer_own_hostname() {
    let mut m = Manager::new_for_test();
    m.full_hostname = Some("resolver.local".into());
    let answer = synthesize(&mut m, DNS_TYPE_A, "resolver.local")
        .unwrap()
        .unwrap();
    assert_has_key(&answer, DNS_TYPE_A, "resolver.local");
}

#[test]
fn dns_synthesize_answer_stub() {
    let mut m = Manager::new_for_test();
    let answer = synthesize(&mut m, DNS_TYPE_A, "_localdnsstub")
        .unwrap()
        .unwrap();
    assert_has_key(&answer, DNS_TYPE_A, "_localdnsstub");
}

#[test]
fn dns_synthesize_answer_localhost_ptr() {
    let mut m = Manager::new_for_test();
    let name = "1.0.0.127.in-addr.arpa";
    let answer = synthesize(&mut m, DNS_TYPE_PTR, name).unwrap().unwrap();
    assert_ptr(&answer, name, "localhost");
}

#[test]
fn dns_synthesize_answer_address() {
    let mut m = manager_with_hostnames();
    let r = synthesize(&mut m, DNS_TYPE_PTR, "0.1.254.169.in-addr.arpa");
    assert!(r.unwrap().is_none());
}

#[test]
fn dns_synthesize_answer_address_local_hostname() {
    let mut m = manager_with_hostnames();
    let name = "2.0.0.127.in-addr.arpa";
    let answer = synthesize(&mut m, DNS_TYPE_PTR, name).unwrap().unwrap();
    for target in [
        "resolver.local",
        "llmnr.resolver.local",
        "mdns.resolver.local",
        "localhost",
    ] {
        assert_ptr(&answer, name, target);
    }
}

#[test]
fn dns_synthesize_answer_address_local_dns_stub() {
    let mut m = manager_with_hostnames();
    let name = "53.0.0.127.in-addr.arpa";
    let answer = synthesize(&mut m, DNS_TYPE_PTR, name).unwrap().unwrap();
    assert_ptr(&answer, name, "_localdnsstub");
}

#[test]
fn dns_synthesize_answer_address_local_dns_proxy() {
    let mut m = manager_with_hostnames();
    let name = "54.0.0.127.in-addr.arpa";
    let answer = synthesize(&mut m, DNS_TYPE_PTR, name).unwrap().unwrap();
    assert_ptr(&answer, name, "_localdnsproxy");
}

#[test]
fn dns_synthesize_answer_onion() {
    let mut m = Manager::new_for_test();
    for type_ in [DNS_TYPE_A, DNS_TYPE_TXT] {
        let r = synthesize(&mut m, type_, "mysecret.onion");
        assert_eq!(r.err(), Some(Errno::ENXIO));
    }
}
