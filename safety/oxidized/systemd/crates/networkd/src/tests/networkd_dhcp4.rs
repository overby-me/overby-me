use std::collections::BTreeSet;

use libsystemd_network::dhcp_message::DhcpMessage;
use libsystemd_network::sd_dhcp_lease::dhcp_lease_new_from_message;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::time::{TripleTimestamp, USEC_PER_SEC};
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::manager_new;
use crate::networkd_network::network_load_one;
use crate::networkd_queue::{RequestObject, RequestType};

const HW_ADDR: [u8; 6] = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc];

const fn ip(d: u8) -> Ipv4Addr {
    Ipv4Addr::new(192, 168, 5, d)
}

fn context<'a>(lvalue: &'a str, rvalue: &'a str) -> ParseContext<'a> {
    ParseContext {
        unit: Some("network"),
        filename: "filename",
        line: 1,
        section: Some("DHCPv4"),
        section_line: 1,
        lvalue,
        ltype: 0,
        rvalue,
    }
}

/// Loads a .network file with these settings.
fn load(m: &mut Manager, text: &str) -> Rc<Network> {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/test.network");
    std::fs::write(&path, format!("[Match]\nName=veth99\n{text}")).unwrap();
    let network = network_load_one(m, &path);
    std::fs::remove_dir_all(&dir).unwrap();
    Rc::new(network.unwrap().unwrap())
}

fn setup(text: &str) -> (Manager, Rc<Link>) {
    let mut m = manager_new(true).unwrap();
    m.state.set(ManagerState::Running);
    let network = load(&mut m, text);
    let link = Rc::new(link_alloc(
        7,
        libc::ARPHRD_ETHER,
        "veth99",
        Some("veth".into()),
        String::new(),
    ));
    link.hw_addr.replace(HwAddrData::new(&HW_ADDR).unwrap());
    link.network_cell.replace(Some(network));
    m.links_by_index.insert(link.ifindex, Rc::clone(&link));
    (m, link)
}

fn client_id(client: &DhcpClient) -> Vec<u8> {
    client.get_client_id().unwrap().get_raw().unwrap().to_vec()
}

fn lease(address: Ipv4Addr, mask: Ipv4Addr, options: impl FnOnce(&mut DhcpMessage)) -> DhcpLease {
    let mut message = DhcpMessage::new();
    message.header.yiaddr = address;
    message
        .append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, ip(1))
        .unwrap();
    message
        .append_option_address(SD_DHCP_OPTION_SUBNET_MASK, mask)
        .unwrap();
    message
        .append_option_address(SD_DHCP_OPTION_ROUTER, ip(1))
        .unwrap();
    message
        .append_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, 120 * USEC_PER_SEC)
        .unwrap();
    options(&mut message);
    let mut lease = dhcp_lease_new_from_message(&*DhcpClient::new(), message).unwrap();
    lease.set_timestamp(TripleTimestamp::now());
    lease
}

fn lease_24(options: impl FnOnce(&mut DhcpMessage)) -> DhcpLease {
    lease(ip(181), Ipv4Addr::new(255, 255, 255, 0), options)
}

const fn route(dst: [u8; 4], dst_prefixlen: u8, gw: Ipv4Addr) -> DhcpRoute {
    let [a, b, c, d] = dst;
    DhcpRoute {
        dst_addr: Ipv4Addr::new(a, b, c, d),
        gw_addr: gw,
        dst_prefixlen,
    }
}

/// Like `ip route`, with the table if that is not the main one.
fn describe(route: &Route) -> String {
    assert_eq!((route.family, route.protocol), (AF_INET, RTPROT_DHCP));
    assert_eq!(
        (route.source.get(), route.provider.get()),
        (SOURCE, Some(ip(1).into()))
    );
    let mut s = match route.dst_prefixlen {
        0 => "default".to_string(),
        32 => route.dst.to_string(),
        n => format!("{}/{n}", route.dst),
    };
    if let Some(gw) = route.nexthop.gateway() {
        s += &format!(" via {gw}");
    }
    s += " proto dhcp";
    s += match route.scope {
        RT_SCOPE_UNIVERSE => "",
        RT_SCOPE_LINK => " scope link",
        RT_SCOPE_HOST => " scope host",
        scope => panic!("{scope}"),
    };
    s += &format!(" src {} metric {}", route.prefsrc, route.priority);
    if route.table != RT_TABLE_MAIN {
        s += &format!(" table {}", route.table);
    }
    s
}

