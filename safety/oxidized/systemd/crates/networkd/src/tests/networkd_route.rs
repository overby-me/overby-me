//! Equality of routes, their messages, and the sections of files. `with_kernel` configures routes and nexthops in a
//! virtual machine.

use std::hash::{DefaultHasher, Hasher};

use sd_basic::conf_parser::{ConfigParseFlags, config_item_perf_lookup, config_parse_stream};
use sd_basic::time::now;

use super::*;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::{manager_enumerate_internal, manager_new};
use crate::networkd_network::network_new;
use crate::networkd_network_gperf::network_network_gperf_lookup;
use crate::networkd_nexthop::{
    link_request_static_nexthops, manager_rtnl_process_nexthop, nexthop_remove,
};
use crate::networkd_queue::{manager_process_remove_requests, manager_process_requests};
use crate::tc::tests::namespace::Namespace;

pub(crate) fn manager() -> Manager {
    manager_new(true).unwrap()
}

/// The settings before they are verified.
pub(crate) fn parse_network(m: &Manager, text: &str) -> Network {
    let mut network = network_new(m, "test.network", "test");
    config_parse_stream(
        None,
        "test.network",
        &mut text.as_bytes(),
        Some(&["Network", "Route", "NextHop"]),
        &config_item_perf_lookup(network_network_gperf_lookup),
        ConfigParseFlags::WARN,
        &mut network,
    )
    .unwrap();
    network
}

pub(crate) fn add_link(
    m: &mut Manager,
    ifindex: i32,
    ifname: &str,
    network: Option<Rc<Network>>,
) -> Rc<Link> {
    let link = Rc::new(link_alloc(
        ifindex,
        ARPHRD_ETHER,
        ifname,
        None,
        String::new(),
    ));
    link.state.set(if network.is_some() {
        LinkState::Configuring
    } else {
        LinkState::Unmanaged
    });
    *link.network_cell.borrow_mut() = network;
    m.links_by_index.insert(ifindex, Rc::clone(&link));
    m.links_by_name.insert(link.ifname(), Rc::clone(&link));
    link
}

fn addr(s: &str) -> IpAddr {
    s.parse().unwrap()
}

pub(crate) fn gateway(gw: &str, ifindex: i32, weight: u32) -> RouteNextHop {
    let gw = addr(gw);
    RouteNextHop {
        family: in_addr_family(gw),
        gw: Some(gw),
        weight: Cell::new(weight),
        ifindex,
        ifname: None,
    }
}

fn ipv4_route() -> Route {
    Route {
        family: AF_INET,
        dst: addr("192.0.2.0"),
        dst_prefixlen: 24,
        protocol: RTPROT_STATIC,
        priority: 10,
        nexthop: gateway("198.51.100.1", 5, 0),
        ..Route::default()
    }
}

fn ipv6_route() -> Route {
    Route {
        family: AF_INET6,
        dst: addr("2001:db8::"),
        dst_prefixlen: 32,
        src: addr("::"),
        prefsrc: addr("::"),
        protocol: RTPROT_STATIC,
        priority: 1024,
        nexthop: gateway("fe80::1", 5, 0),
        ..Route::default()
    }
}

fn hash(route: &Route) -> u64 {
    let mut state = DefaultHasher::new();
    route.hash(&mut state);
    state.finish()
}

fn assert_same(a: &Route, b: &Route) {
    assert!(a == b);
    assert!(b == a);
    assert_eq!(hash(a), hash(b));
}

fn check_changes(route: fn() -> Route, same: &[fn(&mut Route)], different: &[fn(&mut Route)]) {
    assert_same(&route(), &route());
    for change in same {
        let mut changed = route();
        change(&mut changed);
        assert_same(&route(), &changed);
    }
    for (i, change) in different.iter().enumerate() {
        let mut changed = route();
        change(&mut changed);
        assert!(route() != changed, "change {i}");
        assert!(changed != route(), "change {i}");
    }
}

