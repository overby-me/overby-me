//! test-resolved-manager.c

use sd_basic::socket_util::socket;

use super::*;

/// The event source may hand us a socket whose datagram is gone by the time we look at it, since its checksum is bad. That must be
/// reported as "no packet": an error would turn the event source off. An empty socket that does not block is the same situation.
#[test]
fn manager_recv_nothing_to_read() {
    let m = Manager::new_for_test();
    let flags = libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    let fd = socket(AF_INET, flags, 0).unwrap();
    let r = manager_recv(&m, fd.as_fd(), DnsProtocol::Dns);
    assert!(r.unwrap().is_none());
}

fn udp_socket() -> std::net::UdpSocket {
    std::net::UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// The socket is not one of the loop, hence there is nothing about interfaces but what the kernel tells.
#[test]
fn send_and_recv() {
    let m = Manager::new_for_test();
    let (a, b) = (udp_socket(), udp_socket());
    b.set_nonblocking(true).unwrap();
    for option in [libc::IP_PKTINFO, libc::IP_RECVTTL] {
        setsockopt_int(b.as_fd(), libc::IPPROTO_IP, option, 1).unwrap();
    }
    let (from, to) = (a.local_addr().unwrap(), b.local_addr().unwrap());

    let mut p = sd_dns::dns_packet::dns_packet_new(DnsProtocol::Dns, 0, 512).unwrap();
    p.set_id(0x1234);
    // With the index of the loopback device the source address can be chosen.
    let source = Some(Ipv4Addr::LOCALHOST.into());
    for (ifindex, source) in [
        (0, None),
        (LOOPBACK_IFINDEX, None),
        (LOOPBACK_IFINDEX, source),
    ] {
        manager_send(&m, a.as_fd(), ifindex, to.ip(), to.port(), source, &p).unwrap();
        let r = manager_recv(&m, b.as_fd(), DnsProtocol::Dns).unwrap();
        let r = r.unwrap();
        assert_eq!(r.data(), p.data());
        assert_eq!((r.family, r.ipproto), (AF_INET, libc::IPPROTO_UDP));
        assert_eq!((r.sender, r.sender_port), (Some(from.ip()), from.port()));
        assert_eq!(r.destination, Some(to.ip()));
        // It came from the local host.
        assert_eq!(r.ifindex, 0);
        assert!(r.ttl > 0);
    }

    a.connect(to).unwrap();
    manager_write(&m, a.as_fd(), &p).unwrap();
    let r = manager_recv(&m, b.as_fd(), DnsProtocol::Dns).unwrap();
    assert_eq!(r.unwrap().id(), 0x1234);

    // No header.
    a.send(b"foo").unwrap();
    let r = manager_recv(&m, b.as_fd(), DnsProtocol::Dns).unwrap();
    assert_eq!(r.unwrap().size(), 3);
}

/// Anybody can send a query of LLMNR from port 0, and the reply would go there.
#[test]
fn send_to_port_0() {
    let m = Manager::new_for_test();
    let p = sd_dns::dns_packet::dns_packet_new(DnsProtocol::Llmnr, 0, 512).unwrap();
    let to = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
    for to in to {
        let r = manager_send(&m, udp_socket().as_fd(), 0, to, 0, None, &p);
        assert_eq!(r, Err(Errno::EINVAL));
    }
}

#[test]
fn pmtud() {
    let s = udp_socket();
    socket_disable_pmtud(s.as_fd(), AF_UNSPEC).unwrap();
    let fd = socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0).unwrap();
    let r = socket_disable_pmtud(fd.as_fd(), AF_UNSPEC);
    assert_eq!(r, Err(Errno::EAFNOSUPPORT));
}

#[test]
fn next_random_name() {
    for (old, name, from) in [
        ("foo", "foo", 1),
        ("foo7", "foo", 7),
        ("foo0", "foo", 1),
        ("a1b99", "a1b", 99),
        ("99999999999999999999", "", 1),
    ] {
        for _ in 0..100 {
            let new = manager_next_random_name(old);
            let n: u64 = new.strip_prefix(name).unwrap().parse().unwrap();
            assert!((from + 1..=from + 10).contains(&n), "{new}");
        }
    }
}

