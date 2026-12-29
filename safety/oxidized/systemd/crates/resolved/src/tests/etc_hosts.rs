//! `src/resolve/test-resolved-etc-hosts.c` and `fuzz-etc-hosts.c`, and tests of our own for the lookups.

use sd_dns::dns_question::{DnsQuestionFlags, dns_question_add, dns_question_new};
use sd_dns::dns_rr::dns_resource_key_new;

use super::*;

fn parse(text: impl AsRef<[u8]>) -> EtcHosts {
    let mut hosts = EtcHosts::default();
    etc_hosts_parse(&mut hosts, &mut text.as_ref()).unwrap();
    hosts
}

#[test]
fn parse_etc_hosts_system() {
    match std::fs::read("/etc/hosts") {
        Ok(text) => drop(parse(text)),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
    }
}

fn assert_addresses(hosts: &EtcHosts, name: &str, addresses: &[&str]) {
    let bn = &hosts.by_name[&DnsName::from(name)];
    let expected: IndexSet<IpAddr> = addresses.iter().map(|a| a.parse().unwrap()).collect();
    assert_eq!(bn.addresses, expected, "{name}");
}

fn assert_names(hosts: &EtcHosts, address: &str, names: &[&str]) {
    let ba = &hosts.by_address[&address.parse::<IpAddr>().unwrap()];
    let expected: IndexSet<DnsName> = names.iter().map(|n| DnsName::from(*n)).collect();
    assert_eq!(ba.names, expected, "{address}");
    assert_eq!(ba.canonical_name.as_deref(), Some(names[0]));
}