#[test]
fn ipv4_routes_differ_in_everything_that_the_kernel_compares() {
    check_changes(
        ipv4_route,
        &[
            |r| r.source.set(NetworkConfigSource::Dhcp4),
            |r| r.enter_configured(),
            |r| r.lifetime_usec.set(5),
            |r| r.pref = 1,
            // A route with one gateway does not depend on its weight.
            |r| r.nexthop.weight.set(3),
            // RTNH_COMPARE_MASK
            |r| r.flags = RTNH_F_DEAD | RTNH_F_LINKDOWN | RTNH_F_OFFLOAD | RTNH_F_TRAP,
            |r| r.nexthop.ifname = Some("eth0".into()),
            |r| r.prefsrc = addr("::"),
        ],
        &[
            |r| r.family = AF_INET6,
            |r| r.table = 1000,
            |r| r.dst = addr("192.0.3.0"),
            |r| r.dst_prefixlen = 25,
            |r| r.priority = 11,
            |r| r.tos = 4,
            |r| r.protocol = RTPROT_DHCP,
            |r| r.scope = RT_SCOPE_LINK,
            |r| r.route_type = RTN_LOCAL,
            |r| r.route_type = RTN_UNREACHABLE,
            |r| r.flags = RTNH_F_ONLINK,
            |r| r.prefsrc = addr("192.0.2.1"),
            |r| r.nexthop.gw = Some(addr("198.51.100.2")),
            |r| r.nexthop = gateway("fe80::1", 5, 0),
            |r| r.nexthop.ifindex = 6,
            |r| r.nexthop.ifindex = 0,
            |r| r.nexthop_id = 7,
            |r| r.nexthops = [gateway("198.51.100.1", 5, 0), gateway("198.51.100.2", 5, 0)].into(),
            |r| route_metric_set(r.metric.get_mut(), RTAX_MTU, 1400),
            |r| r.metric.get_mut().tcp_congestion_control_algo = Some("bbr".into()),
        ],
    );
}

#[test]
fn ipv6_routes_differ_in_less() {
    check_changes(
        ipv6_route,
        &[
            |r| r.tos = 4,
            |r| r.protocol = RTPROT_RA,
            |r| r.scope = RT_SCOPE_LINK,
            |r| r.route_type = RTN_LOCAL,
            |r| r.flags = RTNH_F_ONLINK,
            |r| r.prefsrc = addr("2001:db8::1"),
            |r| r.pref = 1,
            |r| route_metric_set(r.metric.get_mut(), RTAX_MTU, 1400),
            |r| r.src = addr("0.0.0.0"),
        ],
        &[
            |r| r.table = 1000,
            |r| r.dst = addr("2001:db9::"),
            |r| r.dst_prefixlen = 33,
            |r| r.src = addr("2001:db8::"),
            |r| r.src_prefixlen = 64,
            |r| r.priority = 1,
            |r| r.nexthop.gw = None,
            |r| r.nexthop.ifindex = 6,
            |r| r.route_type = RTN_BLACKHOLE,
            |r| r.nexthop_id = 7,
        ],
    );

    // Where a route that rejects packets leads does not matter.
    let reject = |ifindex| Route {
        route_type: RTN_PROHIBIT,
        nexthop: gateway("fe80::1", ifindex, 0),
        ..ipv6_route()
    };
    assert_same(&reject(1), &reject(2));
    assert_same(
        &reject(1),
        &Route {
            route_type: RTN_THROW,
            ..reject(1)
        },
    );
}

#[test]
fn updates_do_not_move_a_route_in_a_set() {
    let route = Rc::new(ipv6_route());
    let mut set: IndexSet<Rc<Route>> = (0..100)
        .map(|i| {
            Rc::new(Route {
                priority: i,
                ..ipv6_route()
            })
        })
        .collect();
    set.insert(Rc::clone(&route));

    route.nexthop.weight.set(9);
    route.source.set(NetworkConfigSource::NDisc);
    route.lifetime_usec.set(1);
    route.enter_configured();
    route_metric_set(&mut route.metric.borrow_mut(), RTAX_MTU, 1400);
    assert!(
        set.get(&ipv6_route())
            .is_some_and(|r| Rc::ptr_eq(r, &route))
    );
    assert!(set.swap_remove(&*route));
}

#[test]
fn dup_leaves_out_what_belongs_to_the_original() {
    let mut route = ipv6_route();
    route.section = Some(ConfigSection::new("a.network", 3));
    route.src = addr("0.0.0.0");
    route.table_set = true;
    route.gateway_onlink = Some(true);
    route_metric_set(route.metric.get_mut(), RTAX_MTU, 1400);
    route.nexthops = [gateway("fe80::1", 5, 1), gateway("fe80::2", 6, 2)].into();
    route.nexthops.insert(RouteNextHop {
        ifname: Some("eth0".into()),
        ..RouteNextHop::default()
    });
    route.nexthops.insert(RouteNextHop {
        ifindex: 3,
        ifname: Some("eth1".into()),
        ..RouteNextHop::default()
    });

    let all = route_dup(&route, None);
    assert!(all.section.is_none() && all.table_set && all.gateway_onlink == Some(true));
    assert_eq!(all.src, addr("::"));
    assert_eq!(*all.metric.borrow(), *route.metric.borrow());
    let names: Vec<_> = all.nexthops.iter().map(|nh| nh.ifname.as_deref()).collect();
    assert_eq!(names, [None, None, Some("eth0"), None]);
    assert_eq!(all.nexthop, RouteNextHop::default());

    let one = route_dup(&route, route.nexthops.get_index(1));
    assert!(one.nexthops.is_empty());
    assert_eq!(one.nexthop, gateway("fe80::2", 6, 2));
}