/// The routes that are requested after this lease.
fn requested_routes(m: &mut Manager, link: &Rc<Link>, lease: &DhcpLease) -> BTreeSet<String> {
    dhcp4_request_address_and_routes(m, link, lease, true).unwrap();
    m.request_queue
        .iter()
        .filter_map(|req| {
            if let RequestObject::Route(route) = &req.object {
                Some(describe(route))
            } else {
                None
            }
        })
        .collect()
}

fn set<const N: usize>(routes: [&str; N]) -> BTreeSet<String> {
    routes.into_iter().map(String::from).collect()
}

/// What test_dhcp_client_ipv4_use_routes_gateway of test/test-network/systemd-networkd-tests.py expects.
#[test]
fn use_routes_and_gateway() {
    for bits in 0..16 {
        let [use_routes, use_gateway, to_servers, classless] =
            [8, 4, 2, 1].map(|bit| bits & bit != 0);
        let (mut m, link) = setup(&format!(
            "[Network]\nDHCP=ipv4\n[DHCPv4]\nUseRoutes={use_routes}\nUseGateway={use_gateway}\n\
             RoutesToDNS={to_servers}\nRoutesToNTP={to_servers}\n"
        ));
        let lease = lease_24(|message| {
            let dns = [ip(10), Ipv4Addr::new(8, 8, 8, 8)];
            let ntp = [ip(11), Ipv4Addr::new(9, 9, 9, 9)];
            message
                .append_option_addresses(SD_DHCP_OPTION_DOMAIN_NAME_SERVER, &dns)
                .unwrap();
            message
                .append_option_addresses(SD_DHCP_OPTION_NTP_SERVER, &ntp)
                .unwrap();
            // The server sends them only to those who ask for them.
            if !use_routes {
                return;
            }
            let routes = [
                Ipv4Addr::new(192, 168, 6, 100),
                ip(2),
                Ipv4Addr::new(8, 8, 8, 8),
                ip(3),
            ];
            message
                .append_option_addresses(SD_DHCP_OPTION_STATIC_ROUTE, &routes)
                .unwrap();
            if classless {
                let routes = [
                    route([0, 0, 0, 0], 0, ip(4)),
                    route([8, 0, 0, 0], 8, ip(5)),
                    route([192, 168, 5, 64], 26, ip(5)),
                ];
                message
                    .append_option_routes(SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE, &routes)
                    .unwrap();
            }
        });

        let mut expected = Vec::new();
        if use_routes && classless {
            expected.extend([
                "default via 192.168.5.4",
                "8.0.0.0/8 via 192.168.5.5",
                "192.168.5.64/26 via 192.168.5.5",
            ]);
            expected.extend(["192.168.5.4", "192.168.5.5"]);
        } else if use_routes {
            expected.extend([
                "192.168.6.0/24 via 192.168.5.2",
                "8.0.0.0/8 via 192.168.5.3",
            ]);
            expected.extend(["192.168.5.2", "192.168.5.3"]);
        }
        let router_is_used = !classless || !use_routes;
        if router_is_used && use_gateway {
            expected.push("default via 192.168.5.1");
        }
        if router_is_used && (use_gateway || to_servers) {
            expected.push("192.168.5.1");
        }
        if to_servers {
            expected.extend(["192.168.5.10", "192.168.5.11"]);
            expected.extend(match (use_routes, classless) {
                (true, true) => ["8.8.8.8 via 192.168.5.5", "9.9.9.9 via 192.168.5.4"],
                (true, false) => ["8.8.8.8 via 192.168.5.3", "9.9.9.9 via 192.168.5.1"],
                (false, _) => ["8.8.8.8 via 192.168.5.1", "9.9.9.9 via 192.168.5.1"],
            });
        }
        let expected: BTreeSet<String> = expected
            .into_iter()
            .map(|r| {
                let scope = if r.contains("via") { "" } else { " scope link" };
                format!("{r} proto dhcp{scope} src 192.168.5.181 metric 1024")
            })
            .collect();
        assert_eq!(
            requested_routes(&mut m, &link, &lease),
            expected,
            "routes={use_routes} gateway={use_gateway} servers={to_servers} classless={classless}"
        );
    }
}

