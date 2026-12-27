use libsystemd_network::icmp6_packet::Icmp6Packet;
use sd_basic::time::{TripleTimestamp, now};
use sd_event::Enabled;
use sd_netlink::linux::{IFF_MULTICAST, RT_TABLE_MAIN, RTPROT_STATIC};

use super::*;
use crate::networkd_dhcp_server::tests::{add_link, settings};
use crate::networkd_manager::manager_new;
use crate::networkd_route::network_drop_invalid_routes;

const ROUTER: &str = "fe80::1";

fn v6(s: &str) -> Ipv6Addr {
    s.parse().unwrap()
}

/// There is no interface of this name.
fn link(m: &mut Manager, text: &str) -> Rc<Link> {
    let mut network = settings(m, &format!("[Network]\nLinkLocalAddressing=ipv6\n{text}"));
    network_drop_invalid_routes(&mut network);
    let link = add_link(m, 42, "ndisc-test", network);
    link.flags.set(IFF_MULTICAST);
    link.ipv6ll_address.set(v6("fe80::2aff:fe00:2a"));
    link
}

/// An option of an RA, with zeros at its end.
fn option(option_type: u8, body: &[&[u8]]) -> Vec<u8> {
    let mut option = [&[option_type, 0], body.concat().as_slice()].concat();
    option.resize(option.len().next_multiple_of(8), 0);
    option[1] = (option.len() / 8) as u8;
    option
}

fn prefix(address: &str, flags: u8, valid: u32, preferred: u32) -> Vec<u8> {
    let times = [valid.to_be_bytes(), preferred.to_be_bytes()].concat();
    option(3, &[&[64, flags], &times, &[0; 4], &v6(address).octets()])
}

const ONLINK: u8 = ND_OPT_PI_FLAG_ONLINK;
const AUTO: u8 = ND_OPT_PI_FLAG_AUTO;

fn route(address: &str, prefixlen: u8, pref: u8, lifetime: u32) -> Vec<u8> {
    option(
        24,
        &[
            &[prefixlen, pref << 3],
            &lifetime.to_be_bytes(),
            &v6(address).octets(),
        ],
    )
}

fn rdnss(address: &str, lifetime: u32) -> Vec<u8> {
    option(
        25,
        &[&[0; 2], &lifetime.to_be_bytes(), &v6(address).octets()],
    )
}

fn packet(sender: &str, raw: Vec<u8>) -> Rc<Icmp6Packet> {
    Rc::new(Icmp6Packet::new(
        42,
        v6(sender),
        TripleTimestamp::now(),
        raw,
    ))
}

fn router(sender: &str, pref: u8, lifetime: u16, options: &[Vec<u8>]) -> Rc<NDiscRouter> {
    let [a, b] = lifetime.to_be_bytes();
    let raw = [
        &[134, 0, 0, 0, 0, pref << 3, a, b, 0, 0, 0, 0, 0, 0, 0, 0],
        options.concat().as_slice(),
    ]
    .concat();
    NDiscRouter::parse(&NDisc::new(), packet(sender, raw)).unwrap()
}

fn redirect(sender: &str, target: &str, destination: &str) -> Rc<NDiscRedirect> {
    let raw = [
        &[137, 0, 0, 0, 0, 0, 0, 0],
        v6(target).octets().as_slice(),
        &v6(destination).octets(),
    ]
    .concat();
    NDiscRedirect::parse(&NDisc::new(), packet(sender, raw)).unwrap()
}

fn neighbor(sender: &str, target: &str, is_router: bool) -> NDiscEvent {
    let raw = [
        &[136, 0, 0, 0, u8::from(is_router) << 7, 0, 0, 0],
        v6(target).octets().as_slice(),
    ]
    .concat();
    NDiscEvent::Neighbor(NDiscNeighbor::parse(&NDisc::new(), packet(sender, raw)).unwrap())
}