/// As if the kernel had sent it.
pub(crate) fn received(build: impl FnOnce(&Netlink) -> Result<Message>) -> Message {
    let nl = Netlink::open().unwrap();
    let mut message = build(&nl).unwrap();
    message.rewind(&nl).unwrap();
    message
}

fn route_message(message_type: u16, route: &Route) -> Message {
    received(|nl| {
        let mut message = Message::new_route(nl, message_type, route.family, route.protocol)?;
        route_set_netlink_message(route, &mut message)?;
        Ok(message)
    })
}

#[test]
fn messages_can_be_read_back() {
    let mut routes = vec![
        ipv4_route(),
        Route {
            table: 1000,
            tos: 8,
            scope: RT_SCOPE_LINK,
            flags: RTNH_F_ONLINK,
            ..ipv4_route()
        },
        Route {
            prefsrc: addr("192.0.2.1"),
            route_type: RTN_LOCAL,
            table: RT_TABLE_LOCAL,
            ..ipv4_route()
        },
        // An IPv4 route over an IPv6 gateway.
        Route {
            nexthop: gateway("fe80::1", 5, 0),
            ..ipv4_route()
        },
        Route {
            nexthop: RouteNextHop {
                ifindex: 5,
                ..RouteNextHop::default()
            },
            ..ipv4_route()
        },
        Route {
            nexthop: RouteNextHop::default(),
            nexthop_id: 7,
            ..ipv4_route()
        },
        Route {
            nexthop: RouteNextHop::default(),
            route_type: RTN_UNREACHABLE,
            ..ipv4_route()
        },
        Route {
            nexthop: RouteNextHop::default(),
            nexthops: [
                gateway("198.51.100.1", 5, 1),
                gateway("fe80::1", 6, 255),
                RouteNextHop {
                    ifindex: 7,
                    ..RouteNextHop::default()
                },
            ]
            .into(),
            ..ipv4_route()
        },
        ipv6_route(),
        Route {
            src: addr("2001:db8:1::"),
            src_prefixlen: 48,
            prefsrc: addr("2001:db8::1"),
            pref: SD_NDISC_PREFERENCE_LOW,
            ..ipv6_route()
        },
    ];
    let mut with_metrics = ipv4_route();
    route_metric_set(with_metrics.metric.get_mut(), RTAX_MTU, 1400);
    route_metric_set(with_metrics.metric.get_mut(), RTAX_FASTOPEN_NO_COOKIE, 1);
    with_metrics.metric.get_mut().tcp_congestion_control_algo = Some("bbr".into());
    routes.push(with_metrics);

    for (i, route) in routes.iter().enumerate() {
        let read = route_from_netlink_message(&route_message(RTM_NEWROUTE, route))
            .unwrap()
            .unwrap();
        assert!(read == *route, "route {i}");
        assert_eq!(hash(&read), hash(route));
        assert_eq!(
            (read.src, read.prefsrc, read.pref),
            (route_dup(route, None).src, read.prefsrc, route.pref)
        );
        assert_eq!(
            (read.flags, read.route_type),
            (route.flags, route.route_type)
        );
        assert_eq!(read.nexthops, route.nexthops);
        assert_eq!(*read.metric.borrow(), *route.metric.borrow());
    }
}