/// test_dhcp_client_ipv4_rfc3021
#[test]
fn address_of_the_network_is_ours() {
    let (mut m, link) = setup("[Network]\nDHCP=ipv4\n");
    let lease = lease(ip(0), Ipv4Addr::new(255, 255, 255, 254), |message| {
        let routes = [route([192, 168, 5, 0], 25, ip(1))];
        message
            .append_option_routes(SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE, &routes)
            .unwrap();
    });
    let expected = set([
        "192.168.5.0/25 via 192.168.5.1 proto dhcp src 192.168.5.0 metric 1024",
        "192.168.5.1 proto dhcp scope link src 192.168.5.0 metric 1024",
    ]);
    assert_eq!(requested_routes(&mut m, &link, &lease), expected);
}

#[test]
fn routes_without_gateway() {
    let (mut m, link) = setup("[Network]\nDHCP=ipv4\n");
    let lease = lease_24(|message| {
        let routes = [
            route([127, 1, 0, 0], 16, ip(4)),
            route([192, 168, 5, 181], 32, ip(4)),
            route([10, 0, 0, 0], 8, Ipv4Addr::UNSPECIFIED),
        ];
        message
            .append_option_routes(SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE, &routes)
            .unwrap();
    });
    let expected = set([
        "127.1.0.0/16 proto dhcp scope host src 0.0.0.0 metric 1024",
        "192.168.5.181 proto dhcp scope host src 192.168.5.181 metric 1024",
        "10.0.0.0/8 proto dhcp scope link src 192.168.5.181 metric 1024",
    ]);
    assert_eq!(requested_routes(&mut m, &link, &lease), expected);
}

/// 25-dhcp-client-ipv4-only.network, without the settings that nothing here depends on, and what test_dhcp_client_ipv4_only expects.
#[test]
fn own_table_and_semi_static_routes() {
    let (mut m, link) = setup(
        "[Network]\nDHCP=ipv4\n\
         [DHCPv4]\nRoutesToDNS=yes\nRouteTable=211\nRouteMetric=24\nLabel=test-label\nSendDecline=yes\n\
         NetLabel=system_u:object_r:root_t:s0\n\
         [Route]\nDestination=192.168.6.0/24\n\
         [Route]\nGateway=_dhcp4\nDestination=192.0.2.0/24\n\
         [Route]\nGateway=_dhcp4\nDestination=198.51.100.0/24\nTable=212\n",
    );
    let lease = lease_24(|message| {
        message
            .append_option_addresses(SD_DHCP_OPTION_DOMAIN_NAME_SERVER, &[ip(6), ip(7)])
            .unwrap();
        message
            .append_option_address(SD_DHCP_OPTION_BROADCAST, ip(255))
            .unwrap();
    });
    let expected = set([
        "default via 192.168.5.1 proto dhcp src 192.168.5.181 metric 24 table 211",
        "192.168.5.0/24 proto dhcp scope link src 192.168.5.181 metric 24 table 211",
        "192.168.5.1 proto dhcp scope link src 192.168.5.181 metric 24 table 211",
        "192.168.5.6 proto dhcp scope link src 192.168.5.181 metric 24 table 211",
        "192.168.5.7 proto dhcp scope link src 192.168.5.181 metric 24 table 211",
        "192.0.2.0/24 via 192.168.5.1 proto dhcp src 192.168.5.181 metric 24 table 211",
        "192.168.5.0/24 proto dhcp scope link src 192.168.5.181 metric 24 table 212",
        "192.168.5.1 proto dhcp scope link src 192.168.5.181 metric 24 table 212",
        "198.51.100.0/24 via 192.168.5.1 proto dhcp src 192.168.5.181 metric 24 table 212",
    ]);
    assert_eq!(requested_routes(&mut m, &link, &lease), expected);

    let address = m.request_queue.iter().find_map(|req| match &req.object {
        RequestObject::Address(address) => Some(Rc::clone(address)),
        _ => None,
    });
    let address = address.unwrap();
    assert_eq!(
        (address.in_addr, address.prefixlen.get()),
        (ip(181).into(), 24)
    );
    assert_eq!(
        (address.source.get(), address.provider.get()),
        (SOURCE, Some(ip(1).into()))
    );
    assert_eq!(
        (address.broadcast.get(), address.route_metric.get()),
        (ip(255), 24)
    );
    assert_eq!(address.label.borrow().as_deref(), Some("test-label"));
    assert_eq!(
        address.netlabel.borrow().as_deref(),
        Some("system_u:object_r:root_t:s0")
    );
    assert_eq!(address.duplicate_address_detection, AddressFamily::IPV4);
    assert_ne!(
        address.flags.get() & IFA_F_NOPREFIXROUTE,
        0,
        "the kernel would add it to the main table"
    );
    assert_eq!(
        address.lifetime_valid_usec.get(),
        lease.get_lifetime_timestamp(libc::CLOCK_BOOTTIME).unwrap()
    );
    assert_eq!(address.lifetime_preferred_usec, address.lifetime_valid_usec);
    assert_eq!(link.state.get(), LinkState::Configuring);
}

