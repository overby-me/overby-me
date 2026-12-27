use super::*;
use crate::dns_server::manager_parse_dns_server_string_and_warn;

/// What follows the comments.
fn contents(s: &str) -> &str {
    s.split_once("\n\n").unwrap().1
}

#[test]
fn uplink() {
    let mut m = Manager::new_for_test();
    let write = |m: &mut Manager| {
        let dns = manager_compile_dns_servers(m).unwrap();
        let domains = manager_compile_search_domains(m, Some(false)).unwrap();
        uplink_resolv_conf_contents(m, &dns, &domains)
    };
    assert_eq!(
        contents(&write(&mut m)),
        "# No DNS servers known.\nsearch .\n"
    );

    let servers = "192.0.2.1 192.0.2.2:5353 192.0.2.3#name 192.0.2.4 2001:db8::1";
    manager_parse_dns_server_string_and_warn(&mut m, DnsServerType::System, servers).unwrap();
    let domains = "example.com ~example.org example.net EXAMPLE.com";
    manager_parse_search_domains_and_warn(&mut m, domains).unwrap();
    assert_eq!(
        contents(&write(&mut m)),
        "nameserver 192.0.2.1\n\
         nameserver 192.0.2.3\n\
         nameserver 192.0.2.4\n\
         # Too many DNS servers configured, the following entries may be ignored.\n\
         nameserver 2001:db8::1\n\
         search example.com example.net\n"
    );
}

#[test]
fn stub() {
    assert_eq!(
        contents(&stub_resolv_conf_contents(&IndexSet::new())),
        "nameserver 127.0.0.53\noptions edns0 trust-ad\nsearch .\n"
    );
    let domains = ["a.example", "b.example"].map(DnsName::from).into();
    assert!(stub_resolv_conf_contents(&domains).ends_with("\nsearch a.example b.example\n"));
}

#[test]
fn only_comments_before_the_settings() {
    let texts = [
        uplink_resolv_conf_contents(&Manager::new_for_test(), &[], &IndexSet::new()),
        stub_resolv_conf_contents(&IndexSet::new()),
    ];
    for (text, path) in texts
        .iter()
        .zip([PRIVATE_UPLINK_RESOLV_CONF, PRIVATE_STUB_RESOLV_CONF])
    {
        assert!(text.starts_with(&format!(
            "# This is {path} managed by man:systemd-resolved(8).\n# Do not edit.\n#\n"
        )));
        assert!(
            text.lines()
                .take_while(|l| !l.is_empty())
                .all(|l| l.starts_with('#'))
        );
    }
}

#[test]
fn lines() {
    let mut m = Manager::new_for_test();
    for (n, line) in [
        "",
        "# comment",
        "; comment",
        "nameserver 192.0.2.1",
        "nameserver\t192.0.2.2",
        "nameservers 192.0.2.3",
        "domain example.com",
        "search example.org example.net",
        "options edns0",
    ]
    .iter()
    .enumerate()
    {
        manager_parse_resolv_conf_line(&mut m, line, n as u32);
    }
    let servers = m.dns_servers.to_vec();
    let servers: Vec<_> = servers.iter().map(|s| s.address.to_string()).collect();
    assert_eq!(servers, ["192.0.2.1", "192.0.2.2"]);
    let domains = manager_compile_search_domains(&mut m, None).unwrap();
    let domains: Vec<_> = domains.iter().map(|d| &**d).collect();
    assert_eq!(domains, ["example.com", "example.org", "example.net"]);
}
