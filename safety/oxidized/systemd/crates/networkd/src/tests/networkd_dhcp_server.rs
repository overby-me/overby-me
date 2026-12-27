use sd_basic::conf_parser::{ConfigParseFlags, config_item_perf_lookup, config_parse_stream};
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::manager_new;
use crate::networkd_network::network_new;
use crate::networkd_network_gperf::network_network_gperf_lookup;

/// A network with the settings of the text, which is not verified.
pub(crate) fn settings(m: &Manager, text: &str) -> Network {
    let mut network = network_new(m, "/etc/systemd/network/test.network", "test");
    let sections: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix('['))
        .filter_map(|l| l.strip_suffix(']'))
        .collect();
    let lookup = config_item_perf_lookup(network_network_gperf_lookup);
    let (name, flags) = ("/etc/systemd/network/test.network", ConfigParseFlags::WARN);
    config_parse_stream(
        None,
        name,
        &mut text.as_bytes(),
        Some(&sections),
        &lookup,
        flags,
        &mut network,
    )
    .unwrap();
    network
}

/// An Ethernet interface without a carrier, that the manager knows.
pub(crate) fn add_link(m: &mut Manager, ifindex: i32, name: &str, network: Network) -> Rc<Link> {
    let link = Rc::new(link_alloc(
        ifindex,
        libc::ARPHRD_ETHER,
        name,
        None,
        String::new(),
    ));
    *link.hw_addr.borrow_mut() = HwAddrData::new(&[0x02, 0, 0, 0, 0, ifindex as u8]).unwrap();
    *link.network_cell.borrow_mut() = Some(Rc::new(network));
    link.state.set(LinkState::Configuring);
    m.links_by_index.insert(ifindex, Rc::clone(&link));
    m.links_by_name.insert(name.into(), Rc::clone(&link));
    link
}

fn adjust(m: &mut Manager, text: &str) -> (Network, IndexSet<Rc<Address>>) {
    let mut network = settings(m, text);
    network
        .addresses_by_section
        .values_mut()
        .for_each(|a| address_section_verify(Rc::get_mut(a).unwrap()).unwrap());
    let mut addresses = network.addresses_by_section.values().cloned().collect();
    network_adjust_dhcp_server(m, &mut network, &mut addresses).unwrap();
    (network, addresses)
}

#[test]
fn address_of_the_server() {
    let m = &mut manager_new(true).unwrap();

    let (network, _) = adjust(m, "[Network]\nAddress=192.0.2.1/24\n");
    assert!(network.dhcp_server_address.is_none());

    let addresses = "Address=fd00::1/64\nAddress=127.0.0.2/8\nAddress=169.254.1.1/16\n";
    let (network, _) = adjust(m, &format!("[Network]\nDHCPServer=yes\n{addresses}"));
    assert!(!network.dhcp_server && network.dhcp_server_address.is_none());

    let (network, all) = adjust(
        m,
        &format!("[Network]\nDHCPServer=yes\n{addresses}Address=192.0.2.1/24\n"),
    );
    let address = network.dhcp_server_address.unwrap();
    assert_eq!(
        (address.in_addr, all.len()),
        ("192.0.2.1".parse().unwrap(), 4)
    );
    assert!(address.used_by_dhcp_server.get());
    assert!(
        network
            .addresses_by_section
            .values()
            .any(|a| Rc::ptr_eq(a, &address))
    );

    // One that is there already, and others that are added.
    let text = "[Network]\nDHCPServer=yes\nAddress=192.0.2.1/24\n[DHCPServer]\nServerAddress=";
    let (network, all) = adjust(m, &format!("{text}192.0.2.1/24\n"));
    assert!(Rc::ptr_eq(&network.dhcp_server_address.unwrap(), &all[0]));
    assert_eq!(all.len(), 1);
    for (address, requested_as_null) in [("198.51.100.1/25", false), ("0.0.0.0/24", true)] {
        let (network, all) = adjust(m, &format!("{text}{address}\n"));
        let a = network.dhcp_server_address.unwrap();
        assert_eq!(format!("{}/{}", a.in_addr, a.prefixlen.get()), address);
        assert_eq!(
            (a.requested_as_null.get(), a.used_by_dhcp_server.get()),
            (requested_as_null, true)
        );
        assert_eq!(
            a.section,
            Some(ConfigSection::new("/etc/systemd/network/test.network", 4))
        );
        assert!(all.contains(&a) && all.len() == 2);
        assert_eq!(network.addresses_by_section.len(), 2);
    }
}