/// The kernel adds the route to the network only to the main table.
#[test]
fn semi_static_route_in_another_table() {
    let (mut m, link) = setup(
        "[Network]\nDHCP=ipv4\n[DHCPv4]\nUseGateway=no\n\
         [Route]\nGateway=_dhcp4\nDestination=192.0.2.0/24\nPreferredSource=192.168.5.9\n\
         [Route]\nGateway=_dhcp4\nDestination=192.168.5.64/26\n\
         [Route]\nGateway=_dhcp4\nDestination=198.51.100.0/24\nTable=212\n",
    );
    let expected = set([
        "192.0.2.0/24 via 192.168.5.1 proto dhcp src 192.168.5.9 metric 1024",
        "192.168.5.1 proto dhcp scope link src 192.168.5.181 metric 1024",
        "192.168.5.0/24 proto dhcp scope link src 192.168.5.181 metric 1024 table 212",
        "192.168.5.1 proto dhcp scope link src 192.168.5.181 metric 1024 table 212",
        "198.51.100.0/24 via 192.168.5.1 proto dhcp src 192.168.5.181 metric 1024 table 212",
    ]);
    assert_eq!(requested_routes(&mut m, &link, &lease_24(|_| {})), expected);
}

#[test]
fn address_of_main_table_that_is_kept() {
    let (mut m, link) = setup("[Network]\nDHCP=ipv4\nKeepConfiguration=dynamic\n");
    requested_routes(&mut m, &link, &lease_24(|_| {}));
    let address = m.request_queue.iter().find_map(|req| match &req.object {
        RequestObject::Address(address) => Some(Rc::clone(address)),
        _ => None,
    });
    let address = address.unwrap();
    assert_eq!(address.lifetime_valid_usec.get(), USEC_INFINITY);
    assert_eq!(address.flags.get() & IFA_F_NOPREFIXROUTE, 0);
    assert_eq!(address.duplicate_address_detection, AddressFamily::NO);

    let client = DhcpClient::new();
    link.dhcp_lease.replace(Some(Rc::new(lease_24(|_| {}))));
    dhcp4_handler(&mut m, &link, &client, DhcpClientEvent::Expired).unwrap();
    assert!(link.dhcp_lease.borrow().is_some(), "it is critical");
}