/// What is requested, sorted. Nothing gets to the kernel here.
fn requests(m: &Manager) -> Vec<String> {
    let via = |r: &Route| match nexthop_get_request_by_id(m, r.nexthop_id) {
        Some(req) => format!("nexthop {}", request_get_nexthop(&req).unwrap().gw.unwrap()),
        None => r.nexthop.gateway().map_or_else(
            || format!("dev {}", r.nexthop.ifindex),
            |gw| format!("via {gw}"),
        ),
    };
    let describe = |req: &Rc<Request>| match &req.object {
        RequestObject::Address(a) => format!(
            "{}/{} from {}",
            a.in_addr,
            a.prefixlen.get(),
            a.provider.get().unwrap()
        ),
        RequestObject::NextHop(n) => format!("nexthop {}", n.gw.unwrap()),
        RequestObject::Route(r) => {
            assert_eq!(r.table, RT_TABLE_MAIN);
            format!(
                "{}/{} {} metric {} proto {}",
                r.dst,
                r.dst_prefixlen,
                via(r),
                r.priority,
                r.protocol
            )
        }
        _ => panic!(),
    };
    let mut requests: Vec<_> = m.request_queue.iter().map(describe).collect();
    requests.sort();
    requests
}

#[test]
fn router_advertisements() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "[IPv6AcceptRA]\nUseDomains=yes\nUsePREF64=yes\n");

    let portal = option(37, &[b"http://portal.example.com/"]);
    let pref64 = option(
        38,
        &[
            &(1800_u16 & !7).to_be_bytes(),
            &v6("64:ff9b::").octets()[..12],
        ],
    );
    let dnssl = option(
        31,
        &[&[0; 2], &600_u32.to_be_bytes(), b"\x03lab\x07example\0"],
    );
    let options = [
        prefix("2001:db8:1::", ONLINK | AUTO, 3600, 1800),
        prefix("2001:db8:2::", ONLINK, 3600, 1800),
        // More preferred than valid, link-local.
        prefix("2001:db8:3::", AUTO, 1800, 3600),
        prefix("fe80::", ONLINK | AUTO, 3600, 1800),
        route("2001:db8:8000::", 33, SD_NDISC_PREFERENCE_LOW, 600),
        rdnss("2001:db8::53", 600),
        dnssl,
        portal.clone(),
        option(37, &[b"http://another.example.com/"]),
        pref64.clone(),
    ];
    let rt = router(ROUTER, SD_NDISC_PREFERENCE_HIGH, 1800, &options);
    ndisc_handler(m, &NDiscEvent::Router(Rc::clone(&rt)), &link);

    let expected = [
        "2001:db8:1::/64 dev 42 metric 512 proto 9",
        "2001:db8:1::ff:fe00:2a/64 from fe80::1",
        "2001:db8:2::/64 dev 42 metric 512 proto 9",
        "2001:db8:8000::/33 nexthop fe80::1 metric 2048 proto 9",
        "::/0 nexthop fe80::1 metric 512 proto 9",
        "nexthop fe80::1",
    ];
    assert_eq!(requests(m), expected);
    assert_eq!(
        (link.ndisc_messages.get(), link.ndisc_configured.get()),
        (6, false)
    );
    assert_eq!(link.state.get(), LinkState::Configuring);

    // Those that ask for something again do not make more requests.
    let again = router(ROUTER, SD_NDISC_PREFERENCE_HIGH, 1800, &options);
    ndisc_handler(m, &NDiscEvent::Router(again), &link);
    assert_eq!(requests(m), expected);

    let rdnss_of = |link: &Link| -> Vec<_> {
        link.ndisc_rdnss
            .borrow()
            .iter()
            .map(|a| (a.router, a.data))
            .collect()
    };
    assert_eq!(rdnss_of(&link), [(v6(ROUTER), v6("2001:db8::53"))]);
    assert_eq!(link.ndisc_dnssl.borrow()[0].data, "lab.example");
    assert_eq!(link.ndisc_captive_portals.borrow().len(), 1);
    assert_eq!(
        link.ndisc_captive_portals.borrow()[0].data,
        "http://portal.example.com/"
    );
    assert_eq!(link.ndisc_pref64.borrow()[0].data, (96, v6("64:ff9b::")));
    assert!(m.event_loop().enabled(link.ndisc_expire.get().unwrap()) != Enabled::Off);

    // The address of the router changes.
    ndisc_handler(m, &neighbor("fe80::2", ROUTER, true), &link);
    assert_eq!(rdnss_of(&link), [(v6("fe80::2"), v6("2001:db8::53"))]);
    assert!(
        link.ndisc_routers_by_sender
            .borrow()
            .contains_key(&v6("fe80::2"))
    );

    // Another router has the last word about things that are equal, but its default route is its own.
    let options = [
        rdnss("2001:db8::53", 0),
        prefix("2001:db8:2::", ONLINK, 0, 0),
        pref64,
    ];
    ndisc_handler(
        m,
        &NDiscEvent::Router(router("fe80::3", 0, 0, &options)),
        &link,
    );
    assert!(link.ndisc_rdnss.borrow().is_empty());
    assert_eq!(link.ndisc_pref64.borrow()[0].router, v6("fe80::3"));
    assert_eq!(requests(m), [&expected[..2], &expected[3..]].concat());

    // It is not a router anymore.
    ndisc_handler(m, &neighbor("fe80::2", "fe80::2", false), &link);
    assert!(link.ndisc_routers_by_sender.borrow().is_empty());
    assert_eq!(link.ndisc_dnssl.borrow().len(), 1);

    ndisc_flush(m, &link);
    assert_eq!(requests(m), [""; 0]);
    assert!(link.ndisc_dnssl.borrow().is_empty() && link.ndisc_captive_portals.borrow().is_empty());
    assert_eq!(link.ndisc_messages.get(), 0);
}

