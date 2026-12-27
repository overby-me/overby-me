use sd_basic::time::{USEC_PER_WEEK, usec_add};

use super::*;
use crate::networkd_address_pool::address_pool_setup_default;
use crate::networkd_manager::manager_new;
use crate::networkd_network::network_verify;
use crate::test_util::{
    in_own_network, ip, manager_with_dummy, new_link, parse_network, run_until,
};

fn address(a: &str) -> Address {
    let p = sd_basic::in_addr_util::in_addr_prefix_from_string_auto(a).unwrap();
    Address::new(p.address, p.prefixlen)
}

#[test]
fn format_lifetimes() {
    let now_usec = now(libc::CLOCK_BOOTTIME);
    assert_eq!(format_lifetime(now_usec), "for 0");
    assert_eq!(format_lifetime(USEC_INFINITY), "forever");
    // What these print depends on how fast the test is.
    println!(
        "{}",
        format_lifetime(usec_add(now_usec, 2 * USEC_PER_SEC - 1))
    );
    println!(
        "{}",
        format_lifetime(usec_add(now_usec, 3 * USEC_PER_WEEK + USEC_PER_SEC - 1))
    );
}

/// `TEST(config_parse_address)` of test-networkd-conf.c.
#[test]
fn config_parse_addresses() {
    let check = |rvalue: &str, expected: Option<(&str, u8)>| {
        let mut m = manager_new(true).unwrap();
        let mut network = parse_network(
            &m,
            &format!("[Match]\nName=*\n[Address]\nAddress={rvalue}\n"),
        );
        assert_eq!(network.addresses_by_section.len(), 1);
        network_verify(&mut m, &mut network).unwrap();
        let found = network
            .addresses_by_section
            .values()
            .map(|a| (a.family, a.in_addr, a.prefixlen.get()));
        let expected = expected.map(|(a, prefixlen)| {
            let a: IpAddr = a.parse().unwrap();
            (in_addr_family(a), a, prefixlen)
        });
        assert_eq!(
            found.collect::<Vec<_>>(),
            Vec::from_iter(expected),
            "{rvalue}"
        );
    };
    for invalid in [
        "",
        "/",
        "/8",
        "1.2.3.4/33",
        "1.2.3.4/-1",
        "::1/129",
        "::1/-1",
    ] {
        check(invalid, None);
    }
    check("1.2.3.4", Some(("1.2.3.4", 32)));
    check("::1", Some(("::1", 128)));
    for prefixlen in [0, 1, 2, 32] {
        check(
            &format!("1.2.3.4/{prefixlen}"),
            Some(("1.2.3.4", prefixlen)),
        );
    }
    for prefixlen in [0, 1, 2, 32, 33, 64, 128] {
        check(&format!("::1/{prefixlen}"), Some(("::1", prefixlen)));
    }
}

#[test]
fn flags() {
    assert_eq!(address_flags_to_string(0, AF_INET), "");
    assert_eq!(
        address_flags_to_string(IFA_F_SECONDARY | IFA_F_PERMANENT, AF_INET),
        "secondary,permanent"
    );
    assert_eq!(
        address_flags_to_string(IFA_F_SECONDARY | IFA_F_TENTATIVE, AF_INET6),
        "temporary,tentative"
    );
}

/// Two addresses are the same if the kernel cannot have both.
#[test]
fn equality() {
    let with_peer = |a, peer: &str| {
        let a = address(a);
        a.in_addr_peer.set(Some(peer.parse().unwrap()));
        a
    };
    let hash = |a: &Address| {
        let mut state = std::hash::DefaultHasher::new();
        a.hash(&mut state);
        state.finish()
    };
    for (a, b, equal) in [
        (address("10.0.0.1/24"), address("10.0.0.1/24"), true),
        (address("10.0.0.1/24"), address("10.0.0.1/16"), false),
        (address("10.0.0.1/24"), address("10.0.0.2/24"), false),
        (
            address("10.0.0.1/24"),
            with_peer("10.0.0.1/24", "10.0.0.2"),
            true,
        ),
        (
            address("10.0.0.1/24"),
            with_peer("10.0.0.1/24", "10.0.1.2"),
            false,
        ),
        (address("fd00::1/64"), address("fd00::1/128"), true),
        (
            address("fd00::1/64"),
            with_peer("fd00::1/64", "fd01::1"),
            true,
        ),
        (address("fd00::1/64"), address("fd00::2/64"), false),
        (address("::/64"), address("::/73"), false),
        (address("0.0.0.0/24"), address("::/24"), false),
    ] {
        assert_eq!(
            a == b,
            equal,
            "{} {}",
            a.to_string_with_prefixlen(),
            b.to_string_with_prefixlen()
        );
        assert!(!equal || hash(&a) == hash(&b));
    }
}

