//! test-resolved-link.c

use DnsServerFeatureLevel::{Do, Edns0};
use sd_dns::dns_packet::DNS_PACKET_UNICAST_SIZE_MAX;
use sd_netlink::Netlink;
use sd_netlink::netlink_types_rtnl::RTM_NEWLINK;

use super::*;
use crate::dns_server::DnsServerFeatureLevel;

const IF_OPER_UP: u8 = 6;

#[test]
fn new() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    assert!(Rc::ptr_eq(&m.links[&1], &link));
    link_free(&mut m, &link);
    assert!(m.links.is_empty());
}

#[test]
fn process_rtnl() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    let nl = Netlink::open().unwrap();
    let message = Message::new_link(&nl, RTM_NEWLINK, 1).unwrap();
    assert_eq!(link_process_rtnl(&mut m, &link, &message), Ok(()));
    link_free(&mut m, &link);
}

#[test]
fn relevant() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    let relevant = || [true, false].map(|multicast| link_relevant(&link, AF_INET, multicast));

    for flags in [IFF_LOOPBACK, IFF_UP, IFF_UP | IFF_LOWER_UP] {
        link.flags.set(flags);
        assert_eq!(relevant(), [false, false]);
    }

    link.flags.set(IFF_UP | IFF_LOWER_UP | IFF_MULTICAST);
    link.operstate.set(IF_OPER_UP);
    assert_eq!(relevant(), [false, false]);

    let ip = [192, 168, 67, 1].into();
    let broadcast = [192, 168, 67, 255].into();
    let address = link_address_new(&mut m, &link, ip, Some(broadcast)).unwrap();
    assert_eq!(relevant(), [true, true]);

    link.flags.set(IFF_UP | IFF_LOWER_UP);
    assert_eq!(relevant(), [false, true]);

    link.is_managed.set(true);
    assert!(!link_relevant(&link, AF_INET, false));

    link.networkd_operstate
        .set(LinkOperationalState::DegradedCarrier);
    assert!(link_relevant(&link, AF_INET, false));

    link_address_free(&mut m, &address);
    link_free(&mut m, &link);
}

#[test]
fn find_address() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    let v4: IpAddr = [192, 168, 67, 1].into();
    let v6: IpAddr = [
        0xf2, 0x34, 0x32, 0x2e, 0xb8, 0x25, 0x38, 0x35, 0x2f, 0xd7, 0xdb, 0x7b, 0x28, 0x7e, 0x60,
        0xbb,
    ]
    .into();
    let v4addr = link_address_new(&mut m, &link, v4, Some(v4)).unwrap();
    let v6addr = link_address_new(&mut m, &link, v6, Some(v6)).unwrap();

    let found = link_find_address(&link, v4);
    assert!(same(found.as_ref(), Some(&v4addr)));
    let found = link_find_address(&link, v6);
    assert!(same(found.as_ref(), Some(&v6addr)));

    // C looks for the bytes of the IPv4 address as an IPv6 one.
    let mut bytes = [0; 16];
    bytes[..4].copy_from_slice(&[192, 168, 67, 1]);
    assert!(link_find_address(&link, bytes.into()).is_none());
    link_free(&mut m, &link);
}

struct LinkAllocEnv {
    m: Manager,
    link: Rc<Link>,
    server: Rc<DnsServer>,
}

fn env(ipv6: bool, server_type: DnsServerType) -> LinkAllocEnv {
    // C passes an IPv4 address where an IPv6 one is expected as well, and leaves the other bytes empty.
    let address = |a: [u8; 4]| -> IpAddr {
        if ipv6 {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&a);
            bytes.into()
        } else {
            a.into()
        }
    };

    let mut m = Manager::new_for_test();
    let ifindex = 1;
    let link = link_new(&mut m, ifindex).unwrap();
    link.flags.set(IFF_UP | IFF_LOWER_UP);
    link.operstate.set(IF_OPER_UP);
    let ip = address([192, 168, 67, 1]);
    link_address_new(&mut m, &link, ip, Some(ip)).unwrap();

    let server = dns_server_new(
        &mut m,
        server_type,
        (server_type == DnsServerType::Link).then_some(&link),
        None,
        address([127, 0, 0, 1]),
        53,
        ifindex,
        Some("localhost"),
        ResolveConfigSource::Dbus,
    )
    .unwrap();
    LinkAllocEnv { m, link, server }
}