#[test]
fn deprecated_relay_settings() {
    let m = &mut manager_new(true).unwrap();
    let text = "[Network]\nDHCPServer=yes\nAddress=192.0.2.1/24\n[DHCPServer]\nServerAddress=192.0.2.1/24\n\
                RelayTarget=198.51.100.1\nRelayAgentRemoteId=string:foo\n";
    let (network, _) = adjust(m, text);
    assert!(!network.dhcp_server);
    assert_eq!(
        network.dhcp_relay_interface_mode,
        Some(DhcpRelayInterfaceMode::Compat)
    );
    assert_eq!(
        network.dhcp_relay_agent_address_in_addr,
        Some("192.0.2.1".parse().unwrap())
    );
    assert_eq!(
        m.dhcp_relay_server_address,
        Some("198.51.100.1".parse().unwrap())
    );
    assert_eq!(m.dhcp_relay_remote_id, b"foo");

    // What is in networkd.conf, or was set by another file, stays.
    adjust(
        m,
        &text
            .replace("198.51.100.1", "198.51.100.2")
            .replace("foo", "bar"),
    );
    assert_eq!(
        m.dhcp_relay_server_address,
        Some("198.51.100.1".parse().unwrap())
    );
    assert_eq!(m.dhcp_relay_remote_id, b"foo");
}

/// The names of upstream's table, as test-network-tables prints them.
#[test]
fn server_types() {
    let tables = include_str!("network-tables.txt");
    let names = tables
        .lines()
        .find_map(|l| l.strip_prefix("dhcp_lease_server_type: "))
        .unwrap();
    assert_eq!(
        DhcpLeaseServerType::ALL
            .map(dhcp_lease_server_type_to_string)
            .join(","),
        names
    );
}

#[test]
fn parsers() {
    let m = manager_new(true).unwrap();
    let parse = |lines: &str| settings(&m, &format!("[DHCPServer]\n{lines}\n"));

    let dns = |lines: &str| parse(lines).dhcp_server_emit[0].addresses.clone();
    let (a, b) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
    assert_eq!(
        dns("DNS=192.0.2.1 foo 0.0.0.0 ::1 _server_address\nDNS=192.0.2.2"),
        [a, Ipv4Addr::UNSPECIFIED, b]
    );
    assert!(dns("DNS=192.0.2.1\nDNS=").is_empty());
    let network = parse("NTP=192.0.2.1\nEmitNTP=no\nLPR=192.0.2.2\nEmitLPR=yes");
    let emit = |i: usize| {
        (
            network.dhcp_server_emit[i].emit,
            &network.dhcp_server_emit[i].addresses[..],
        )
    };
    assert_eq!((emit(1), emit(5)), ((false, &[a][..]), (true, &[b][..])));

    let address = |lines: &str| {
        let n = parse(lines);
        (
            n.dhcp_server_address_in_addr,
            n.dhcp_server_address_prefixlen,
        )
    };
    for bad in ["", "foo", "127.0.0.1/8", "169.254.0.1/16", "fd00::1/64"] {
        assert_eq!(
            address(&format!("ServerAddress={bad}")),
            (Ipv4Addr::UNSPECIFIED, 0),
            "{bad}"
        );
    }
    assert_eq!(
        address("ServerAddress=192.0.2.1/25\nServerAddress=foo"),
        (a, 25)
    );

    let usec = |lines: &str| parse(lines).dhcp_server_ipv6_only_preferred_usec;
    assert_eq!(
        usec("IPv6OnlyPreferredSec=10min\nIPv6OnlyPreferredSec=foo"),
        600 * USEC_PER_SEC
    );
    assert_eq!(usec("IPv6OnlyPreferredSec=10min\nIPv6OnlyPreferredSec="), 0);

    use DhcpServerPersistLeases as P;
    for (s, expected) in [
        ("yes", Some(P::Yes)),
        ("1", Some(P::Yes)),
        ("off", Some(P::No)),
        ("runtime", Some(P::Runtime)),
        ("foo", None),
        ("", None),
    ] {
        assert_eq!(
            parse(&format!("PersistLeases={s}")).dhcp_server_persist_leases,
            expected,
            "{s}"
        );
    }
}