/// Parts of 25-address-static.network of upstream's integration tests.
const STATIC: &str = "
[Network]
Address=10.1.2.3/16
Address=2001:db8:0:f101::15/64
# These are ignored.
Address=hogehoge

[Address]
Address=10.3.1.1/24
Label=label1

[Address]
Address=10.4.1.1/24
Broadcast=no

[Address]
Address=10.4.2.1/24
Broadcast=yes

[Address]
Address=10.4.3.1/24
Broadcast=10.4.3.63

[Address]
Address=10.4.4.1/24
Broadcast=yes
Broadcast=
Broadcast=::1

[Address]
Address=2001:db8:0:f101::2/64
Broadcast=::1

[Address]
Address=10.5.1.1/24
Peer=10.5.1.101/24

[Address]
Address=2001:db8:0:f103::1/128
Peer=2001:db8:0:f103::101/128

[Address]
# The family has to be the same.
Address=10.5.4.1/24
Peer=2001:db8:0:f103::10/128

[Address]
Address=2001:db8:0:f103::4/64
Peer=192.168.0.1

[Address]
Address=10.5.5.1/24
Peer=hoge

[Address]
Address=10.6.1.1/24
Scope=global

[Address]
Address=10.6.2.1/24
Scope=link

[Address]
Address=10.7.2.1/24
PreferredLifetime=0

[Address]
Address=2001:db8:0:f104::2/64
PreferredLifetime=0

[Address]
Address=10.8.1.1/24
RouteMetric=128

[Address]
Address=10.8.2.1/24
RouteMetric=hoge

[Address]
Address=2001:db8:0:f105::1/64
RouteMetric=128

[Address]
Address=10.9.1.1/24
AddPrefixRoute=no

[Address]
# Not for IPv4.
Address=10.9.3.1/24
HomeAddress=yes
ManageTemporaryAddress=yes

[Address]
Address=2001:db8:0:f106::2/64
HomeAddress=yes
ManageTemporaryAddress=yes
AddPrefixRoute=yes

[Address]
Address=0.0.0.0/16
Label=subnet16

[Address]
Address=0.0.0.0/32
Label=host32

[Address]
Address=::/73

[Address]
Address=::/128
";

/// What is invalid is what upstream's integration test does not expect to see.
#[test]
fn sections() {
    let m = manager_new(true).unwrap();
    let mut network = parse_network(&m, STATIC);
    let mut kept = Vec::new();
    for a in network.addresses_by_section.values_mut() {
        let a = Rc::get_mut(a).unwrap();
        if address_section_verify(a).is_ok() {
            kept.push((
                a.to_string_with_prefixlen(),
                a.scope.get(),
                a.flags.get(),
                a.requested_as_null.get(),
            ));
        }
    }
    let (global, home) = (RT_SCOPE_UNIVERSE, IFA_F_HOMEADDRESS | IFA_F_MANAGETEMPADDR);
    let expected = [
        ("10.1.2.3/16", global, 0, false),
        ("2001:db8:0:f101::15/64", global, 0, false),
        ("10.3.1.1/24", global, 0, false),
        ("10.4.1.1/24", global, 0, false),
        ("10.4.2.1/24", global, 0, false),
        ("10.4.3.1/24", global, 0, false),
        ("10.5.1.1/24", global, 0, false),
        ("2001:db8:0:f103::1/128", global, 0, false),
        ("10.6.1.1/24", global, 0, false),
        ("10.6.2.1/24", RT_SCOPE_LINK, 0, false),
        ("10.7.2.1/24", global, 0, false),
        ("2001:db8:0:f104::2/64", global, 0, false),
        ("10.8.1.1/24", global, 0, false),
        ("2001:db8:0:f105::1/64", global, 0, false),
        ("10.9.1.1/24", global, IFA_F_NOPREFIXROUTE, false),
        ("2001:db8:0:f106::2/64", global, home, false),
        ("0.0.0.0/16", global, 0, true),
        ("0.0.0.0/32", global, 0, true),
        ("::/73", global, 0, true),
        ("::/128", global, 0, true),
    ];
    assert_eq!(
        kept,
        expected.map(|(a, scope, flags, null)| (a.to_owned(), scope, flags, null))
    );
}