/// The weight of a single gateway needs RTA_MULTIPATH, which is read as a set of one.
#[test]
fn weight_of_a_single_gateway_is_sent_as_multipath() {
    let route = Route {
        nexthop: gateway("fe80::1", 5, 3),
        ..ipv6_route()
    };
    let message = route_message(RTM_NEWROUTE, &route);
    assert_eq!(message.read_u32(RTA_OIF), Err(Errno::ENODATA));
    let len: u16 = 8 + 4 + 16;
    let mut expected = [len.to_ne_bytes(), [0, 3]].concat();
    expected.extend(5i32.to_ne_bytes());
    expected.extend([20u16.to_ne_bytes(), RTA_GATEWAY.to_ne_bytes()].as_flattened());
    expected.extend("fe80::1".parse::<Ipv6Addr>().unwrap().octets());
    assert_eq!(message.read_data(RTA_MULTIPATH).unwrap(), expected);

    let read = route_from_netlink_message(&message).unwrap().unwrap();
    assert_eq!(read.nexthops, [gateway("fe80::1", 5, 3)].into());
}

#[test]
fn messages_that_cannot_be_built() {
    let refused = |route: Route| {
        let nl = Netlink::open().unwrap();
        let mut message =
            Message::new_route(&nl, RTM_NEWROUTE, route.family, route.protocol).unwrap();
        route_set_netlink_message(&route, &mut message).unwrap_err()
    };
    assert_eq!(
        refused(Route {
            nexthop: gateway("198.51.100.1", 0, 0),
            ..ipv4_route()
        }),
        Errno::EINVAL
    );
    assert_eq!(
        refused(Route {
            nexthop: gateway("198.51.100.1", 5, 0),
            ..ipv6_route()
        }),
        Errno::EINVAL
    );
    assert_eq!(
        refused(Route {
            nexthop: gateway("198.51.100.1", 5, 1),
            ..ipv6_route()
        }),
        Errno::EINVAL
    );
}

/// Cuts and damages what is in RTA_MULTIPATH and RTA_METRICS.
#[test]
fn damaged_messages_are_refused_or_read() {
    let route = Route {
        nexthops: [gateway("198.51.100.1", 5, 1), gateway("fe80::1", 6, 2)].into(),
        nexthop: RouteNextHop::default(),
        ..ipv4_route()
    };
    let multipath = route_message(RTM_NEWROUTE, &route)
        .read_data(RTA_MULTIPATH)
        .unwrap()
        .to_vec();
    let read = |attr_type: u16, data: &[u8]| {
        let message = received(|nl| {
            let mut message = Message::new_route(nl, RTM_NEWROUTE, AF_INET, RTPROT_STATIC)?;
            message.append_data(attr_type, data)?;
            Ok(message)
        });
        route_from_netlink_message(&message)
    };
    assert!(read(RTA_MULTIPATH, &multipath).unwrap().unwrap().nexthops == route.nexthops);
    for len in 0..multipath.len() {
        let _ = read(RTA_MULTIPATH, &multipath[..len]);
    }
    for i in 0..multipath.len() {
        for value in [0, 1, 7, 8, 9, 0x7f, 0xff] {
            let mut damaged = multipath.clone();
            damaged[i] = value;
            let _ = read(RTA_MULTIPATH, &damaged);
            let _ = read(RTA_METRICS, &damaged);
        }
    }
    // No address twice.
    let one = &multipath[8..16];
    let twice = [&[24, 0, 0, 0, 5, 0, 0, 0], one, one].concat();
    assert_eq!(read(RTA_MULTIPATH, &twice).err(), Some(Errno::EBADMSG));
    assert_eq!(read(RTA_MULTIPATH, &[0; 7]).err(), Some(Errno::EBADMSG));
}

#[test]
fn the_manager_remembers_what_the_kernel_has() {
    let mut m = manager();
    add_link(&mut m, 5, "test0", None);
    let process = |m: &mut Manager, message_type, route: &Route| {
        assert_eq!(
            manager_rtnl_process_route(m, &mut route_message(message_type, route)),
            Ok(true)
        );
    };

    process(&mut m, RTM_NEWROUTE, &ipv4_route());
    process(&mut m, RTM_NEWROUTE, &ipv4_route());
    assert_eq!(m.routes.len(), 1);
    let route = route_get(&m, &ipv4_route()).unwrap();
    assert!(route.exists() && route.source.get() == NetworkConfigSource::Foreign);
    // IPv6 routes are remembered one by one, those of IPv4 as they are.
    let two = |route: Route, a: &str, b: &str| Route {
        nexthops: [gateway(a, 5, 1), gateway(b, 5, 2)].into(),
        nexthop: RouteNextHop::default(),
        ..route
    };
    process(
        &mut m,
        RTM_NEWROUTE,
        &two(ipv4_route(), "198.51.100.1", "198.51.100.2"),
    );
    assert_eq!(m.routes.len(), 2);
    process(
        &mut m,
        RTM_NEWROUTE,
        &two(ipv6_route(), "fe80::1", "fe80::2"),
    );
    assert_eq!(m.routes.len(), 4);
    let ipv6 = route_get(&m, &ipv6_route()).unwrap();
    assert_eq!(ipv6.nexthop.weight.get(), 1);
    // Without a weight, the one that is known stays.
    process(&mut m, RTM_NEWROUTE, &ipv6_route());
    assert_eq!(ipv6.nexthop.weight.get(), 1);
    assert!(!link_has_default_gateway(
        &m,
        &link_get_by_index(&m, 5).unwrap(),
        AF_UNSPEC
    ));

    process(&mut m, RTM_DELROUTE, &ipv4_route());
    assert!(!route.exists() && route_get(&m, &ipv4_route()).is_none());
    assert_eq!(Rc::strong_count(&route), 1);
    process(
        &mut m,
        RTM_DELROUTE,
        &two(ipv6_route(), "fe80::1", "fe80::2"),
    );
    assert_eq!(m.routes.len(), 1);

    m.manage_foreign_routes = false;
    process(&mut m, RTM_NEWROUTE, &ipv4_route());
    assert_eq!(m.routes.len(), 1);
}

