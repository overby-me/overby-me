use sd_basic::conf_parser::config_parse_stream;

use super::*;

fn parse(m: &mut Manager, d: &Rc<DnsDelegate>, settings: &str) {
    let text = format!("[Delegate]\n{settings}");
    config_parse_stream(
        None,
        "foo.dns-delegate",
        &mut text.as_bytes(),
        Some(&["Delegate"]),
        &config_item_perf_lookup(resolved_dns_delegate_gperf_lookup),
        ConfigParseFlags::empty(),
        &mut DelegateConfig { m, d: d.clone() },
    )
    .unwrap();
}

fn servers(d: &DnsDelegate) -> Vec<String> {
    let servers = d.dns_servers.to_vec();
    servers
        .iter()
        .map(|s| dns_server_string_full(s).to_string())
        .collect()
}

#[test]
fn settings() {
    let mut m = Manager::new_for_test();
    let d = Rc::new(DnsDelegate::default());
    parse(
        &mut m,
        &d,
        "DNS=192.0.2.1:53 foo 127.0.0.53 192.0.2.2:5353 192.0.2.1\n\
         Domains=~company.example lab.example ~.\nDefaultRoute=yes\nFirewallMark=66\n",
    );
    assert_eq!(servers(&d), ["192.0.2.1", "192.0.2.2:5353"]);
    let domains = d.search_domains.to_vec();
    let found: Vec<_> = domains
        .iter()
        .map(|d| (&*d.name, d.route_only.get()))
        .collect();
    let expected = [
        ("company.example", true),
        ("lab.example", false),
        (".", true),
    ];
    assert_eq!(found, expected);
    assert_eq!(d.default_route.get(), Some(true));
    assert_eq!(d.fwmark.get(), 66);

    parse(
        &mut m,
        &d,
        "DNS=\nDNS=192.0.2.3\nDomains=\nDefaultRoute=\nFirewallMark=foo\n",
    );
    assert_eq!(servers(&d), ["192.0.2.3"]);
    assert!(d.search_domains.is_empty());
    assert_eq!(d.default_route.get(), None);
    assert_eq!(d.fwmark.get(), 66);
}

/// Round robin, but only if the server which had issues is still the current one.
#[test]
fn next_dns_server() {
    let mut m = Manager::new_for_test();
    let d = Rc::new(DnsDelegate::default());
    let current = |d: &DnsDelegate| {
        d.current_dns_server
            .get()
            .map(|s| dns_server_string_full(&s))
    };
    dns_delegate_next_dns_server(&mut m, &d, None);
    assert_eq!(current(&d), None);

    parse(&mut m, &d, "DNS=192.0.2.1 192.0.2.2\n");
    let first = dns_delegate_get_dns_server(&mut m, &d).unwrap();
    assert_eq!(current(&d).as_deref(), Some("192.0.2.1"));
    dns_delegate_next_dns_server(&mut m, &d, Some(&first));
    assert_eq!(current(&d).as_deref(), Some("192.0.2.2"));
    dns_delegate_next_dns_server(&mut m, &d, Some(&first));
    assert_eq!(current(&d).as_deref(), Some("192.0.2.2"));
    dns_delegate_next_dns_server(&mut m, &d, None);
    assert_eq!(current(&d).as_deref(), Some("192.0.2.1"));

    dns_server_unlink_all(&mut m, d.dns_servers.to_vec());
    assert_eq!(current(&d), None);
    assert_eq!(first.n_ref.get(), 0);
}