/// What follows from the address if it is not set.
#[test]
fn section_defaults() {
    let verify = |text: &str| {
        let m = manager_new(true).unwrap();
        let network = parse_network(&m, &format!("[Address]\n{text}"));
        let mut a = address_from_section(&network);
        address_section_verify(&mut a).map(|()| a)
    };
    for (text, scope, dad, flags) in [
        (
            "Address=10.0.0.1/8",
            RT_SCOPE_UNIVERSE,
            AddressFamily::NO,
            0,
        ),
        ("Address=127.0.0.2/8", RT_SCOPE_HOST, AddressFamily::NO, 0),
        (
            "Address=169.254.1.1/16",
            RT_SCOPE_LINK,
            AddressFamily::IPV4,
            0,
        ),
        ("Address=fe80::1/64", RT_SCOPE_LINK, AddressFamily::IPV6, 0),
        (
            "Address=fd00::1/64\nDuplicateAddressDetection=none",
            RT_SCOPE_UNIVERSE,
            AddressFamily::NO,
            IFA_F_NODAD,
        ),
        // For historical reasons.
        (
            "Address=10.0.0.1/8\nDuplicateAddressDetection=no",
            RT_SCOPE_UNIVERSE,
            AddressFamily::YES,
            0,
        ),
        (
            "Address=10.0.0.1/8\nScope=link\nScope=",
            RT_SCOPE_UNIVERSE,
            AddressFamily::NO,
            0,
        ),
    ] {
        let a = verify(text).unwrap();
        let found = (a.scope.get(), a.duplicate_address_detection, a.flags.get());
        assert_eq!(found, (scope, dad, flags), "{text}");
    }

    // The networks of the pool for null addresses.
    assert!(verify("Address=0.0.0.0/7").is_err() && verify("Address=0.0.0.0/8").is_ok());
    assert!(verify("Address=::/63").is_err() && verify("Address=::/64").is_ok());
    assert!(verify("Label=foo").is_err());

    // Without a use these are only ignored.
    assert_eq!(
        verify("Address=10.0.0.1/31\nBroadcast=10.0.0.255")
            .unwrap()
            .broadcast
            .get(),
        Ipv4Addr::UNSPECIFIED
    );
    assert_eq!(
        verify("Address=fd00::1/64\nLabel=foo").unwrap().label,
        RefCell::new(None)
    );
    // An empty Address= also removes the peer.
    let a = verify("Address=10.0.0.1/8\nPeer=10.0.0.2/8\nAddress=\nAddress=fd00::1/64").unwrap();
    assert_eq!(
        (a.in_addr_peer.get(), a.to_string_with_prefixlen()),
        (None, "fd00::1/64".into())
    );
}

/// What is specified later wins, and an empty Address= in [Network] clears all.
#[test]
fn duplicates() {
    let mut m = manager_new(true).unwrap();
    let mut left = |text: &str| {
        let mut network = parse_network(&m, text);
        network_drop_invalid_addresses(&mut m, &mut network).unwrap();
        let kept = network.addresses_by_section.values();
        kept.map(|a| (a.to_string_with_prefixlen(), a.label.borrow().clone()))
            .collect::<Vec<_>>()
    };
    let first = "[Address]\nAddress=10.0.0.1/24\nLabel=first\n[Address]\nAddress=10.0.0.2/24\n";
    let second = "[Address]\nAddress=10.0.0.1/24\nLabel=second\n";
    let expected = [
        ("10.0.0.2/24".to_owned(), None),
        ("10.0.0.1/24".to_owned(), Some("second".to_owned())),
    ];
    assert_eq!(left(&format!("{first}{second}")), expected);
    assert_eq!(
        left(&format!("{first}[Network]\nAddress=\n{second}")),
        expected[1..]
    );
    assert_eq!(
        left("[Address]\nAddress=0.0.0.0/24\n[Address]\nAddress=0.0.0.0/16\n").len(),
        2
    );
}

