use super::*;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::manager_new;
use crate::networkd_network::network_new;
use crate::networkd_ntp::{config_parse_ntp, link_get_use_ntp};

fn context(rvalue: &str) -> ParseContext<'_> {
    ParseContext {
        unit: None,
        filename: "filename",
        line: 1,
        section: Some("Network"),
        section_line: 1,
        lvalue: "lvalue",
        ltype: 0,
        rvalue,
    }
}

fn names(set: &DnsNameSet) -> Vec<&str> {
    set.iter().map(|n| &**n).collect()
}

#[test]
fn domains() {
    let mut s = NetworkDnsSettings::default();
    let mut parse = |rvalue| config_parse_domains(&context(rvalue), &mut s).unwrap();
    parse("example.com. Example.COM ~route.example * ~. foo\\\\.bar b\\\\097r");
    parse("localhost ~a.localhost a..b -x.example b\\");
    assert_eq!(
        names(&s.search_domains),
        ["example.com", "foo\\.bar", "bar", "-x.example"]
    );
    assert_eq!(names(&s.route_domains), ["route.example", "."]);
    config_parse_domains(&context(""), &mut s).unwrap();
    assert!(s.search_domains.is_empty() && s.route_domains.is_empty());
}

#[test]
fn servers() {
    let mut dns = Vec::new();
    config_parse_dns(
        &context("192.0.2.1 192.0.2.1:53 [2001:db8::1]:853#a.example foo 192.0.2.1:54"),
        &mut dns,
    )
    .unwrap();
    let text: Vec<String> = dns.iter().map(ToString::to_string).collect();
    assert_eq!(
        text,
        [
            "192.0.2.1",
            "192.0.2.1",
            "2001:db8::1#a.example",
            "192.0.2.1:54"
        ]
    );
    config_parse_dns(&context(""), &mut dns).unwrap();
    assert!(dns.is_empty());

    let mut ntp = Vec::new();
    config_parse_ntp(&context("192.0.2.1 ntp.example.org a..b"), &mut ntp).unwrap();
    assert_eq!(ntp, ["192.0.2.1", "ntp.example.org"]);
    let many: Vec<String> = (0..200).map(|i| format!("n{i}")).collect();
    config_parse_ntp(&context(&many.join(" ")), &mut ntp).unwrap();
    assert_eq!(ntp.len(), 129, "one more than is announced");
}

#[test]
fn negative_trust_anchors() {
    let mut nta = DnsNameSet::new();
    config_parse_dnssec_negative_trust_anchors(
        &context("example.com EXAMPLE.com. a..b example.org"),
        &mut nta,
    )
    .unwrap();
    assert_eq!(names(&nta), ["example.com", "example.org"]);
}

#[test]
fn what_is_used() {
    use NetworkConfigSource::{Dhcp4, Dhcp6, NDisc};
    use UseDomains::{No, Route, Yes};

    let mut m = manager_new(true).unwrap();
    let link = link_alloc(7, libc::ARPHRD_ETHER, "veth99", None, String::new());
    assert!(
        !link_get_use_dns(&link, Dhcp4)
            && !link_get_use_dnr(&link, Dhcp4)
            && !link_get_use_ntp(&link, Dhcp4)
    );
    assert_eq!(link_get_use_domains(&m, &link, Dhcp4), No);

    let set = |f: fn(&mut Network)| {
        let mut n = network_new(&m, "foo.network", "foo");
        f(&mut n);
        *link.network_cell.borrow_mut() = Some(Rc::new(n));
    };
    let all = |f: fn(&Link, NetworkConfigSource) -> bool| {
        [Dhcp4, Dhcp6, NDisc].map(|proto| f(&link, proto))
    };
    set(|_| {});
    assert_eq!(
        (
            all(link_get_use_dns),
            all(link_get_use_dnr),
            all(link_get_use_ntp)
        ),
        ([true; 3], [true; 3], [true; 3])
    );
    set(|n| {
        (n.compat_dhcp_use_dns, n.dhcp6_use_dns, n.dhcp_use_dnr) =
            (Some(false), Some(true), Some(true))
    });
    assert_eq!(
        (all(link_get_use_dns), all(link_get_use_dnr)),
        ([false, true, true], [true, true, true])
    );
    set(|n| (n.compat_dhcp_use_ntp, n.dhcp_use_ntp) = (Some(false), Some(true)));
    assert_eq!(
        [Dhcp4, Dhcp6].map(|proto| link_get_use_ntp(&link, proto)),
        [true, false]
    );

    // From the most to the least specific setting.
    set(|n| (n.compat_dhcp_use_domains, n.dhcp6_use_domains) = (Some(Route), Some(Yes)));
    (m.use_domains, m.ndisc_use_domains) = (Some(No), Some(Yes));
    assert_eq!(
        [Dhcp4, Dhcp6, NDisc].map(|proto| link_get_use_domains(&m, &link, proto)),
        [Route, Yes, Yes]
    );
}