#[test]
fn default_gateways() {
    let mut m = manager();
    let links = [
        add_link(&mut m, 5, "test0", None),
        add_link(&mut m, 6, "test1", None),
    ];
    links
        .iter()
        .for_each(|link| link.state.set(LinkState::Configured));
    let default = |ifindex, priority| Route {
        dst: addr("0.0.0.0"),
        dst_prefixlen: 0,
        priority,
        nexthop: gateway("198.51.100.1", ifindex, 0),
        ..ipv4_route()
    };
    for route in [ipv4_route(), default(5, 20), default(6, 10), default(6, 30)] {
        manager_rtnl_process_route(&mut m, &mut route_message(RTM_NEWROUTE, &route)).unwrap();
    }
    assert!(link_has_default_gateway(&m, &links[1], AF_INET));
    assert!(!link_has_default_gateway(&m, &links[1], AF_INET6));
    let uplink = |exclude| manager_find_uplink(&m, AF_UNSPEC, exclude).map(|link| link.ifindex);
    assert_eq!(uplink(None), Ok(6));
    assert_eq!(uplink(Some(&links[1])), Ok(5));
    links[0].state.set(LinkState::Failed);
    assert_eq!(uplink(Some(&links[1])), Err(Errno::ENOENT));

    let reachable =
        |link: &Link, a| link_address_is_reachable(&m, link, addr(a), None).map(|a| a.is_none());
    assert_eq!(reachable(&links[0], "192.0.2.5"), Ok(true));
    assert_eq!(reachable(&links[0], "2001:db8::1"), Err(Errno::ENOENT));
}

fn verified(m: &Manager, text: &str) -> Vec<Rc<Route>> {
    let mut network = parse_network(m, text);
    network_drop_invalid_routes(&mut network);
    network.routes_by_section.into_values().collect()
}