#[test]
fn gateway_for_destination() {
    let find = |lease: &DhcpLease, dst: [u8; 4], len| {
        dhcp4_find_gateway_for_destination(lease, dst.into(), len)
    };
    let null = Ok(Ipv4Addr::UNSPECIFIED);

    let classful = lease_24(|_| {});
    assert_eq!(find(&classful, [192, 168, 5, 7], 32), null);
    assert_eq!(find(&classful, [192, 168, 5, 128], 25), null);
    assert_eq!(
        find(&classful, [192, 168, 4, 0], 23),
        Ok(ip(1)),
        "larger than the network"
    );
    assert_eq!(find(&classful, [9, 9, 9, 9], 32), Ok(ip(1)));

    let classless = lease_24(|message| {
        let routes = [
            route([8, 0, 0, 0], 8, ip(2)),
            route([8, 8, 0, 0], 16, ip(3)),
            route([8, 0, 0, 0], 6, ip(4)),
            route([192, 168, 0, 0], 16, ip(5)),
            route([192, 168, 5, 64], 26, ip(6)),
        ];
        message
            .append_option_routes(SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE, &routes)
            .unwrap();
    });
    assert_eq!(find(&classless, [8, 8, 8, 8], 32), Ok(ip(3)));
    assert_eq!(find(&classless, [8, 9, 0, 0], 16), Ok(ip(2)));
    assert_eq!(find(&classless, [192, 168, 5, 7], 32), null);
    assert_eq!(find(&classless, [192, 168, 5, 65], 32), Ok(ip(6)));
    assert_eq!(find(&classless, [192, 168, 7, 1], 32), Ok(ip(5)));
    assert_eq!(
        find(&classless, [99, 9, 9, 9], 32),
        Err(Errno::EHOSTUNREACH),
        "the router has to be ignored"
    );
}

#[test]
fn lease_is_lost() {
    let (mut m, link) = setup(
        "[Network]\nDHCP=ipv4\n[DHCPv4]\nUseMTU=yes\nHostname=foo\n[Route]\nDestination=192.168.6.0/24\n",
    );
    dhcp4_lease_lost(&mut m, &link).unwrap();
    assert_eq!(m.request_queue.iter().count(), 0, "there was none");

    let lease = Rc::new(lease_24(|_| {}));
    link.dhcp_lease.replace(Some(Rc::clone(&lease)));
    dhcp_use_hostname(&mut m, &link, &link.network().unwrap(), &lease);
    assert_eq!(m.dynamic_hostname.as_deref(), Some("foo"));
    link.original_mtu.set(1500);
    assert_eq!(requested_routes(&mut m, &link, &lease).len(), 2);

    dhcp4_handler(&mut m, &link, &DhcpClient::new(), DhcpClientEvent::Expired).unwrap();
    assert!(link.dhcp_lease.borrow().is_none());
    assert_eq!(m.dynamic_hostname, None);
    let left: Vec<_> = m.request_queue.iter().map(|req| req.request_type).collect();
    assert_eq!(
        left,
        [RequestType::SetLinkMtu, RequestType::Route],
        "only what replaces it"
    );
}

#[test]
fn client_is_configured_once() {
    let (mut m, link) =
        setup("[Network]\nDHCP=ipv4\n[DHCPv4]\nClientIdentifier=mac\nRequestOptions=1 2 254\n");
    dhcp4_configure(&mut m, &link).unwrap();
    let client = link_client(&link).unwrap();
    let id = [&[libc::ARPHRD_ETHER as u8][..], &HW_ADDR].concat();
    assert_eq!(client_id(&client), id);
    assert_eq!(dhcp4_configure(&mut m, &link), Err(Errno::EBUSY));

    link.hw_addr
        .replace(HwAddrData::new(&[2, 0, 0, 0, 0, 1]).unwrap());
    dhcp4_update_mac(&mut m, &link).unwrap();
    assert_eq!(client_id(&client), [1, 2, 0, 0, 0, 0, 1]);
    assert_eq!(dhcp4_start(&mut m, &link), Ok(false), "no carrier");

    let same = link.network();
    link_drop_dhcp4_config(&mut m, &link, same.as_ref()).unwrap();
    assert!(link.dhcp_client.borrow().is_some());

    link.dhcp_lease.replace(Some(Rc::new(lease_24(|_| {}))));
    let network = load(&mut m, "[Network]\nDHCP=no\n");
    let old = link.network_cell.replace(Some(network));
    link_drop_dhcp4_config(&mut m, &link, old.as_ref()).unwrap();
    assert!(link.dhcp_client.borrow().is_none());
}