fn address_from_section(network: &Network) -> Address {
    Address::clone(&network.addresses_by_section[0])
}

#[test]
fn broadcast() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "dummy98", network);
    let get = |a: &str, set_broadcast| {
        address_get_broadcast(
            &Address {
                set_broadcast,
                ..address(a)
            },
            &link,
        )
        .map(|b| b.to_string())
    };
    assert_eq!(get("10.0.0.1/24", None), Ok("10.0.0.255".into()));
    assert_eq!(get("10.0.0.1/24", Some(false)), Ok("0.0.0.0".into()));
    assert_eq!(get("10.0.0.1/30", Some(true)), Ok("10.0.0.3".into()));
    assert_eq!(get("10.0.0.1/31", Some(true)), Ok("0.0.0.0".into()));
    assert_eq!(get("0.0.0.0/24", None), Err(Errno::EAGAIN));
    assert_eq!(get("fd00::1/64", Some(true)), Ok("0.0.0.0".into()));
}

/// Null addresses can take over what was chosen for them before.
#[test]
fn updating() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "[Address]\nAddress=0.0.0.0/24");
    let mut null = address_from_section(&network);
    address_section_verify(&mut null).unwrap();
    let link = new_link(&mut m, 99, "dummy98", network);

    let existing = address("192.168.5.1/24");
    existing.broadcast.set(Ipv4Addr::new(192, 168, 5, 255));
    assert!(address_can_update(&link, &existing, &null));
    assert!(address_can_update(
        &link,
        &existing,
        &address("192.168.5.1/24")
    ));
    assert!(!address_can_update(
        &link,
        &existing,
        &address("192.168.5.1/16")
    ));
    assert!(!address_can_update(
        &link,
        &existing,
        &address("192.168.5.2/24")
    ));
    let no_broadcast = Address {
        set_broadcast: Some(false),
        ..address("192.168.5.1/24")
    };
    assert!(!address_can_update(&link, &existing, &no_broadcast));
    // The flags of IPv6 addresses can be changed.
    let no_route = |a| Address {
        flags: Cell::new(IFA_F_NOPREFIXROUTE),
        ..address(a)
    };
    assert!(!address_can_update(
        &link,
        &existing,
        &no_route("192.168.5.1/24")
    ));
    assert!(address_can_update(
        &link,
        &address("fd00::1/64"),
        &no_route("fd00::1/64")
    ));

    // The link has it, and it was requested as null.
    let existing = Rc::new(existing);
    address_attach(&link, &existing).unwrap();
    assert!(address_get(&link, &null).is_none());
    existing.requested_as_null.set(true);
    assert!(address_get(&link, &null).is_some_and(|a| Rc::ptr_eq(&a, &existing)));
    assert_eq!(
        address_attach(&link, &Rc::new(address("192.168.5.1/24"))),
        Err(Errno::EEXIST)
    );
}

#[test]
fn searching() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "dummy98", network);
    let with_peer = address("10.0.0.1/24");
    with_peer
        .in_addr_peer
        .set(Some("10.0.1.1".parse().unwrap()));
    for a in [address("10.0.0.1/24"), with_peer, address("fd00::1/64")] {
        address_attach(&link, &Rc::new(a)).unwrap();
    }
    let get = |a: &str, peer: Option<&str>, prefixlen| {
        let peer = peer.map(|p| p.parse().unwrap());
        let (l, a) = manager_get_address_full(&m, a.parse().unwrap(), peer, prefixlen)?;
        assert!(Rc::ptr_eq(&l, &link));
        Some(a.in_addr_peer.get().is_some())
    };
    assert!(get("10.0.0.1", None, 0).is_some());
    assert_eq!(get("10.0.0.1", Some("10.0.1.1"), 0), Some(true));
    assert_eq!(get("10.0.0.1", Some("10.0.1.1"), 24), Some(true));
    // This stands for no peer.
    assert_eq!(get("10.0.0.1", Some("0.0.0.0"), 0), Some(false));
    assert_eq!(get("10.0.0.1", Some("0.0.0.0"), 24), Some(false));
    assert_eq!(get("10.0.0.1", None, 16), None);
    assert_eq!(get("fd00::1", None, 0), Some(false));
    assert_eq!(get("fd00::1", Some("::"), 64), Some(false));
    assert_eq!(get("fd00::1", Some("fd00::2"), 0), None);
    assert_eq!(get("fd00::1", None, 128), None);
}