#[test]
fn route_sections() {
    let mut m = manager();
    m.route_table_numbers_by_name.insert("blue".into(), 77);
    let routes = verified(
        &m,
        "[Network]\nGateway=192.0.2.1\nGateway=192.0.2.2\n\
         [Route]\nDestination=10.1.2.3/8\nTable=blue\nMetric=5\nMTUBytes=1K\nHopLimit=64\nQuickAck=yes\nHopLimit=\n\
         [Route]\nGateway=fe80::1@\n\
         [Route]\nGateway=fe80::1\nIPv6Preference=high\nGatewayOnLink=no\nScope=link\n\
         [Route]\nDestination=10.0.0.0/8\nType=unreachable\nTable=0\n\
         [Route]\nDestination=10.0.0.0/8\nType=broadcast\n\
         [Route]\nDestination=10.0.0.0/8\nMultiPathRoute=192.0.2.1@eth0 10\n\
         [Route]\nMetric=3\n",
    );
    let summary: Vec<_> = routes
        .iter()
        .map(|r| {
            (
                r.family,
                in_addr_prefix_to_string(r.dst, r.dst_prefixlen.into()),
                r.table,
                r.scope,
                r.priority,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                AF_INET,
                "0.0.0.0/0".into(),
                RT_TABLE_MAIN,
                RT_SCOPE_UNIVERSE,
                0
            ),
            (
                AF_INET,
                "0.0.0.0/0".into(),
                RT_TABLE_MAIN,
                RT_SCOPE_UNIVERSE,
                0
            ),
            (AF_INET, "10.0.0.0/8".into(), 77, RT_SCOPE_LINK, 5),
            (
                AF_INET6,
                "0.0.0.0/0".into(),
                RT_TABLE_MAIN,
                RT_SCOPE_UNIVERSE,
                IP6_RT_PRIO_USER
            ),
            (
                AF_INET,
                "10.0.0.0/8".into(),
                RT_TABLE_LOCAL,
                RT_SCOPE_LINK,
                0
            ),
            (
                AF_INET,
                "10.0.0.0/8".into(),
                RT_TABLE_MAIN,
                RT_SCOPE_UNIVERSE,
                0
            ),
        ]
    );
    assert_eq!(routes[2].metric.borrow().metrics, {
        let mut metrics = vec![0; usize::from(RTAX_QUICKACK) + 1];
        metrics[usize::from(RTAX_MTU)] = 1024;
        metrics[usize::from(RTAX_QUICKACK)] = 1;
        metrics
    });
    // There is no static address, so only GatewayOnLink=no keeps the gateway from being on the link.
    assert_eq!(
        routes
            .iter()
            .map(|r| r.flags & RTNH_F_ONLINK != 0)
            .collect::<Vec<_>>(),
        [true, true, false, false, false, false]
    );
    // A single path is not kept as a set.
    assert!(routes[5].nexthops.is_empty());
    assert_eq!(routes[5].nexthop.ifname.as_deref(), Some("eth0"));
    assert_eq!(
        (routes[5].nexthop.gateway(), routes[5].nexthop.weight.get()),
        (Some(addr("192.0.2.1")), 9)
    );

    let cleared = parse_network(
        &m,
        "[Route]\nDestination=10.0.0.0/8\n[Network]\nGateway=\nGateway=192.0.2.1\n",
    );
    assert_eq!(cleared.routes_by_section.len(), 1);
}

#[test]
fn gateways_from_dhcp_and_ra() {
    let m = manager();
    let verify = |dhcp: &str, text: &str| {
        let mut network = parse_network(&m, text);
        network.dhcp = crate::forward::AddressFamily::from_string(dhcp).unwrap();
        network_drop_invalid_routes(&mut network);
        network
            .routes_by_section
            .values()
            .map(|r| (r.family, r.nexthop.family, r.source.get()))
            .collect::<Vec<_>>()
    };
    let dhcp4 = [(AF_INET, AF_INET, NetworkConfigSource::Dhcp4)];
    let ra = [(AF_INET6, AF_INET6, NetworkConfigSource::NDisc)];
    assert_eq!(verify("ipv4", "[Route]\nGateway=_dhcp4\n"), dhcp4);
    assert_eq!(verify("ipv4", "[Route]\nGateway=_dhcp\n"), dhcp4);
    assert_eq!(verify("no", "[Route]\nGateway=_dhcp4\n"), []);
    assert_eq!(verify("no", "[Route]\nGateway=_ipv6ra\n"), ra);
    assert_eq!(
        verify("no", "[Route]\nGateway=_dhcp\nDestination=2001:db8::/32\n"),
        ra
    );
    assert_eq!(
        verify(
            "ipv4",
            "[Route]\nGateway=_dhcp4\nMultiPathRoute=192.0.2.1\n"
        ),
        []
    );
}

#[test]
fn metrics() {
    let mut metric = RouteMetric::default();
    route_metric_set(&mut metric, RTAX_MTU, 1400);
    route_metric_set(&mut metric, RTAX_QUICKACK, 1);
    route_metric_set(&mut metric, RTAX_QUICKACK, 0);
    assert_eq!(metric.metrics, [0, 0, 1400]);
    route_metric_set_full(&mut metric, RTAX_MTU, 1300, true);
    route_metric_set(&mut metric, RTAX_MTU, 1200);
    assert_eq!(
        (
            route_metric_get(&metric, RTAX_MTU),
            route_metric_get(&metric, u16::MAX)
        ),
        (1300, 0)
    );
    route_metric_set_full(&mut metric, RTAX_MTU, 0, true);
    assert!(metric == RouteMetric::default());
}

/// A dummy interface that is up.
pub(crate) fn create_interface(rtnl: &Netlink, ifname: &str) -> i32 {
    let mut message = Message::new_link(rtnl, RTM_NEWLINK, 0).unwrap();
    message.append_string(IFLA_IFNAME, ifname).unwrap();
    message.link_set_flags(IFF_UP, IFF_UP).unwrap();
    message.open_container(IFLA_LINKINFO).unwrap();
    message.append_string(IFLA_INFO_KIND, "dummy").unwrap();
    message.close_container().unwrap();
    rtnl.call(&mut message, 0).unwrap();
    nix::net::if_::if_nametoindex(ifname).unwrap() as i32
}

