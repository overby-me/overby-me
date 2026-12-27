use std::os::fd::OwnedFd;

use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;
use sd_netlink::linux::{IFA_F_SECONDARY, RT_SCOPE_LINK, RTN_UNICAST, RTPROT_DHCP, RTPROT_STATIC};
use sd_varlink::idl::varlink_idl_validate_method_reply;
use sd_varlink::json::{FormatFlags, format};

use super::*;
use crate::networkd_dns::DnsName;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::manager_new;
use crate::networkd_ndisc::Announced;
use crate::networkd_network::network_new;
use crate::networkd_route_metric::route_metric_set;
use crate::networkd_route_nexthop::RouteNextHop;
use crate::networkd_routing_policy_rule::Range;
use crate::networkd_serialize::{manager_deserialize, manager_set_serialization_fd};

const ROUTER: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);

fn v4(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn text(v: Value) -> String {
    format(&v, FormatFlags::empty()).unwrap()
}

fn configured() -> Cell<NetworkConfigState> {
    Cell::new(NetworkConfigState::CONFIGURED)
}

fn dhcp_address() -> Address {
    Address {
        family: AF_INET,
        in_addr: v4("192.168.5.10"),
        prefixlen: Cell::new(24),
        source: Cell::new(NetworkConfigSource::Dhcp4),
        provider: Cell::new(Some(v4("192.168.5.1"))),
        state: configured(),
        scope: Cell::new(0),
        flags: Cell::new(IFA_F_SECONDARY),
        broadcast: Cell::new(Ipv4Addr::new(192, 168, 5, 255)),
        label: RefCell::new(Some("foo".into())),
        lifetime_preferred_usec: Cell::new(1_000_000),
        lifetime_valid_usec: Cell::new(1 << 60),
        ..Default::default()
    }
}

#[test]
fn address() {
    let common = "{\"Family\":2,\"AddressString\":\"192.168.5.10\",\"Address\":[192,168,5,10],\"PrefixLength\":24,\
                  \"ConfigSource\":\"DHCPv4\",\"ConfigProviderString\":\"192.168.5.1\",\"ConfigProvider\":[192,168,5,1]";
    assert_eq!(
        text(address_build_json(&dhcp_address(), true)),
        format!("{common}}}")
    );
    let more = "\"BroadcastString\":\"192.168.5.255\",\"Broadcast\":[192,168,5,255],\"Scope\":0,\"ScopeString\":\"global\",\
                \"Flags\":1,\"FlagsString\":\"secondary\",\"Label\":\"foo\",\
                \"PreferredLifetimeUSec\":1000000,\"PreferredLifetimeUsec\":1000000,\
                \"ValidLifetimeUSec\":1152921504606846976,\"ValidLifetimeUsec\":1152921504606846976,\"ConfigState\":\"configured\"}";
    assert_eq!(
        text(address_build_json(&dhcp_address(), false)),
        format!("{common},{more}")
    );

    let foreign = Address {
        family: AF_INET6,
        in_addr: v4("fe80::2"),
        in_addr_peer: Cell::new(Some(v4("fe80::3"))),
        prefixlen: Cell::new(64),
        scope: Cell::new(RT_SCOPE_LINK),
        ..Default::default()
    };
    assert_eq!(
        text(address_build_json(&foreign, false)),
        "{\"Family\":10,\"AddressString\":\"fe80::2\",\"Address\":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,2],\
         \"PeerString\":\"fe80::3\",\"Peer\":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,3],\"PrefixLength\":64,\
         \"ConfigSource\":\"foreign\",\"Scope\":253,\"ScopeString\":\"link\",\"Flags\":0,\"FlagsString\":null,\
         \"ConfigState\":null}"
    );
}

fn dhcp_route(ifindex: i32) -> Route {
    let mut route = Route {
        family: AF_INET,
        dst: v4("10.1.0.0"),
        dst_prefixlen: 16,
        prefsrc: v4("192.168.5.10"),
        protocol: RTPROT_DHCP,
        route_type: RTN_UNICAST,
        table: 254,
        priority: 1024,
        nexthop: RouteNextHop {
            family: AF_INET,
            gw: Some(v4("192.168.5.1")),
            ifindex,
            ..Default::default()
        },
        source: Cell::new(NetworkConfigSource::Dhcp4),
        provider: Cell::new(Some(v4("192.168.5.1"))),
        state: configured(),
        lifetime_usec: Cell::new(3_000_000),
        ..Default::default()
    };
    route_metric_set(route.metric.get_mut(), RTAX_MTU, 1400);
    route
}

#[test]
fn route() {
    let m = manager_new(true).unwrap();
    let common = "{\"Family\":2,\"DestinationString\":\"10.1.0.0\",\"Destination\":[10,1,0,0],\"DestinationPrefixLength\":16,\
                  \"GatewayString\":\"192.168.5.1\",\"Gateway\":[192,168,5,1],\
                  \"PreferredSourceString\":\"192.168.5.10\",\"PreferredSource\":[192,168,5,10],\
                  \"TOS\":0,\"Scope\":0,\"Protocol\":16,\"Type\":1,\"Priority\":1024,\"Table\":254,\"Flags\":0,\
                  \"ConfigSource\":\"DHCPv4\",\"ConfigProviderString\":\"192.168.5.1\",\"ConfigProvider\":[192,168,5,1]";
    assert_eq!(
        text(route_build_json(&m, &dhcp_route(7), false)),
        format!(
            "{common},\"ScopeString\":\"global\",\"ProtocolString\":\"16\",\"TypeString\":\"unicast\",\"TableString\":\"main\",\
             \"MTU\":1400,\"Preference\":0,\"FlagsString\":\"\",\"LifetimeUSec\":3000000,\"ConfigState\":\"configured\"}}"
        )
    );
    assert_eq!(
        text(route_build_json(&m, &dhcp_route(7), true)),
        format!("{common},\"InterfaceIndex\":7,\"Metrics\":[0,0,0,0,0,0,0,0,120,5,0,0]}}")
    );

    // An IPv6 route for what a DHCPv4 server delegated.
    let sixrd = Route {
        family: AF_INET6,
        dst: v4("2001:db8::"),
        provider: Cell::new(Some(v4("192.168.5.1"))),
        ..Default::default()
    };
    let v = route_build_json(&m, &sixrd, false);
    assert_eq!(v["ConfigProviderString"], "c0a8:501::");
    assert!(v.get("Gateway").is_none() && v.get("Source").is_none());
}

#[test]
fn nexthop() {
    let n = NextHop {
        id: 3,
        family: AF_INET,
        gw: Some(v4("192.168.5.1")),
        protocol: RTPROT_STATIC,
        group: [(1, 0), (2, 9)].into_iter().collect(),
        source: Cell::new(NetworkConfigSource::Static),
        state: configured(),
        ..Default::default()
    };
    assert_eq!(
        text(nexthop_build_json(&n, false)),
        "{\"ID\":3,\"Family\":2,\"ConfigSource\":\"static\",\"GatewayString\":\"192.168.5.1\",\"Gateway\":[192,168,5,1],\
         \"Flags\":0,\"FlagsString\":\"\",\"Protocol\":4,\"ProtocolString\":\"static\",\"Blackhole\":false,\
         \"Group\":[{\"ID\":1,\"Weight\":1},{\"ID\":2,\"Weight\":10}],\"ConfigState\":\"configured\"}"
    );
    assert_eq!(
        text(nexthop_build_json(&n, true)),
        "{\"ID\":3,\"Family\":2,\"ConfigSource\":\"static\"}"
    );
}

#[test]
fn rule() {
    let m = manager_new(true).unwrap();
    let rule = RoutingPolicyRule {
        family: AF_INET,
        from: Some(InAddrPrefix {
            address: v4("10.0.0.0"),
            prefixlen: 8,
        }),
        protocol: RTPROT_STATIC,
        action: 1,
        ipproto: 6,
        table: 7,
        sport: Range { start: 1, end: 2 },
        suppress_prefixlen: 0,
        iif: Some("foo".into()),
        source: Cell::new(NetworkConfigSource::Static),
        state: configured(),
        ..Default::default()
    };
    assert_eq!(
        text(routing_policy_rule_build_json(&m, &rule)),
        "{\"Family\":2,\"FromPrefixString\":\"10.0.0.0\",\"FromPrefix\":[10,0,0,0],\"FromPrefixLength\":8,\
         \"Protocol\":4,\"ProtocolString\":\"static\",\"TOS\":0,\"Type\":1,\"TypeString\":\"table\",\
         \"IPProtocol\":6,\"IPProtocolString\":\"tcp\",\"Priority\":0,\"FirewallMark\":0,\"FirewallMask\":0,\
         \"Table\":7,\"TableString\":\"7\",\"Invert\":false,\"SuppressPrefixLength\":0,\"SourcePort\":[1,2],\
         \"IncomingInterface\":\"foo\",\"ConfigSource\":\"static\",\"ConfigState\":\"configured\"}"
    );
}

fn link(m: &mut Manager) -> Rc<Link> {
    let link = Rc::new(link_alloc(
        7,
        libc::ARPHRD_ETHER,
        "veth99",
        Some("veth".into()),
        String::new(),
    ));
    link.addresses_set
        .borrow_mut()
        .insert(Rc::new(dhcp_address()));
    m.links_by_index.insert(7, Rc::clone(&link));
    m.routes.insert(Rc::new(dhcp_route(7)));
    let nexthop = NextHop {
        id: 3,
        family: AF_INET6,
        ifindex: 7,
        source: Cell::new(NetworkConfigSource::Static),
        state: configured(),
        ..Default::default()
    };
    m.nexthops_by_id.insert(3, Rc::new(nexthop));
    link
}

#[test]
fn everything() {
    let mut m = manager_new(true).unwrap();
    let link = link(&mut m);
    let mut network = network_new(&m, "/run/systemd/network/25-veth.network", "25-veth");
    let settings = &mut network.dns_settings;
    settings.dns = ["10.0.0.1:55#example.com", "10.0.0.2"]
        .map(|s| in_addr_port_ifindex_name_from_string_auto(s).unwrap())
        .into();
    settings
        .search_domains
        .insert(DnsName("example.org".into()));
    settings
        .dnssec_negative_trust_anchors
        .insert(DnsName("example.net".into()));
    network.ntp = vec!["10.0.0.3".into(), "ntp.example.org".into()];
    network.ndisc_use_pref64 = true;
    network.ndisc_use_domains = Some(UseDomains::Route);
    *link.network_cell.borrow_mut() = Some(Rc::new(network));
    *link.hw_addr.borrow_mut() = HwAddrData::new(&[0, 1, 2, 3, 4, 5]).unwrap();
    let now = USEC_INFINITY;
    link.ndisc_rdnss.borrow_mut().insert(Announced {
        router: ROUTER,
        lifetime_usec: now,
        data: ROUTER,
    });
    link.ndisc_dnssl.borrow_mut().insert(Announced {
        router: ROUTER,
        lifetime_usec: now,
        data: "example.com".into(),
    });
    link.ndisc_pref64.borrow_mut().insert(Announced {
        router: ROUTER,
        lifetime_usec: 5,
        data: (96, "64:ff9b::".parse().unwrap()),
    });
    link.neighbors_set.borrow_mut().insert(Rc::new(Neighbor {
        dst_addr: Some(v4("192.168.5.1")),
        ll_addr: RefCell::new(HwAddrData::new(&[2, 0, 0, 0, 0, 1]).unwrap()),
        ..Default::default()
    }));

    let v = link_build_json(&m, &link).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    let expected = "Index Name Kind Type Flags FlagsString KernelOperationalState KernelOperationalStateString MTU MinimumMTU \
                    MaximumMTU HardwareAddress AdministrativeState OperationalState CarrierState AddressState IPv4AddressState \
                    IPv6AddressState OnlineState NetworkFile NetworkFileDropins RequiredForOnline RequiredFamilyForOnline \
                    ActivationPolicy DNS NTP SearchDomains RouteDomains DNSSECNegativeTrustAnchors DNSSettings NDisc Addresses \
                    Neighbors NextHops Routes";
    assert_eq!(keys.join(" "), expected);
    let field = |name: &str| text(v[name].clone());
    let router = "\"ConfigProviderString\":\"fe80::1\",\"ConfigProvider\":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,1]";
    assert_eq!(
        field("DNS"),
        format!(
            "[{{\"Family\":2,\"AddressString\":\"10.0.0.1\",\"Address\":[10,0,0,1],\"Port\":55,\"ServerName\":\"example.com\",\
             \"ConfigSource\":\"static\"}},\
             {{\"Family\":2,\"AddressString\":\"10.0.0.2\",\"Address\":[10,0,0,2],\"ConfigSource\":\"static\"}},\
             {{\"Family\":10,\"AddressString\":\"fe80::1\",\"Address\":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,1],\
             \"ConfigSource\":\"NDisc\",{router}}}]"
        )
    );
    assert_eq!(
        field("NTP"),
        "[{\"Family\":2,\"Address\":[10,0,0,3],\"AddressString\":\"10.0.0.3\",\"ConfigSource\":\"runtime\"},\
         {\"Server\":\"ntp.example.org\",\"ConfigSource\":\"runtime\"}]"
    );
    assert_eq!(
        field("SearchDomains"),
        "[{\"Domain\":\"example.org\",\"ConfigSource\":\"static\"}]"
    );
    assert_eq!(
        field("RouteDomains"),
        format!("[{{\"Domain\":\"example.com\",\"ConfigSource\":\"NDisc\",{router}}}]")
    );
    assert_eq!(
        field("DNSSettings"),
        "[{\"LLMNR\":\"yes\",\"ConfigSource\":\"static\"},{\"MDNS\":\"no\",\"ConfigSource\":\"static\"}]"
    );
    assert_eq!(
        field("NDisc"),
        format!(
            "{{\"PREF64\":[{{\"PrefixString\":\"64:ff9b::\",\"Prefix\":[0,100,255,155,0,0,0,0,0,0,0,0,0,0,0,0],\
             \"PrefixLength\":96,\"LifetimeUSec\":5,{router}}}]}}"
        )
    );
    assert_eq!(
        field("Neighbors"),
        "[{\"Family\":2,\"DestinationString\":\"192.168.5.1\",\"Destination\":[192,168,5,1],\"LinkLayerAddress\":[2,0,0,0,0,1],\
         \"ConfigSource\":\"foreign\",\"ConfigState\":null}]"
    );

    // What was set over the bus wins.
    link.dns_settings.borrow_mut().dns = Some(Vec::new());
    link.dns_settings.borrow_mut().llmnr = Some(ResolveSupport::Resolve);
    let v = link_build_json(&m, &link).unwrap();
    assert!(v.get("DNS").is_none());
    assert_eq!(
        text(v["DNSSettings"][0].clone()),
        "{\"LLMNR\":\"resolve\",\"ConfigSource\":\"runtime\"}"
    );
}

#[test]
fn interface_of_varlink() {
    use sd_varlink::interfaces::varlink_io_systemd_network_link::{
        METHOD_DESCRIBE, VL_INTERFACE_IO_SYSTEMD_NETWORK_LINK,
    };

    let mut m = manager_new(true).unwrap();
    let link = link(&mut m);
    link.flags.set(1);
    link.carrier_state
        .set(Some(LinkCarrierState::DegradedCarrier));
    link.online_state.set(Some(LinkOnlineState::Offline));
    let interface = link_build_json(&m, &link).unwrap();
    let reply = Builder::new().pair("Interface", interface).build();
    let interface = &VL_INTERFACE_IO_SYSTEMD_NETWORK_LINK;
    varlink_idl_validate_method_reply(interface, &METHOD_DESCRIBE, &reply, Default::default())
        .unwrap();
}

#[test]
fn restart() {
    let mut old = manager_new(true).unwrap();
    link(&mut old);
    let v = nexthops_append_json(&old, Selection::Serializing, Builder::new());
    let v = routes_append_json(&old, Selection::Serializing, v);
    let link_json =
        addresses_append_json(&old.links()[0], true, Builder::new().integer("Index", 7)).build();
    let v = v.pair("Interfaces", vec![link_json]).build();
    let fd = memfd_new_and_seal_string(Some("serialization"), &text(v)).unwrap();

    let mut new = manager_new(true).unwrap();
    let new_link = link(&mut new);
    let sources = |m: &Manager| {
        let (address, route, nexthop) = (
            &m.links()[0].addresses()[0],
            &m.routes()[0],
            &m.nexthops()[0],
        );
        [
            (address.source.get(), address.provider.get()),
            (route.source.get(), route.provider.get()),
            (nexthop.source.get(), None),
        ]
    };
    let expected = sources(&old);
    let address = &new_link.addresses()[0];
    let (route, nexthop) = (&new.routes()[0], &new.nexthops()[0]);
    [&address.source, &route.source, &nexthop.source]
        .into_iter()
        .for_each(|s| s.set(NetworkConfigSource::Foreign));
    [&address.provider, &route.provider]
        .into_iter()
        .for_each(|p| p.set(None));

    let fd: OwnedFd = manager_set_serialization_fd(&mut new, fd, "foo").unwrap_err();
    manager_set_serialization_fd(&mut new, fd, "manager-serialization").unwrap();
    manager_deserialize(&mut new).unwrap();
    assert_eq!(sources(&new), expected);
    assert!(new.serialization_fd.is_none());
}

#[test]
fn damaged_serialization() {
    let mut m = manager_new(true).unwrap();
    link(&mut m);
    for (s, expected) in [
        ("", Err(Errno::ENODATA)),
        ("{}", Ok(())),
        ("[]", Ok(())),
        ("{\"Interfaces\":[7]}", Err(Errno::EINVAL)),
        ("{\"Interfaces\":[{\"Index\":0}]}", Err(Errno::EINVAL)),
        ("{\"Interfaces\":[{\"Index\":8,\"Addresses\":[1]}]}", Ok(())),
        (
            "{\"Interfaces\":[{\"Index\":7,\"Addresses\":[{\"Family\":10,\"Address\":[1,2,3,4],\"PrefixLength\":3,\
          \"ConfigSource\":\"static\"}]}]}",
            Err(Errno::EINVAL),
        ),
        (
            "{\"NextHops\":[{\"ID\":0,\"Family\":2,\"ConfigSource\":\"static\"}]}",
            Err(Errno::EINVAL),
        ),
        (
            "{\"NextHops\":[{\"ID\":5,\"Family\":3,\"ConfigSource\":\"static\"}]}",
            Err(Errno::ERANGE),
        ),
        (
            "{\"Routes\":[{}],\"NextHops\":[{\"ID\":5,\"Family\":2,\"ConfigSource\":\"static\"}]}",
            Err(Errno::ENXIO),
        ),
    ] {
        let fd = memfd_new_and_seal_string(None, s).unwrap();
        manager_set_serialization_fd(&mut m, fd, "manager-serialization").unwrap();
        assert_eq!(manager_deserialize(&mut m), expected, "{s}");
    }
}