#[test]
fn lost_default_router() {
    let m = &mut manager_new(true).unwrap();
    m.manage_foreign_nexthops = false;
    let link = link(
        m,
        "[Route]\nGateway=_ipv6ra\n[Route]\nGateway=_ipv6ra\nMetric=7\nDestination=2001:db8::/32\n",
    );
    ndisc_handler(m, &NDiscEvent::Router(router(ROUTER, 0, 1800, &[])), &link);
    let expected = [
        "2001:db8::/32 via fe80::1 metric 7 proto 9",
        "::/0 via fe80::1 metric 1024 proto 9",
    ];
    assert_eq!(requests(m), expected);

    // Of another router there is nothing to be removed.
    ndisc_handler(m, &NDiscEvent::Router(router("fe80::2", 0, 0, &[])), &link);
    assert_eq!(requests(m), expected);
    ndisc_handler(m, &NDiscEvent::Router(router(ROUTER, 0, 0, &[])), &link);
    assert_eq!(requests(m), [""; 0]);
    assert!(link.ndisc_configured.get());
}

#[test]
fn preference_changes() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    for (pref, metric) in [
        (SD_NDISC_PREFERENCE_LOW, 2048),
        (SD_NDISC_PREFERENCE_HIGH, 512),
        (SD_NDISC_PREFERENCE_MEDIUM, 1024),
    ] {
        ndisc_handler(
            m,
            &NDiscEvent::Router(router(ROUTER, pref, 1800, &[])),
            &link,
        );
        let route = format!("::/0 nexthop fe80::1 metric {metric} proto 9");
        assert_eq!(requests(m), [route.as_str(), "nexthop fe80::1"]);
    }
}

#[test]
fn static_route_wins() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    let mut configured = Route {
        family: AF_INET6,
        dst: v6("2001:db8::").into(),
        dst_prefixlen: 64,
        protocol: RTPROT_STATIC,
        priority: 1024,
        source: Cell::new(NetworkConfigSource::Static),
        ..Route::default()
    };
    configured.nexthop.ifindex = 42;
    link_request_route(m, &link, &configured, None, None).unwrap();
    let expected = ["2001:db8::/64 dev 42 metric 1024 proto 4"];

    let options = [prefix("2001:db8::", ONLINK, 3600, 1800)];
    ndisc_handler(
        m,
        &NDiscEvent::Router(router(ROUTER, 0, 0, &options)),
        &link,
    );
    assert_eq!(requests(m), expected);
    ndisc_handler(
        m,
        &NDiscEvent::Router(router(ROUTER, 0, 0, &[prefix("2001:db8::", ONLINK, 0, 0)])),
        &link,
    );
    assert_eq!(requests(m), expected);
    ndisc_flush(m, &link);
    assert_eq!(requests(m), expected);
}