#[test]
fn parse_etc_hosts() {
    let hosts = parse(
        "1.2.3.4 some.where\n\
         1.2.3.5 some.where\n\
         1.2.3.6 dash dash-dash.where-dash\n\
         1.2.3.7 bad-dash- -bad-dash -bad-dash.bad-\n\
         1.2.3.8\n\
         1.2.3.9 before.comment # within.comment\n\
         1.2.3.10 before.comment#within.comment2\n\
         1.2.3.11 before.comment# within.comment3\n\
         1.2.3.12 before.comment#\n\
         1.2.3 short.address\n\
         1.2.3.4.5 long.address\n\
         1::2::3 multi.colon\n\
         fe80::1%lo link.local\n\
         ::0 some.where some.other\n\
         0.0.0.0 deny.listed\n\
         ::5\t\t\t \tsome.where\tsome.other foobar.foo.foo\t\t\t\n\
        \x20       \n",
    );

    assert_addresses(&hosts, "some.where", &["1.2.3.4", "1.2.3.5", "::5"]);
    assert_addresses(&hosts, "dash", &["1.2.3.6"]);
    assert_addresses(&hosts, "dash-dash.where-dash", &["1.2.3.6"]);

    // See https://tools.ietf.org/html/rfc1035#section-2.3.1
    for name in ["bad-dash-", "-bad-dash", "-bad-dash.bad-"] {
        assert!(!hosts.by_name.contains_key(&DnsName::from(name)), "{name}");
    }

    assert_addresses(
        &hosts,
        "before.comment",
        &["1.2.3.9", "1.2.3.10", "1.2.3.11", "1.2.3.12"],
    );
    for name in ["within.comment", "within.comment2", "within.comment3", "#"] {
        assert!(!hosts.by_name.contains_key(&DnsName::from(name)), "{name}");
    }

    for name in ["short.address", "long.address", "multi.colon", "link.local"] {
        assert!(!hosts.by_name.contains_key(&DnsName::from(name)), "{name}");
        assert!(!hosts.no_address.contains(&DnsName::from(name)), "{name}");
    }

    assert_addresses(&hosts, "some.other", &["::5"]);

    assert_names(&hosts, "1.2.3.6", &["dash", "dash-dash.where-dash"]);
    assert_names(
        &hosts,
        "::5",
        &["some.where", "some.other", "foobar.foo.foo"],
    );

    for name in ["some.where", "some.other", "deny.listed"] {
        assert!(hosts.no_address.contains(&DnsName::from(name)), "{name}");
    }
    assert!(!hosts.no_address.contains(&DnsName::from("foobar.foo.foo")));
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_etc_hosts() {
    sd_basic::log::fuzz_setup_logging();
    fuzz_harness::Target::new("fuzz-etc-hosts").run(|data| {
        let _ = etc_hosts_parse(&mut EtcHosts::default(), &mut &data[..]);
    });
}

/// `test/fuzz/fuzz-etc-hosts`, and what a comment in Latin-1 looks like.
#[test]
fn files_of_the_fuzzer() {
    let timeout_strv: &[u8] = include_bytes!("fuzz-etc-hosts/timeout-strv");
    let oss_fuzz_47708: &[u8] = include_bytes!("fuzz-etc-hosts/oss-fuzz-47708");
    for data in [timeout_strv, oss_fuzz_47708] {
        let mut hosts = EtcHosts::default();
        let _ = etc_hosts_parse(&mut hosts, &mut &data[..]);
    }

    let hosts = parse(b"1.2.3.4 a.b # M\xfcnchen\n1.2.3.5 M\xfcnchen c.d\n");
    assert_addresses(&hosts, "a.b", &["1.2.3.4"]);
    assert_addresses(&hosts, "c.d", &["1.2.3.5"]);
    assert_eq!(hosts.by_name.len(), 2);
}

#[test]
fn localhost_is_stripped() {
    let hosts = parse("127.0.0.1 localhost foo.localhost\n::1 localhost localhost.localdomain\n");
    assert!(hosts.by_name.is_empty() && hosts.by_address.is_empty());

    // Another name for the address keeps all of it.
    let hosts = parse("127.0.0.1 localhost foo\n::1 localhost\n");
    assert_addresses(&hosts, "foo", &["127.0.0.1"]);
    assert_eq!(hosts.by_address.len(), 1);

    // So does another address for the name.
    let hosts = parse("127.0.0.1 localhost\n1.2.3.4 localhost\n");
    assert_addresses(&hosts, "localhost", &["127.0.0.1", "1.2.3.4"]);
    assert_eq!(hosts.by_address.len(), 2);
}

fn question(name: &str, types: &[u16]) -> DnsQuestion {
    let mut q = dns_question_new(types.len());
    for type_ in types {
        let key = dns_resource_key_new(DNS_CLASS_IN, *type_, name);
        dns_question_add(&mut q, &key, DnsQuestionFlags::empty()).unwrap();
    }
    q
}

fn lookup(text: &str, name: &str, types: &[u16]) -> Option<Vec<String>> {
    let hosts = parse(text);
    let q = question(name, types);
    let answer = match dns_name_address(name) {
        Ok(Some(a)) => etc_hosts_lookup_by_address(&hosts, &q, name, a).unwrap()?,
        _ => etc_hosts_lookup_by_name(&hosts, &q, name).unwrap()?,
    };
    Some(answer.iter().map(|i| i.rr.to_string()).collect())
}

const HOSTS: &str = "1.2.3.4 canonical.one alias.one\n::5 canonical.one\n0.0.0.0 denied\n";

#[test]
fn lookup_by_name() {
    assert_eq!(lookup(HOSTS, "unknown", &[DNS_TYPE_A]), None);
    assert_eq!(
        lookup(HOSTS, "denied", &[DNS_TYPE_A, DNS_TYPE_AAAA]),
        Some(vec![])
    );
    assert_eq!(
        lookup(HOSTS, "Canonical.ONE", &[DNS_TYPE_A, DNS_TYPE_AAAA]).unwrap(),
        ["canonical.one IN A 1.2.3.4", "canonical.one IN AAAA ::5"]
    );
    assert_eq!(
        lookup(HOSTS, "canonical.one", &[DNS_TYPE_AAAA]).unwrap(),
        ["canonical.one IN AAAA ::5"]
    );
    assert_eq!(
        lookup(HOSTS, "alias.one", &[DNS_TYPE_A]).unwrap(),
        [
            "alias.one IN CNAME canonical.one",
            "canonical.one IN A 1.2.3.4"
        ]
    );
    // All types of a name that is there are ours to answer.
    assert_eq!(lookup(HOSTS, "canonical.one", &[DNS_TYPE_MX]), Some(vec![]));
}

#[test]
fn lookup_by_address() {
    let name = "4.3.2.1.in-addr.arpa";
    assert_eq!(
        lookup(HOSTS, name, &[DNS_TYPE_PTR]).unwrap(),
        [
            "4.3.2.1.in-addr.arpa IN PTR canonical.one",
            "4.3.2.1.in-addr.arpa IN PTR alias.one"
        ]
    );
    assert_eq!(lookup(HOSTS, name, &[DNS_TYPE_A]), Some(vec![]));
    assert_eq!(lookup(HOSTS, "5.3.2.1.in-addr.arpa", &[DNS_TYPE_PTR]), None);
}