/// As if the server had been in use.
fn set_features(s: &DnsServer) {
    s.verified_feature_level.set(Some(Edns0));
    s.possible_feature_level.set(Do);
    s.received_udp_fragment_max.set(1024);
}

fn check_features_are_reset(s: &DnsServer) {
    assert_eq!(s.verified_feature_level.get(), None);
    assert_eq!(s.possible_feature_level.get(), DnsServerFeatureLevel::BEST);
    assert_eq!(
        s.received_udp_fragment_max.get(),
        DNS_PACKET_UNICAST_SIZE_MAX
    );
    assert!(!s.packet_bad_opt.get());
    assert!(!s.packet_rrsig_missing.get());
    assert!(!s.packet_do_off.get());
    assert!(!s.warned_downgrade.get());
}

/// Exactly these scopes are there, given with protocol and family.
fn check_scopes(l: &Rc<Link>, unicast: bool, multicast: Option<(DnsProtocol, i32)>) {
    let expected = |protocol, family| {
        if protocol == DnsProtocol::Dns {
            unicast
        } else {
            multicast == Some((protocol, family))
        }
    };
    for (scope, protocol, family) in [
        (&l.unicast_scope, DnsProtocol::Dns, AF_UNSPEC),
        (&l.llmnr_ipv4_scope, DnsProtocol::Llmnr, AF_INET),
        (&l.llmnr_ipv6_scope, DnsProtocol::Llmnr, AF_INET6),
        (&l.mdns_ipv4_scope, DnsProtocol::Mdns, AF_INET),
        (&l.mdns_ipv6_scope, DnsProtocol::Mdns, AF_INET6),
    ] {
        let scope = scope.get();
        assert_eq!(
            scope.is_some(),
            expected(protocol, family),
            "{protocol} {family}"
        );
        if let Some(s) = scope {
            assert!(same(s.link.as_ref(), Some(l)));
            assert_eq!((s.protocol, s.family), (protocol, family));
        }
    }
}

#[test]
fn allocate_scopes_resets_manager_dns_server() {
    let LinkAllocEnv {
        mut m,
        link,
        server,
    } = env(false, DnsServerType::System);
    assert!(same(m.dns_servers.first().as_ref(), Some(&server)));

    link.unicast_relevant.set(false);
    set_features(&server);
    link_allocate_scopes(&mut m, &link);

    assert!(link.unicast_relevant.get());
    check_features_are_reset(&server);
    check_scopes(&link, false, None);
    link_free(&mut m, &link);
}

#[test]
fn allocate_scopes_unicast() {
    let LinkAllocEnv {
        mut m,
        link,
        server,
    } = env(false, DnsServerType::Link);
    assert!(same(link.dns_servers.first().as_ref(), Some(&server)));

    link.unicast_relevant.set(true);
    set_features(&server);
    link_allocate_scopes(&mut m, &link);

    assert!(link.unicast_relevant.get());
    check_features_are_reset(&server);
    check_scopes(&link, true, None);
    link_free(&mut m, &link);
}

fn check_multicast(protocol: DnsProtocol, ipv6: bool) {
    let LinkAllocEnv { mut m, link, .. } = env(ipv6, DnsServerType::Link);
    link.flags.set(link.flags.get() | IFF_MULTICAST);
    let (of_link, of_manager) = if protocol == DnsProtocol::Llmnr {
        (&link.llmnr_support, &mut m.llmnr_support)
    } else {
        (&link.mdns_support, &mut m.mdns_support)
    };
    of_link.set(ResolveSupport::Yes);
    *of_manager = ResolveSupport::Yes;

    link_allocate_scopes(&mut m, &link);
    let family = if ipv6 { AF_INET6 } else { AF_INET };
    check_scopes(&link, true, Some((protocol, family)));
    link_free(&mut m, &link);
}