#[test]
fn own_hostname() {
    let mut m = Manager::new_for_test();
    assert_eq!(manager_is_own_hostname(&m, "foo"), Ok(false));
    m.full_hostname = Some("foo.example.com".into());
    m.llmnr_hostname = Some("foo".into());
    m.mdns_hostname = Some("foo.local".into());
    for name in ["FOO", "foo.local.", "foo.example.com"] {
        assert_eq!(manager_is_own_hostname(&m, name), Ok(true));
    }
    assert_eq!(manager_is_own_hostname(&m, "example.com"), Ok(false));
}

#[test]
fn mtu() {
    let mut m = Manager::new_for_test();
    assert_eq!(manager_find_mtu(&m), 1500);
    for (ifindex, mtu, has_address) in [
        (1, 9000, true),
        (2, 1400, true),
        (3, 39, true),
        (4, 1300, false),
    ] {
        let l = link_new(&mut m, ifindex).unwrap();
        l.mtu.set(mtu);
        if has_address {
            link_address_new(&mut m, &l, [192, 0, 2, ifindex as u8].into(), None).unwrap();
        }
    }
    assert_eq!(manager_find_mtu(&m), 1400);
    assert_eq!(manager_find_ifindex(&m, [192, 0, 2, 2].into()), 2);
    assert_eq!(manager_find_ifindex(&m, [192, 0, 2, 4].into()), 0);
}

/// First the configured servers, without those that would be ourselves. The fallback ones are the last resort.
#[test]
fn get_dns_server() {
    use crate::dns_server::*;
    use crate::dns_stub::dns_stub_listener_extra_new;

    let mut m = Manager::new_for_test();
    let m = &mut m;
    assert!(manager_get_dns_server(m).is_none());

    let current = |m: &mut Manager| {
        let s = manager_get_dns_server(m)?;
        Some(dns_server_string_full(&s).to_string())
    };
    let parse = manager_parse_dns_server_string_and_warn;
    parse(m, DnsServerType::Fallback, "192.0.2.9").unwrap();
    assert_eq!(current(m).as_deref(), Some("192.0.2.9"));

    let listener = dns_stub_listener_extra_new(DnsStubListenerMode::Yes, [192, 0, 2, 1].into(), 0);
    m.dns_extra_stub_listeners.insert(listener);
    parse(m, DnsServerType::System, "192.0.2.1 192.0.2.1:54 192.0.2.2").unwrap();
    assert!(m.current_dns_server.is_none());
    assert_eq!(current(m).as_deref(), Some("192.0.2.1:54"));
    manager_next_dns_server(m, None);
    assert_eq!(current(m).as_deref(), Some("192.0.2.2"));
    manager_next_dns_server(m, None);
    assert_eq!(current(m).as_deref(), Some("192.0.2.1:54"));

    // Only servers of the same kind are compiled into a list.
    let addresses = |servers: Vec<Rc<DnsServer>>| -> Vec<_> {
        servers
            .iter()
            .map(|s| (s.address.to_string(), s.port))
            .collect()
    };
    let compiled = addresses(manager_compile_dns_servers(m).unwrap());
    let expected = [("192.0.2.1", 0), ("192.0.2.1", 54), ("192.0.2.2", 0)];
    assert_eq!(compiled, expected.map(|(a, p)| (a.to_owned(), p)));

    let servers = m.dns_servers.to_vec();
    dns_server_unlink_all(m, servers);
    assert_eq!(current(m).as_deref(), Some("192.0.2.9"));
    let compiled = addresses(manager_compile_dns_servers(m).unwrap());
    assert_eq!(compiled, [("192.0.2.9".to_owned(), 0)]);
}