#[test]
fn client_identifier_of_infiniband_and_duid() {
    let (mut m, _) = setup("[Network]\nDHCP=ipv4\n[DHCPv4]\nClientIdentifier=mac\n");
    let link = Rc::new(link_alloc(
        8,
        libc::ARPHRD_INFINIBAND,
        "ib0",
        None,
        String::new(),
    ));
    let hw_addr: Vec<u8> = (0..20).collect();
    link.hw_addr.replace(HwAddrData::new(&hw_addr).unwrap());
    let network = load(
        &mut m,
        "[Network]\nDHCP=ipv4\n[DHCPv4]\nClientIdentifier=mac\n",
    );
    let client = DhcpClient::new();
    dhcp4_set_client_identifier(&m, &link, &network, &client).unwrap();
    assert_eq!(client_id(&client), [32, 12, 13, 14, 15, 16, 17, 18, 19]);

    let network = load(
        &mut m,
        "[Network]\nDHCP=ipv4\n[DHCPv4]\nIAID=0x01020304\nDUIDType=vendor\nDUIDRawData=00:11:22\n",
    );
    link.network_cell.replace(Some(Rc::clone(&network)));
    dhcp4_set_client_identifier(&m, &link, &network, &client).unwrap();
    assert_eq!(
        client_id(&client),
        [255, 1, 2, 3, 4, 0, 2, 0x00, 0x11, 0x22]
    );
}

#[test]
fn defaults() {
    let mut m = manager_new(true).unwrap();
    let mut adjusted = |text: &str| {
        let n = load(&mut m, &format!("[Network]\nDHCP=ipv4\n[DHCPv4]\n{text}"));
        (
            n.dhcp_client_identifier,
            n.dhcp_use_gateway,
            n.dhcp_use_rapid_commit,
        )
    };
    use DhcpClientIdentifier::*;
    assert_eq!(adjusted(""), (Some(Duid), Some(true), Some(true)));
    assert_eq!(
        adjusted("Anonymize=yes\n"),
        (Some(Mac), Some(true), Some(false))
    );
    assert_eq!(
        adjusted("Anonymize=yes\nClientIdentifier=duid\n").0,
        Some(Mac)
    );
    assert_eq!(
        adjusted("UseRoutes=no\nAllowList=10.0.0.0/8\n"),
        (Some(Duid), Some(false), Some(false))
    );
    assert_eq!(
        adjusted("UseRoutes=no\nUseGateway=yes\nDenyList=10.0.0.1\nRapidCommit=yes\n").1,
        Some(true)
    );
    assert_eq!(adjusted("DenyList=10.0.0.1\n").2, Some(false));
    m.dhcp_client_identifier = Some(Mac);
    assert_eq!(
        load(&mut m, "[Network]\nDHCP=ipv4\n").dhcp_client_identifier,
        Some(Mac)
    );
    assert_eq!(
        load(&mut m, "[Network]\nDHCP=ipv6\n").dhcp_client_identifier,
        None
    );
}