#[test]
fn filters() {
    let m = &mut manager_new(true).unwrap();
    let text = "[IPv6AcceptRA]\nRouterDenyList=fe80::2\nPrefixAllowList=2001:db8:1::/48\nRouteDenyList=2001:db8:2::/48\n\
                UseGateway=no\nUseAutonomousPrefix=no\n";
    let link = link(m, text);
    let options = [
        prefix("2001:db8:1::", ONLINK | AUTO, 3600, 1800),
        prefix("2001:db8:2::", ONLINK | AUTO, 3600, 1800),
        route("2001:db8:1::", 48, 0, 600),
        route("2001:db8:2::", 48, 0, 600),
    ];
    ndisc_handler(
        m,
        &NDiscEvent::Router(router("fe80::2", 0, 1800, &options)),
        &link,
    );
    assert_eq!(requests(m), [""; 0]);
    ndisc_handler(
        m,
        &NDiscEvent::Router(router(ROUTER, 0, 1800, &options)),
        &link,
    );
    let expected = [
        "2001:db8:1::/48 nexthop fe80::1 metric 1024 proto 9",
        "2001:db8:1::/64 dev 42 metric 1024 proto 9",
        "nexthop fe80::1",
    ];
    assert_eq!(requests(m), expected);
}

#[test]
fn limits() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    let address = |i: usize| format!("2001:db8:{i:x}::");
    let receive = |m: &mut Manager, option: Vec<u8>| {
        ndisc_handler(
            m,
            &NDiscEvent::Router(router(ROUTER, 0, 0, &[option])),
            &link,
        );
    };
    let count = |m: &Manager, request_type| {
        m.request_queue
            .iter()
            .filter(|r| r.request_type == request_type)
            .count()
    };

    for i in 0..70 {
        receive(m, prefix(&address(i), AUTO, 3600, 1800));
        receive(m, rdnss(&address(i), 600));
    }
    assert_eq!(count(m, RequestType::Address), NDISC_ADDRESS_MAX);
    assert_eq!(link.ndisc_rdnss.borrow().len(), NDISC_RDNSS_MAX);
    // Renewing works nevertheless.
    receive(m, rdnss(&address(0), 1200));
    let lifetimes = |i: usize| link.ndisc_rdnss.borrow()[i].lifetime_usec;
    assert!(lifetimes(0) > lifetimes(1) + 500 * USEC_PER_SEC);

    for i in 0..520 {
        receive(m, prefix(&address(i), ONLINK, 3600, 1800));
    }
    assert_eq!(count(m, RequestType::Route), NDISC_ROUTE_MAX);

    for i in 1..=70 {
        let rt = router(&format!("fe80::{i:x}"), 0, 1800, &[]);
        ndisc_handler(m, &NDiscEvent::Router(rt), &link);
    }
    assert_eq!(
        link.ndisc_routers_by_sender.borrow().len(),
        NDISC_ROUTER_MAX
    );
    // There were too many already.
    assert_eq!(count(m, RequestType::Route), NDISC_ROUTE_MAX);
    assert_eq!(count(m, RequestType::NextHop), 0);
}

#[test]
fn most_short_lived_captive_portal_goes() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    for i in 0..65 {
        let portal = option(37, &[format!("http://{i}.example.com/").as_bytes()]);
        ndisc_handler(
            m,
            &NDiscEvent::Router(router(ROUTER, 0, 2000 - i, &[portal])),
            &link,
        );
    }
    let portals = link.ndisc_captive_portals.borrow();
    assert_eq!(portals.len(), NDISC_CAPTIVE_PORTAL_MAX);
    assert!(!portals.iter().any(|p| p.data == "http://63.example.com/"));
    assert!(portals.iter().any(|p| p.data == "http://64.example.com/"));
}