/// Processes requests and events until nothing happens for a while.
pub(crate) fn settle(m: &mut Manager) {
    loop {
        manager_process_remove_requests(m).unwrap();
        manager_process_requests(m).unwrap();
        if !sd_event::run(m, 50 * sd_basic::time::USEC_PER_MSEC).unwrap() {
            return;
        }
    }
}

/// What the kernel has, apart from what it made itself.
fn kernel_routes(m: &mut Manager) -> Vec<String> {
    let mut other = manager();
    other.rtnl = m.rtnl.clone();
    other.links_by_index = m.links_by_index.clone();
    let rtnl = m.rtnl().unwrap();
    let mut request = Message::new_route(&rtnl, RTM_GETROUTE, AF_UNSPEC, 0).unwrap();
    manager_enumerate_internal(&mut other, &rtnl, &mut request, manager_rtnl_process_route)
        .unwrap();
    let routes = other
        .routes
        .iter()
        .filter(|r| r.protocol != RTPROT_KERNEL && r.table == RT_TABLE_MAIN);
    let mut routes: Vec<_> = routes.map(|r| route_to_string(&other, r)).collect();
    routes.sort();
    routes
}

fn known_routes(m: &Manager) -> Vec<String> {
    let routes = m
        .routes
        .iter()
        .filter(|r| r.protocol != RTPROT_KERNEL && r.table == RT_TABLE_MAIN);
    let mut routes: Vec<_> = routes.map(|r| route_to_string(m, r)).collect();
    routes.sort();
    routes
}