/// Calls the parser with one value after the other, and expects this after each of them.
fn parse<T: Clone + PartialEq + std::fmt::Debug>(
    parser: fn(&ParseContext<'_>, &mut T) -> Result<bool>,
    mut data: T,
    values: &[(&str, T)],
) {
    for (rvalue, expected) in values {
        parser(&context("lvalue", rvalue), &mut data).unwrap();
        assert_eq!(data, *expected, "{rvalue}");
    }
}

#[test]
fn parsers() {
    let max = u64::MAX;
    let values = [
        ("5", 5),
        ("0", 5),
        ("-1", 5),
        ("foo", 5),
        ("infinity", max),
        ("", 0),
    ];
    parse(config_parse_dhcp_max_attempts, 0, &values);

    let values = [
        ("CS4", Some(0x80)),
        ("cs6", Some(0x80)),
        ("CS6", Some(0xc0)),
        ("none", Some(0)),
        ("", None),
    ];
    parse(config_parse_dhcp_ip_service_type, None, &values);

    let values = [
        ("15", Some(15)),
        ("16", Some(15)),
        ("-1", Some(15)),
        ("x", Some(15)),
        ("0", Some(0)),
        ("", None),
    ];
    parse(config_parse_dhcp_socket_priority, None, &values);

    let values = [
        ("1h", 0),
        ("forever", USEC_INFINITY),
        ("", 0),
        ("infinity", USEC_INFINITY),
    ];
    parse(config_parse_dhcp_fallback_lease_lifetime, 0, &values);

    let label = Some("eth0:dhcp".to_string());
    let values = [
        ("eth0:dhcp", label.clone()),
        ("sixteen-letters!", label),
        ("", None),
    ];
    parse(config_parse_dhcp_label, None, &values);

    let duid = Some(DhcpClientIdentifier::Duid);
    let values = [
        ("duid", duid),
        ("duid-only", duid),
        ("mac", Some(DhcpClientIdentifier::Mac)),
    ];
    parse(config_parse_dhcp_client_identifier, None, &values);
}

/// The settings with a name that does not say where they are kept.
#[test]
fn settings_go_where_upstream_has_them() {
    let mut m = manager_new(true).unwrap();
    let n = load(
        &mut m,
        "[DHCPv4]\nServerPort=1067\nListenPort=1068\nQuickAck=yes\nMUDURL=https://example.com/mud\n\
         InitialCongestionWindow=20\nInitialAdvertisedReceiveWindow=30\nRouteMTUBytes=1400\nUseDomains=route\n\
         RequestAddress=10.0.0.1\nRequestBroadcast=yes\nSocketPriority=3\nIPServiceType=CS4\nBOOTP=yes\n\
         FallbackLeaseLifetimeSec=forever\nIPv6OnlyMode=yes\nUserClass=a b\n",
    );
    assert_eq!((n.dhcp_port, n.dhcp_client_port), (1067, 1068));
    assert_eq!((n.dhcp_quickack, n.dhcp_use_bootp), (true, true));
    assert_eq!(n.dhcp_mudurl.as_deref(), Some("https://example.com/mud"));
    assert_eq!(
        (
            n.dhcp_initial_congestion_window,
            n.dhcp_advertised_receive_window
        ),
        (20, 30)
    );
    assert_eq!(
        (n.dhcp_route_mtu, n.dhcp_fallback_lease_lifetime_usec),
        (1400, USEC_INFINITY)
    );
    assert_eq!(
        (n.dhcp_use_domains, n.dhcp_broadcast),
        (Some(UseDomains::Route), Some(true))
    );
    assert_eq!(
        (n.dhcp_socket_priority, n.dhcp_ip_service_type),
        (Some(3), Some(0x80))
    );
    assert_eq!(
        (n.dhcp_request_address, n.dhcp_ipv6_only_mode),
        (Some(Ipv4Addr::new(10, 0, 0, 1).into()), Some(true))
    );
    assert_eq!(n.dhcp_user_class, [b"a", b"b"]);

    let n = load(
        &mut m,
        "[DHCPv4]\nUseDomainName=yes\nCriticalConnection=no\nBlackList=10.0.0.0/8\n",
    );
    assert_eq!(
        (n.dhcp_use_domains, n.dhcp_critical),
        (Some(UseDomains::Yes), Some(false))
    );
    assert_eq!(n.dhcp_deny_listed_ip.len(), 1);

    let n = load(
        &mut m,
        "[DHCP]\nUseDNS=no\nUseNTP=no\nUseDomainName=yes\nRapidCommit=no\nCriticalConnection=yes\n",
    );
    assert_eq!(
        (n.compat_dhcp_use_dns, n.compat_dhcp_use_ntp),
        (Some(false), Some(false))
    );
    assert_eq!(
        (n.dhcp_use_dns, n.compat_dhcp_use_domains),
        (None, Some(UseDomains::Yes))
    );
    assert_eq!(
        (n.dhcp6_use_rapid_commit, n.dhcp_critical),
        (false, Some(true))
    );
}