#[test]
fn allocate_scopes_llmnr_ipv4() {
    check_multicast(DnsProtocol::Llmnr, false);
}

#[test]
fn allocate_scopes_llmnr_ipv6() {
    check_multicast(DnsProtocol::Llmnr, true);
}

#[test]
fn allocate_scopes_mdns_ipv4() {
    check_multicast(DnsProtocol::Mdns, false);
}

#[test]
fn allocate_scopes_mdns_ipv6() {
    check_multicast(DnsProtocol::Mdns, true);
}

/// What the bus set is there again after a restart.
#[test]
fn save_and_load_user() {
    let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let new_link = || {
        Rc::new(Link {
            state_file: format!("{dir}/netif/5"),
            ..Link::with_defaults(5)
        })
    };
    let mut m = Manager::new_for_test();
    let m = &mut m;

    // Nothing but defaults: no file.
    let l = new_link();
    link_save_user(m, &l).unwrap();
    assert!(!std::fs::exists(&l.state_file).unwrap());
    assert_eq!(link_load_user(m, &l), Ok(()));

    l.llmnr_support.set(ResolveSupport::Resolve);
    l.dnssec_mode.set(Some(DnssecMode::AllowDowngrade));
    l.default_route.set(Some(true));
    for s in ["192.0.2.1", "[2001:db8::1]:5353#dns.example.com"] {
        link_update_dns_server_one(m, &l, s).unwrap();
    }
    link_update_search_domain_one(m, &l, "example.com", false).unwrap();
    link_update_search_domain_one(m, &l, ".", true).unwrap();
    l.dnssec_negative_trust_anchors
        .replace([DnsName::from("example.org")].into());
    link_save_user(m, &l).unwrap();

    let expected = "# This is private data. Do not parse.\n\
        LLMNR=resolve\nMDNS=yes\nDNSSEC=allow-downgrade\nDEFAULT_ROUTE=yes\n\
        SERVERS=192.0.2.1 [2001:db8::1]:5353#dns.example.com\n\
        DOMAINS=example.com ~.\nNTAS=example.org\n";
    assert_eq!(std::fs::read_to_string(&l.state_file).unwrap(), expected);

    let l = new_link();
    link_load_user(m, &l).unwrap();
    assert_eq!(link_state(&l), expected);
    assert_eq!(l.dns_over_tls_mode.get(), None);
    assert!(link_negative_trust_anchor_lookup(&l, "foo.EXAMPLE.org"));
    assert!(!link_negative_trust_anchor_lookup(&l, "example.com"));

    // If networkd manages the link this is not for the next instance.
    l.is_managed.set(true);
    link_save_user(m, &l).unwrap();
    assert!(!std::fs::exists(&l.state_file).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn next_dns_server() {
    let mut m = Manager::new_for_test();
    let m = &mut m;
    let l = link_new(m, 5).unwrap();
    for s in ["192.0.2.1", "192.0.2.2", "192.0.2.3"] {
        link_update_dns_server_one(m, &l, s).unwrap();
    }
    let [s1, s2, s3] = l.dns_servers.to_vec().try_into().ok().unwrap();
    let is_current = |s: &Rc<DnsServer>| l.current_dns_server.is(s);

    assert!(same(link_get_dns_server(m, &l).as_ref(), Some(&s1)));
    link_next_dns_server(m, &l, Some(&s1));
    assert!(is_current(&s2));
    link_next_dns_server(m, &l, Some(&s1));
    assert!(is_current(&s2));

    // One that is gone is no longer used, but not freed before the last reference is.
    let reference = dns_server_ref(&s2);
    crate::dns_server::dns_server_unlink(m, &s2);
    assert!(l.current_dns_server.is_none());
    assert_eq!(s2.n_ref.get(), 1);
    dns_server_unref(m, reference);
    assert_eq!(s2.n_ref.get(), 0);

    assert!(same(link_get_dns_server(m, &l).as_ref(), Some(&s1)));
    link_next_dns_server(m, &l, None);
    assert!(is_current(&s3));
    link_next_dns_server(m, &l, None);
    assert!(is_current(&s1));
    link_free(m, &l);
}