#[test]
fn static_leases() {
    let m = manager_new(true).unwrap();
    let section = "[DHCPServerStaticLease]\n";
    let mut network = settings(
        &m,
        &[
            "Address=192.0.2.10\nMACAddress=00:11:22:33:44:55\nHostname=foo\n",
            "Address=192.0.2.11\n",
            "MACAddress=00:11:22:33:44:56\n",
            "Address=0.0.0.0\nAddress=192.0.2.12\nMACAddress=00:11:22:33:44:57\n",
            "Address=192.0.2.13\nMACAddress=01:11:22:33:44:58\n",
            "Address=192.0.2.14\nMACAddress=00:11:22:33:44:59\nHostname=foo_bar\n",
        ]
        .map(|s| format!("{section}{s}"))
        .concat(),
    );
    assert_eq!(network.dhcp_static_leases_by_section.len(), 6);
    crate::networkd_dhcp_server_static_lease::network_drop_invalid_static_leases(&mut network);
    let leases: Vec<_> = network.dhcp_static_leases_by_section.values().collect();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].address, Ipv4Addr::new(192, 0, 2, 10));
    assert_eq!(leases[0].client_id, [1, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
    assert_eq!(leases[0].hostname.as_deref(), Some("foo"));
}

/// Everything up to the point where the server would open its sockets, for which the interface needs a carrier.
#[test]
fn configure() {
    let m = &mut manager_new(true).unwrap();
    let text = "[Network]\nDHCPServer=yes\nAddress=192.0.2.1/24\n[DHCPServer]\nPoolOffset=10\nPoolSize=20\n\
                BootServerAddress=192.0.2.3\nBootServerName=foo.example\nBootFilename=/bar\nRouter=192.0.2.4\n\
                Timezone=Europe/Berlin\nDomain=example.com\nMaxLeaseTimeSec=1h\nDefaultLeaseTimeSec=30min\n\
                [DHCPServerStaticLease]\nAddress=192.0.2.5\nMACAddress=00:11:22:33:44:55\nHostname=foo\n";
    let (network, _) = adjust(m, text);
    let address = network.dhcp_server_address.clone().unwrap();
    let link = add_link(m, 7, "veth99", network);

    assert_eq!(dhcp4_server_configure(m, &link), Err(Errno::ENOENT));
    let server = link.dhcp_server.take().unwrap();
    server.free(m);

    link.addresses_set.borrow_mut().insert(address);
    dhcp4_server_configure(m, &link).unwrap();
    let server = link.dhcp_server.borrow().clone().unwrap();
    assert_eq!(
        (
            server.pool_offset(),
            server.pool_size(),
            server.is_running()
        ),
        (10, 20, false)
    );
    assert_eq!(dhcp4_server_configure(m, &link), Err(Errno::EBUSY));
    manager_toggle_dhcp4_server_state(m, true);
    assert!(!server.is_running());

    // It is there already, hence there is nothing to request.
    link_request_dhcp_server(m, &link).unwrap();
    assert!(m.request_queue.list().is_empty());
}

#[test]
fn servers_of_the_uplink() {
    let m = &mut manager_new(true).unwrap();
    let uplink_settings =
        "[Network]\nDNS=192.0.2.53 127.0.0.53 fd00::53\nNTP=192.0.2.123 ntp.example.com\n";
    let uplink_network = settings(m, uplink_settings);
    let uplink = add_link(m, 1, "uplink", uplink_network);
    let network = settings(m, "[DHCPServer]\nUplinkInterface=uplink\n");
    let link = add_link(m, 2, "downlink", network);
    assert!(Rc::ptr_eq(
        &dhcp_server_find_uplink(m, &link).unwrap().unwrap(),
        &uplink
    ));
    for (setting, found) in [
        ("foo", Err(Errno::ENODEV)),
        (":none", Ok(false)),
        (":auto", Ok(false)),
    ] {
        let network = settings(m, &format!("[DHCPServer]\nUplinkInterface={setting}\n"));
        *link.network_cell.borrow_mut() = Some(Rc::new(network));
        assert_eq!(
            dhcp_server_find_uplink(m, &link).map(|l| l.is_some()),
            found,
            "{setting}"
        );
    }

    // The server tells whether these are others than before.
    let server = DhcpServer::new(2).unwrap();
    for (what, address) in [
        (DhcpLeaseServerType::Dns, Ipv4Addr::new(192, 0, 2, 53)),
        (DhcpLeaseServerType::Ntp, Ipv4Addr::new(192, 0, 2, 123)),
    ] {
        link_push_uplink_to_dhcp_server(&uplink, what, &server).unwrap();
        assert_eq!(server.set_servers(what, &[address]), Ok(false));
    }
}

#[test]
fn saved_address() {
    let m = &mut manager_new(true).unwrap();
    let (network, _) = adjust(
        m,
        "[Network]\nDHCPServer=yes\n[DHCPServer]\nServerAddress=0.0.0.0/24\n",
    );
    let address = network.dhcp_server_address.clone().unwrap();
    let link = add_link(m, 7, "veth99", network);
    m.dhcp_server_persist_leases = DhcpServerPersistLeases::Yes;
    let acquire =
        |m: &Manager, a: &Address| address_acquire_from_dhcp_server_leases_file(m, &link, a);
    assert_eq!(acquire(m, &address), Err(Errno::EBUSY));

    let dir = mkdtemp_malloc(None).unwrap();
    m.persistent_storage_fd = Some(File::open(&dir).unwrap().into());
    assert_eq!(acquire(m, &address), Err(Errno::ENOENT));

    std::fs::create_dir(format!("{dir}/dhcp-server-lease")).unwrap();
    let lease_file = format!("{dir}/dhcp-server-lease/veth99");
    std::fs::write(&lease_file, "foo").unwrap();
    assert!(acquire(m, &address).is_err_and(|e| e != Errno::ENOENT));

    let boot_id = sd_basic::id128::sd_id128_get_boot().unwrap();
    let contents = |prefixlen| {
        format!(
            "{{\"BootID\":\"{boot_id}\",\"Address\":[192,0,2,1],\"PrefixLength\":{prefixlen},\"Leases\":[]}}"
        )
    };
    std::fs::write(&lease_file, contents(24)).unwrap();
    assert_eq!(acquire(m, &address), Ok(Ipv4Addr::new(192, 0, 2, 1)));
    std::fs::write(&lease_file, contents(25)).unwrap();
    assert_eq!(acquire(m, &address), Err(Errno::ENOENT));
    assert_eq!(
        acquire(m, &Address::new(Ipv4Addr::UNSPECIFIED.into(), 25)),
        Err(Errno::ENOENT)
    );

    m.dhcp_server_persist_leases = DhcpServerPersistLeases::No;
    assert_eq!(acquire(m, &address), Err(Errno::ENOENT));
    std::fs::remove_dir_all(&dir).unwrap();
}