#[test]
fn the_first_address_is_removed_last() {
    let mut m = manager_new(true).unwrap();
    m.rtnl = Some(EventNetlink::new(Netlink::open().unwrap()));
    let network = parse_network(&m, "[Match]\nName=*\n");
    let link = new_link(&mut m, 5, "test0", network);
    let addresses = ["10.3.3.1/24", "10.3.3.2/24", "10.3.3.3/24"];
    for a in addresses {
        let a = address(a);
        a.source.set(NetworkConfigSource::Static);
        a.enter_configured();
        link.addresses_set.borrow_mut().insert(Rc::new(a));
    }
    link_drop_static_addresses(&mut m, &link).unwrap();
    let removed: Vec<_> = m
        .remove_request_queue
        .iter_mut()
        .map(|req| req.message().read_in_addr(IFA_LOCAL, AF_INET).unwrap())
        .collect();
    let expected: Vec<_> = addresses.iter().rev().map(|a| address(a).in_addr).collect();
    assert_eq!(removed, expected);
}

/// As the kernel sends it.
fn message(message_type: u16, a: &str, append: impl Fn(&mut Message)) -> Message {
    let nl = Netlink::open().unwrap();
    let a = address(a);
    let mut message = Message::new_addr(&nl, message_type, 99, a.family).unwrap();
    message.addr_set_prefixlen(a.prefixlen.get()).unwrap();
    message.append_in_addr(IFA_LOCAL, a.in_addr).unwrap();
    append(&mut message);
    message.rewind(&nl).unwrap();
    message
}

#[test]
fn notifications() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "dummy98", network);

    let mut new = message(RTM_NEWADDR, "10.0.0.1/24", |m| {
        m.addr_set_scope(RT_SCOPE_LINK).unwrap();
        // Without a peer it is the address itself.
        m.append_in_addr(IFA_ADDRESS, Ipv4Addr::new(10, 0, 0, 1).into())
            .unwrap();
        m.append_in_addr(IFA_BROADCAST, Ipv4Addr::new(10, 0, 0, 255).into())
            .unwrap();
        m.append_string(IFA_LABEL, "foo").unwrap();
        m.append_u32(IFA_FLAGS, IFA_F_PERMANENT).unwrap();
        m.append_u32(IFA_RT_PRIORITY, 7).unwrap();
        m.append_cache_info(
            IFA_CACHEINFO,
            &IfaCacheinfo {
                preferred: 0,
                valid: u32::MAX,
                cstamp: 0,
                tstamp: 0,
            },
        )
        .unwrap();
    });
    assert_eq!(manager_rtnl_process_address(&mut m, &mut new), Ok(true));
    let a = link_get_address(&link, "10.0.0.1".parse().unwrap()).unwrap();
    assert_eq!(
        (a.in_addr_peer.get(), a.broadcast.get()),
        (None, Ipv4Addr::new(10, 0, 0, 255))
    );
    assert_eq!(
        (a.scope.get(), a.flags.get(), a.route_metric.get()),
        (RT_SCOPE_LINK, IFA_F_PERMANENT, 7)
    );
    assert_eq!(
        (a.lifetime_valid_usec.get(), a.lifetime_preferred_usec.get()),
        (USEC_INFINITY, 0)
    );
    assert_eq!(a.label.borrow().as_deref(), Some("foo"));
    assert!(
        address_is_ready(&link, &a)
            && link_check_addresses_ready(&link, NetworkConfigSource::Foreign)
    );
    assert!(!link_check_addresses_ready(
        &link,
        NetworkConfigSource::Static
    ));
    let degraded = LinkAddressState::Degraded;
    assert!(link_get_address_states(&link) == (degraded, LinkAddressState::Off, degraded));

    // The object stays the same.
    let mut update = message(RTM_NEWADDR, "10.0.0.1/24", |m| {
        m.append_u32(IFA_FLAGS, 0).unwrap()
    });
    assert_eq!(manager_rtnl_process_address(&mut m, &mut update), Ok(true));
    assert_eq!(
        (link.addresses().len(), a.flags.get(), a.scope.get()),
        (1, 0, RT_SCOPE_UNIVERSE)
    );

    // These are no use.
    let nl = Netlink::open().unwrap();
    let mut no_address = Message::new_addr(&nl, RTM_NEWADDR, 99, AF_INET).unwrap();
    no_address.rewind(&nl).unwrap();
    assert_eq!(
        manager_rtnl_process_address(&mut m, &mut no_address),
        Ok(false)
    );
    let mut other_link = Message::new_addr(&nl, RTM_NEWADDR, 98, AF_INET).unwrap();
    other_link.rewind(&nl).unwrap();
    assert_eq!(
        manager_rtnl_process_address(&mut m, &mut other_link),
        Ok(false)
    );
    assert_eq!(link.addresses().len(), 1);

    let mut removed = message(RTM_DELADDR, "10.0.0.1/24", |_| {});
    assert_eq!(manager_rtnl_process_address(&mut m, &mut removed), Ok(true));
    assert!(link.addresses().is_empty() && !a.exists());
}