#[test]
fn dns_configuration() {
    let mut m = Manager::new_for_test();
    let l = link_new(&mut m, 5).unwrap();
    l.ifname.replace(Some("eth0".into()));
    l.llmnr_support.set(ResolveSupport::Resolve);
    m.llmnr_support = ResolveSupport::Yes;
    l.dnssec_negative_trust_anchors.replace(
        ["b.org", "example.com", "a.b.org"]
            .map(DnsName::from)
            .into(),
    );
    crate::dns_server::manager_parse_search_domains_and_warn(&mut m, "~example.org").unwrap();

    // Without what depends on this machine.
    let mut v = manager_dump_dns_configuration_json(&mut m).unwrap();
    let global = v["configuration"][0].as_object_mut().unwrap();
    assert!(global.shift_remove("resolvConfMode").is_some());
    let expected = r#"{"configuration":[{
        "searchDomains":[{"name":"example.org","routeOnly":true}],
        "dnssecSupported":false,"dnssec":"no","dnsOverTLS":"no","llmnr":"yes","mDNS":"no"
    },{
        "ifname":"eth0","ifindex":5,"defaultRoute":false,"negativeTrustAnchors":["example.com","b.org","a.b.org"],
        "dnssecSupported":false,"dnssec":"no","dnsOverTLS":"no","llmnr":"resolve","mDNS":"no"
    }]}"#;
    let expected = json::parse(expected, json::ParseFlags::empty()).unwrap();
    assert!(json::equal(&v, &expected), "{v}");
}

/// Links, scopes, servers, addresses and records refer to each other.
#[test]
fn free_leaves_nothing_behind() {
    use crate::dns_server::{DnsServerType, manager_parse_dns_server_string_and_warn};
    use sd_netlink::linux::{IFF_LOWER_UP, IFF_MULTICAST, IFF_UP};

    let mut m = Manager::new_for_test();
    let m_ = &mut m;
    m_.llmnr_support = ResolveSupport::Yes;
    m_.mdns_support = ResolveSupport::Yes;
    m_.llmnr_hostname = Some("foo".into());
    m_.mdns_hostname = Some("foo.local".into());
    manager_new_unicast_scope(m_).unwrap();
    manager_parse_dns_server_string_and_warn(m_, DnsServerType::System, "192.0.2.1").unwrap();
    crate::dns_server::manager_parse_search_domains_and_warn(m_, "example.com").unwrap();
    let delegate = crate::dns_delegate::dns_delegate_new(m_, "foo").unwrap();

    let link = link_new(m_, 1).unwrap();
    link.flags.set(IFF_UP | IFF_LOWER_UP | IFF_MULTICAST);
    link.operstate.set(6);
    let address = link_address_new(m_, &link, [192, 0, 2, 7].into(), None).unwrap();
    crate::dns_server::dns_server_new(
        m_,
        DnsServerType::Link,
        Some(&link),
        None,
        [192, 0, 2, 2].into(),
        0,
        0,
        None,
        crate::conf::ResolveConfigSource::Dbus,
    )
    .unwrap();
    crate::link::link_allocate_scopes(m_, &link);
    link_add_rrs(m_, &link, false);
    assert_eq!(m_.dns_scopes.len(), 5);
    assert!(link_get_dns_server(m_, &link).is_some());
    assert!(manager_get_dns_server(m_).is_some());

    // Our records are probed for, and found in the zones.
    let rr = address.mdns_address_rr.get().unwrap();
    assert_eq!(rr.key.name(), "foo.local");
    assert_eq!(rr.address(), Some(address.in_addr));
    for (scope, name) in [
        (&link.llmnr_ipv4_scope, "foo"),
        (&link.mdns_ipv4_scope, "foo.local"),
    ] {
        let zone = &scope.get().unwrap().zone;
        assert!(crate::dns_zone::dns_zone_contains_name(zone, name));
        let ptr = "7.2.0.192.in-addr.arpa";
        assert!(crate::dns_zone::dns_zone_contains_name(zone, ptr));
    }
    manager_refresh_rrs(m_);

    let weak = (
        Rc::downgrade(&link),
        Rc::downgrade(&address),
        Rc::downgrade(&delegate),
        Rc::downgrade(&link.dns_servers.first().unwrap()),
        Rc::downgrade(&m_.dns_servers.first().unwrap()),
    );
    let scopes: Vec<_> = m_.dns_scopes.to_vec().iter().map(Rc::downgrade).collect();
    drop((link, address, delegate, rr));
    manager_free(m);
    assert!(weak.0.upgrade().is_none());
    assert!(weak.1.upgrade().is_none());
    assert!(weak.2.upgrade().is_none());
    assert!(weak.3.upgrade().is_none());
    assert!(weak.4.upgrade().is_none());
    assert!(scopes.iter().all(|s| s.upgrade().is_none()));
}