#[test]
#[ignore = "needs a virtual machine"]
fn with_kernel() {
    let Some(namespace) = Namespace::enter() else {
        return;
    };
    // Without it the kernel has no local table, and calls every gateway invalid.
    namespace.run("ip link set lo up");
    let mut m = manager();
    let rtnl = EventNetlink::new(Netlink::open().unwrap());
    let ifindex = create_interface(&rtnl, "test0");
    rtnl.attach_event(&mut m, 0).unwrap();
    for (message_type, process) in [
        (
            RTM_NEWROUTE,
            manager_rtnl_process_route as fn(&mut Manager, &mut Message) -> Result<bool>,
        ),
        (RTM_DELROUTE, manager_rtnl_process_route),
        (RTM_NEWNEXTHOP, manager_rtnl_process_nexthop),
        (RTM_DELNEXTHOP, manager_rtnl_process_nexthop),
    ] {
        rtnl.add_match(message_type, Rc::new(process), "test")
            .unwrap();
    }
    m.rtnl = Some(rtnl);
    // The gateways are not ready before the route to them is known.
    namespace.run("ip addr add 192.0.2.10/24 dev test0");

    let mut network = parse_network(
        &m,
        "[Network]\nConfigureWithoutCarrier=yes\nAddress=192.0.2.10/24\n\
         [NextHop]\nId=20\nGateway=192.0.2.1\n\
         [NextHop]\nBlackhole=yes\nFamily=ipv6\n\
         [NextHop]\nGroup=20:5\nId=30\n\
         [Route]\nDestination=10.1.0.0/16\nGateway=192.0.2.1\nMTUBytes=1300\nMetric=7\n\
         [Route]\nDestination=10.2.0.0/16\nGateway=fe80::1\n\
         [Route]\nDestination=10.3.0.0/16\nNextHop=20\n\
         [Route]\nDestination=10.4.0.0/16\nMultiPathRoute=192.0.2.1 10\nMultiPathRoute=192.0.2.2@test0 20\nGatewayOnLink=yes\n\
         [Route]\nDestination=10.5.0.0/16\nNextHop=30\n\
         [Route]\nDestination=10.6.0.0/16\nType=prohibit\n\
         [Route]\nDestination=2001:db8:1::/48\nMultiPathRoute=fe80::1 10\nMultiPathRoute=fe80::2 20\n\
         [Route]\nDestination=2001:db8:2::/48\nGateway=fe80::1\nTCPCongestionControlAlgorithm=reno\n\
         [Route]\nDestination=2001:db8:3::/48\nNextHop=1\n",
    );
    network_drop_invalid_routes(&mut network);
    crate::networkd_nexthop::network_drop_invalid_nexthops(&m, &mut network);
    assert_eq!(
        (
            network.routes_by_section.len(),
            network.nexthops_by_section.len()
        ),
        (9, 3)
    );
    m.nexthop_ids = [20, 30].into();

    let network = Rc::new(network);
    let link = add_link(&mut m, ifindex, "test0", Some(Rc::clone(&network)));
    link.flags.set(IFF_UP);
    link.activated.set(true);

    link_request_static_routes(&mut m, &link, false).unwrap();
    link_request_static_nexthops(&mut m, &link, false).unwrap();
    assert!(!link.static_routes_configured.get());
    settle(&mut m);

    assert_eq!(link.state.get(), LinkState::Configuring);
    assert!(link.static_routes_configured.get() && link.static_nexthops_configured.get());
    assert_eq!(m.request_queue.list().len(), 0);
    let ids = |m: &Manager| {
        let mut ids: Vec<_> = m.nexthops_by_id.keys().copied().collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&m), [1, 20, 30]);
    // The one with two paths counts twice.
    let known = known_routes(&m);
    assert_eq!(known.len(), 10, "{known:#?}");
    assert_eq!(known, kernel_routes(&mut m));
    for route in m.routes().iter().filter(|r| r.protocol == RTPROT_STATIC) {
        assert_eq!(
            route.source.get(),
            NetworkConfigSource::Static,
            "{}",
            route_to_string(&m, route)
        );
        assert_eq!(route.state.get(), NetworkConfigState::CONFIGURED);
    }
    // The nexthop is a blackhole, so the route is.
    let blackhole = m.routes.iter().find(|r| r.nexthop_id == 1).unwrap();
    assert_eq!(blackhole.route_type, RTN_BLACKHOLE);
    assert_eq!(blackhole.dst, addr("2001:db8:3::"));

    // Nothing changes if everything is requested again, and nothing is lost if only what is not wanted is dropped.
    link_request_static_routes(&mut m, &link, false).unwrap();
    settle(&mut m);
    assert_eq!(known, known_routes(&m));
    link_drop_unmanaged_routes(&mut m, &link).unwrap();
    settle(&mut m);
    assert_eq!(known, kernel_routes(&mut m));

    // With the nexthop goes the route over it, of which the kernel says nothing.
    let nexthop = nexthop_get_by_id(&m, 20).unwrap();
    assert_eq!(nexthop.routes.borrow().len(), 1);
    nexthop_remove(&mut m, &nexthop).unwrap();
    drop(nexthop);
    settle(&mut m);
    // The group consisted only of it.
    assert_eq!(m.nexthops_by_id.keys().copied().collect::<Vec<_>>(), [1]);
    assert_eq!(known_routes(&m).len(), 8);
    assert_eq!(known_routes(&m), kernel_routes(&mut m));

    // Requests that a timer or the kernel takes back.
    let short = |dst: &str| Route {
        dst: addr(dst),
        source: Cell::new(NetworkConfigSource::Dhcp4),
        lifetime_usec: Cell::new(now(libc::CLOCK_BOOTTIME) + USEC_PER_SEC + USEC_PER_SEC / 2),
        nexthop: RouteNextHop::default(),
        scope: RT_SCOPE_LINK,
        ..ipv4_route()
    };
    assert_eq!(
        link_request_route(&mut m, &link, &short("10.7.0.0"), None, None),
        Ok(true)
    );
    assert_eq!(
        link_request_route(&mut m, &link, &short("10.7.0.0"), None, None),
        Ok(false)
    );
    settle(&mut m);
    let mut expected = short("10.7.0.0");
    expected.nexthop.ifindex = ifindex;
    let route = route_get(&m, &expected).unwrap();
    assert!(route.expire.get().is_some() && route.source.get() == NetworkConfigSource::Dhcp4);
    while route.exists() {
        settle(&mut m);
    }
    settle(&mut m);
    assert!(route_get(&m, &expected).is_none() && route.expire.get().is_none());
    assert_eq!(Rc::strong_count(&route), 1);
    assert_eq!(known_routes(&m), kernel_routes(&mut m));

    link.state.set(LinkState::Failed);
    link_drop_static_routes(&mut m, &link).unwrap();
    settle(&mut m);
    assert_eq!(known_routes(&m), Vec::<String>::new());
    assert_eq!(kernel_routes(&mut m), Vec::<String>::new());
    m.routes.clear();
    m.nexthops_by_id.clear();
}