/// Asks the kernel for all of them, and compares with what upstream's integration test expects of ip(8).
#[test]
fn static_addresses() {
    if !in_own_network("networkd_address::tests::static_addresses") {
        return;
    }
    let (mut m, link) = manager_with_dummy("");
    let mut network = parse_network(&m, STATIC);
    network_drop_invalid_addresses(&mut m, &mut network).unwrap();
    assert_eq!(network.addresses_by_section.len(), 20);
    link.network_cell.replace(Some(Rc::new(network)));
    address_pool_setup_default(&mut m);

    link_request_static_addresses(&mut m, &link).unwrap();
    assert_eq!(link.static_address_messages.get(), 20);
    let l = Rc::clone(&link);
    run_until(&mut m, |_| l.static_addresses_configured.get());

    let output = ip(&["address", "show", "dev", "dummy98"]);
    println!("{output}");
    for expected in [
        "inet 10.1.2.3/16 brd 10.1.255.255 scope global dummy98",
        "inet6 2001:db8:0:f101::15/64 scope global",
        "inet 10.3.1.1/24 brd 10.3.1.255 scope global label1",
        "inet 10.4.1.1/24 scope global dummy98",
        "inet 10.4.2.1/24 brd 10.4.2.255 scope global dummy98",
        "inet 10.4.3.1/24 brd 10.4.3.63 scope global dummy98",
        "inet 10.5.1.1 peer 10.5.1.101/24 scope global dummy98",
        "inet6 2001:db8:0:f103::1 peer 2001:db8:0:f103::101/128 scope global",
        "inet 10.6.1.1/24 brd 10.6.1.255 scope global dummy98",
        "inet 10.6.2.1/24 brd 10.6.2.255 scope link dummy98",
        "inet 10.7.2.1/24 brd 10.7.2.255 scope global deprecated dummy98",
        "inet6 2001:db8:0:f104::2/64 scope global deprecated",
        "inet 10.8.1.1/24 ",
        "inet6 2001:db8:0:f105::1/64 ",
        "inet 10.9.1.1/24 brd 10.9.1.255 scope global noprefixroute dummy98",
        "inet6 2001:db8:0:f106::2/64 scope global home mngtmpaddr",
        ".0.1/16 brd ",
        "/32 scope global host32",
        ":1/73 scope global",
        "/128 scope global",
    ] {
        assert!(output.contains(expected), "{expected}");
    }
    assert!(!output.contains("inet 0.0.0.0") && !output.contains("inet6 ::/"));

    // Without configuration they go again.
    link.network_cell
        .replace(Some(Rc::new(parse_network(&m, ""))));
    link_drop_unmanaged_addresses(&mut m, &link).unwrap();
    let l = Rc::clone(&link);
    run_until(&mut m, |_| {
        l.addresses()
            .iter()
            .all(|a| in_addr_is_link_local(a.in_addr))
    });
    assert!(!ip(&["address", "show", "dev", "dummy98"]).contains("scope global"));
}
