use sd_basic::conf_parser::config_parse_stream;

use super::*;
use crate::dns_server::{dns_server_string_full, dns_server_unlink_all};

/// What a file with these settings, one per line, makes of the manager.
fn parse(m: &mut Manager, settings: &str) {
    let text = format!("[Resolve]\n{settings}");
    config_parse_stream(
        None,
        "resolved.conf",
        &mut text.as_bytes(),
        Some(&["Resolve"]),
        &config_item_perf_lookup(resolved_gperf_lookup),
        ConfigParseFlags::WARN,
        m,
    )
    .unwrap();
}

fn servers(list: &List<DnsServer>) -> Vec<String> {
    let servers = list.to_vec();
    servers
        .iter()
        .map(|s| dns_server_string_full(s).to_string())
        .collect()
}

fn domains(m: &Manager) -> Vec<(String, bool)> {
    let domains = m.search_domains.to_vec();
    domains
        .iter()
        .map(|d| (d.name.clone(), d.route_only.get()))
        .collect()
}

#[test]
fn dns_servers() {
    let mut m = Manager::new_for_test();
    m.read_resolv_conf = true;
    m.need_builtin_fallbacks = true;

    // The usual ports are the default, our own addresses and duplicates are dropped, and what is wrong is ignored.
    parse(
        &mut m,
        "DNS=192.0.2.1:53 192.0.2.2:853#dns.example.com 192.0.2.3:5300\n\
         DNS=127.0.0.53 127.0.0.54 0.0.0.0 foo [2001:db8::1]:53 2001:db8::2 192.0.2.1\n",
    );
    assert_eq!(
        servers(&m.dns_servers),
        [
            "192.0.2.1",
            "192.0.2.2#dns.example.com",
            "192.0.2.3:5300",
            "2001:db8::1",
            "2001:db8::2"
        ]
    );
    assert!(!m.read_resolv_conf);
    assert!(m.need_builtin_fallbacks);

    parse(&mut m, "FallbackDNS=192.0.2.9\n");
    assert_eq!(servers(&m.fallback_dns_servers), ["192.0.2.9"]);
    assert!(!m.need_builtin_fallbacks);

    parse(&mut m, "DNS=\nDNS=192.0.2.4\nFallbackDNS=\n");
    assert_eq!(servers(&m.dns_servers), ["192.0.2.4"]);
    assert!(m.fallback_dns_servers.is_empty());

    let all = m.dns_servers.to_vec();
    dns_server_unlink_all(&mut m, all);
}

#[test]
fn builtin_fallback_servers() {
    let mut m = Manager::new_for_test();
    manager_parse_dns_server_string_and_warn(&mut m, DnsServerType::Fallback, DNS_SERVERS).unwrap();
    let found = servers(&m.fallback_dns_servers);
    assert_eq!(found, DNS_SERVERS.split(' ').collect::<Vec<_>>());
    assert_eq!(found.len(), 12);
}

#[test]
fn search_domains() {
    let mut m = Manager::new_for_test();
    m.read_resolv_conf = true;
    parse(&mut m, "Domains=example.com ~example.org. *\n");
    let expected = [("example.com", false), ("example.org", true), (".", true)];
    assert_eq!(domains(&m), expected.map(|(n, r)| (n.to_owned(), r)));
    assert!(!m.read_resolv_conf);

    // The same domain again only changes its kind.
    parse(&mut m, "Domains=~EXAMPLE.com\n");
    assert_eq!(domains(&m)[0], ("example.com".to_owned(), true));

    parse(&mut m, "Domains=\n");
    assert!(m.search_domains.is_empty());
}

#[test]
fn modes() {
    let mut m = Manager::new_for_test();
    parse(
        &mut m,
        "LLMNR=resolve\nMulticastDNS=yes\nDNSSEC=true\nDNSOverTLS=opportunistic\nCache=no-negative\n\
         DNSStubListener=udp\nReadEtcHosts=yes\nReadStaticRecords=1\nResolveUnicastSingleLabel=on\n\
         CacheFromLocalhost=true\nStaleRetentionSec=1d\nDNSCacheSize=10\nMulticastDNSCacheSize=20\n\
         LLMNRCacheSize=30\n",
    );
    assert_eq!(m.llmnr_support, ResolveSupport::Resolve);
    assert_eq!(m.mdns_support, ResolveSupport::Yes);
    assert_eq!(m.dnssec_mode, Some(DnssecMode::Yes));
    assert_eq!(m.dns_over_tls_mode, Some(DnsOverTlsMode::Opportunistic));
    assert_eq!(m.enable_cache, DnsCacheMode::NoNegative);
    assert_eq!(m.dns_stub_listener_mode, DnsStubListenerMode::Udp);
    assert!(m.read_etc_hosts && m.read_static_records);
    assert!(m.resolve_unicast_single_label && m.cache_from_localhost);
    assert_eq!(m.stale_retention_usec, 86400 * USEC_PER_SEC);
    let max = |p: DnsProtocol| m.cache_max[p as usize];
    assert_eq!(max(DnsProtocol::Dns), 10);
    assert_eq!(max(DnsProtocol::Mdns), 20);
    assert_eq!(max(DnsProtocol::Llmnr), 30);

    // What is wrong changes nothing.
    parse(
        &mut m,
        "LLMNR=foo\nDNSSEC=foo\nDNSStubListener=foo\nDNSCacheSize=16777217\nLLMNRCacheSize=-1\n",
    );
    assert_eq!(m.llmnr_support, ResolveSupport::Resolve);
    assert_eq!(m.dnssec_mode, Some(DnssecMode::Yes));
    assert_eq!(m.dns_stub_listener_mode, DnsStubListenerMode::Udp);
    assert_eq!(m.cache_max[DnsProtocol::Dns as usize], 10);
    assert_eq!(m.cache_max[DnsProtocol::Llmnr as usize], 30);
}

#[test]
fn extra_stub_listeners() {
    let mut m = Manager::new_for_test();
    parse(
        &mut m,
        "DNSStubListenerExtra=192.0.2.1\nDNSStubListenerExtra=udp:192.0.2.1:9953\n\
         DNSStubListenerExtra=tcp:[2001:db8::1]:53\nDNSStubListenerExtra=192.0.2.1\n\
         DNSStubListenerExtra=192.0.2.2#foo\nDNSStubListenerExtra=192.0.2.2%1\n\
         DNSStubListenerExtra=foo\n",
    );
    let found: Vec<_> = m
        .dns_extra_stub_listeners
        .iter()
        .map(|l| (l.mode, l.address.to_string(), l.port))
        .collect();
    let expected = [
        (DnsStubListenerMode::Yes, "192.0.2.1", 0),
        (DnsStubListenerMode::Udp, "192.0.2.1", 9953),
        (DnsStubListenerMode::Tcp, "2001:db8::1", 53),
    ];
    assert_eq!(found, expected.map(|(m, a, p)| (m, a.to_owned(), p)));
}

#[test]
fn refuse_record_types() {
    let mut m = Manager::new_for_test();
    parse(
        &mut m,
        "RefuseRecordTypes=AAAA foo SRV\nRefuseRecordTypes=AAAA TXT\n",
    );
    assert!(m.refuse_record_types.iter().eq(&[28, 33, 16]));
    parse(&mut m, "RefuseRecordTypes=\n");
    assert!(m.refuse_record_types.is_empty());
}