#[test]
fn redirects() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    let receive = |m: &mut Manager, rd| ndisc_handler(m, &NDiscEvent::Redirect(rd), &link);

    // We do not know that router.
    receive(m, redirect(ROUTER, "fe80::2", "2001:db8::1"));
    assert_eq!(requests(m), [""; 0]);

    let high = router(ROUTER, SD_NDISC_PREFERENCE_HIGH, 1800, &[]);
    ndisc_handler(m, &NDiscEvent::Router(Rc::clone(&high)), &link);
    ndisc_handler(
        m,
        &NDiscEvent::Router(router("fe80::9", SD_NDISC_PREFERENCE_LOW, 1800, &[])),
        &link,
    );
    let defaults = [
        "::/0 nexthop fe80::1 metric 512 proto 9",
        "::/0 nexthop fe80::9 metric 2048 proto 9",
    ];
    let with_defaults = |others: &[&str]| {
        let mut all = [
            &defaults[..],
            &["nexthop fe80::1", "nexthop fe80::9"],
            others,
        ]
        .concat();
        all.sort_unstable();
        all.into_iter().map(String::from).collect::<Vec<_>>()
    };
    // There is a better one.
    receive(m, redirect("fe80::9", "fe80::2", "2001:db8::1"));
    assert_eq!(requests(m), with_defaults(&[]));

    receive(m, redirect(ROUTER, "fe80::2", "2001:db8::1"));
    let via_2 = [
        "2001:db8::1/128 nexthop fe80::2 metric 1024 proto 1",
        "nexthop fe80::2",
    ];
    assert_eq!(requests(m), with_defaults(&via_2));
    let lifetime_usec = high.get_lifetime_timestamp(CLOCK_BOOTTIME).unwrap();
    let of_route = |req: &Rc<Request>| {
        request_get_route(req)
            .filter(|r| r.dst_prefixlen == 128)
            .cloned()
    };
    assert_eq!(
        m.request_queue
            .iter()
            .find_map(of_route)
            .unwrap()
            .lifetime_usec
            .get(),
        lifetime_usec
    );

    // Now that one is the first hop, and says that the destination is on the link.
    receive(m, redirect(ROUTER, "fe80::3", "2001:db8::1"));
    assert_eq!(requests(m), with_defaults(&via_2));
    ndisc_handler(
        m,
        &NDiscEvent::Router(router("fe80::2", SD_NDISC_PREFERENCE_LOW, 0, &[])),
        &link,
    );
    assert_eq!(
        requests(m),
        with_defaults(&[]),
        "a router without a lifetime makes redirects to it invalid"
    );
    receive(m, redirect(ROUTER, "2001:db8::1", "2001:db8::1"));
    let on_link = ["2001:db8::1/128 dev 42 metric 1024 proto 1"];
    assert_eq!(requests(m), with_defaults(&on_link));

    // Then the default router may change it again.
    receive(m, redirect(ROUTER, "fe80::4", "2001:db8::1"));
    let via_4 = [
        "2001:db8::1/128 nexthop fe80::4 metric 1024 proto 1",
        "nexthop fe80::4",
    ];
    assert_eq!(requests(m), with_defaults(&via_4));
    ndisc_handler(m, &neighbor("fe80::4", "fe80::4", false), &link);
    assert_eq!(requests(m), with_defaults(&[]));
    assert!(link.ndisc_redirects.borrow().is_empty());
}

/// RFC 4862 section 5.5.3 (e)
#[test]
fn lifetime_of_addresses() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    let hour = 3600;
    let usec = |sec: u32| Usec::from(sec) * USEC_PER_SEC;
    for (remaining, announced, expected) in [
        (None, 600, 600),
        (Some(hour), 600, hour),
        (Some(hour), 2 * hour, 2 * hour),
        (Some(3 * hour), 600, 2 * hour),
        (Some(4 * hour), 3 * hour, 3 * hour),
    ] {
        let address = Address::new(v6("2001:db8::1").into(), 64);
        let now = now(CLOCK_BOOTTIME);
        link.addresses_set.borrow_mut().clear();
        if let Some(remaining) = remaining {
            address.source.set(NetworkConfigSource::NDisc);
            address.lifetime_valid_usec.set(now + usec(remaining));
            link.addresses_set
                .borrow_mut()
                .insert(Rc::new(address.clone()));
        }
        let rt = router(
            ROUTER,
            0,
            0,
            &[prefix("2001:db8::", AUTO, announced, announced)],
        );
        assert!(rt.option_rewind());
        ndisc_address_set_lifetime(&address, &link, &rt).unwrap();
        let valid = address.lifetime_valid_usec.get();
        assert!(
            valid.abs_diff(now + usec(expected)) < usec(60),
            "{remaining:?} {announced}"
        );
        assert!(address.lifetime_preferred_usec.get() <= valid);
    }
}

#[test]
fn conflicting_addresses() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    let options = [prefix("2001:db8::", AUTO, 3600, 1800)];
    let existing = Address::new(v6("2001:db8::ff:fe00:2a").into(), 128);
    existing.source.set(NetworkConfigSource::Static);
    existing.state.set(NetworkConfigState::CONFIGURED);
    link.addresses_set.borrow_mut().insert(Rc::new(existing));
    ndisc_handler(
        m,
        &NDiscEvent::Router(router(ROUTER, 0, 0, &options)),
        &link,
    );
    assert_eq!(requests(m), [""; 0]);

    // Is there another one after a conflict?
    let address = Address::new(v6("2001:db8::ff:fe00:2a").into(), 64);
    address.source.set(NetworkConfigSource::NDisc);
    ndisc_reconfigure_address(m, &Rc::new(address), &link).unwrap();
    assert_eq!(requests(m), [""; 0]);
}

#[test]
fn enabled() {
    let m = &mut manager_new(true).unwrap();
    let mut enabled = |text: &str, ip_forwarding| {
        let link = link(m, text);
        m.ip_forwarding[1] = ip_forwarding;
        link_ndisc_enabled(m, &link)
    };
    assert!(enabled("", None));
    assert!(enabled("", Some(false)));
    assert!(!enabled("", Some(true)));
    assert!(enabled("IPv6AcceptRA=yes\n", Some(true)));
    assert!(!enabled("IPv6AcceptRA=no\n", None));
    assert!(!enabled("IPv6SendRA=yes\n", None));
    assert!(!enabled("LinkLocalAddressing=no\nIPv6AcceptRA=yes\n", None));
}

#[test]
fn adjust() {
    let m = manager_new(true).unwrap();
    let text = "[Network]\nLinkLocalAddressing=no\nIPv6AcceptRA=yes\n[IPv6AcceptRA]\nRouterAllowList=fe80::1\n\
                RouterDenyList=fe80::2\nPrefixDenyList=2001:db8::/32\n";
    let mut network = settings(&m, text);
    network_adjust_ndisc(&mut network);
    assert_eq!(network.ndisc, Some(false));
    let lists = [
        &network.ndisc_allow_listed_router,
        &network.ndisc_deny_listed_router,
        &network.ndisc_allow_listed_prefix,
        &network.ndisc_deny_listed_prefix,
    ];
    assert_eq!(lists.map(IndexSet::len), [1, 0, 0, 1]);

    let client = |value| {
        settings(&m, &format!("[IPv6AcceptRA]\nDHCPv6Client={value}\n")).ndisc_start_dhcp6_client
    };
    assert_eq!(client("no"), Ipv6AcceptRaStartDhcp6Client::No);
    assert_eq!(client("1"), Ipv6AcceptRaStartDhcp6Client::Yes);
    assert_eq!(client("always"), Ipv6AcceptRaStartDhcp6Client::Always);
    assert_eq!(client("sometimes"), Ipv6AcceptRaStartDhcp6Client::Yes);
}

#[test]
fn nexthop_id() {
    let m = &mut manager_new(true).unwrap();
    let link = link(m, "");
    let nexthop = NextHop {
        protocol: RTPROT_RA,
        gw: Some(v6(ROUTER).into()),
        provider: Cell::new(None),
        ..NextHop::default()
    };
    let input = [
        &[RTPROT_RA],
        &b"ndisc-test"[..],
        &v6(ROUTER).octets(),
        &[0; 16],
        &[3, 0, 0, 0, 0, 0, 0, 0],
    ]
    .concat();
    let hash = sd_basic::siphash24::siphash24(&input, &NDISC_NEXTHOP_APP_ID.bytes);
    let id = ndisc_generate_nexthop_id(&nexthop, &link, NDISC_NEXTHOP_APP_ID, 3);
    assert_eq!(id, (hash as u32) ^ ((hash >> 32) as u32));
}
