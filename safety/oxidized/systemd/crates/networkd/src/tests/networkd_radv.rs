use sd_netlink::linux::IFF_MULTICAST;

use super::*;
use crate::networkd_dhcp_server::tests::{add_link, settings};
use crate::networkd_manager::manager_new;

const MIN: Usec = 60 * USEC_PER_SEC;

fn v6(s: &str) -> Ipv6Addr {
    s.parse().unwrap()
}

fn adjusted(m: &Manager, text: &str) -> Network {
    let mut network = settings(m, &format!("[Network]\nLinkLocalAddressing=ipv6\n{text}"));
    network_adjust_radv(&mut network);
    network
}

/// There is no interface of this name.
fn link(m: &mut Manager, text: &str) -> Rc<Link> {
    let network = adjusted(m, text);
    let link = add_link(m, 42, "radv-test", network);
    link.flags.set(IFF_MULTICAST);
    link
}

#[test]
fn prefix_delegation() {
    for (names, expected) in [
        (["no", "false", "0"], Some(RadvPrefixDelegation::empty())),
        (["yes", "true", "1"], Some(RadvPrefixDelegation::BOTH)),
        (["static"; 3], Some(RadvPrefixDelegation::STATIC)),
        (["dhcpv6"; 3], Some(RadvPrefixDelegation::DHCP6)),
        (["", "dhcp", "Static"], None),
    ] {
        assert!(
            names
                .iter()
                .all(|s| radv_prefix_delegation_from_string(s) == expected),
            "{names:?}"
        );
    }

    let m = manager_new(true).unwrap();
    for (line, expected, dhcp_pd) in [
        ("IPv6SendRA=yes", RadvPrefixDelegation::STATIC, false),
        ("IPv6SendRA=no", RadvPrefixDelegation::empty(), false),
        (
            "IPv6SendRA=yes\nIPv6SendRA=dhcpv6",
            RadvPrefixDelegation::STATIC,
            false,
        ),
        ("IPv6PrefixDelegation=yes", RadvPrefixDelegation::BOTH, true),
        (
            "IPv6PrefixDelegation=dhcpv6",
            RadvPrefixDelegation::DHCP6,
            true,
        ),
        (
            "IPv6PrefixDelegation=yes\nDHCPPrefixDelegation=no",
            RadvPrefixDelegation::BOTH,
            false,
        ),
        (
            "LinkLocalAddressing=no\nIPv6SendRA=yes",
            RadvPrefixDelegation::empty(),
            false,
        ),
        (
            "LinkLocalAddressing=no\nIPv6SendRA=yes\nAddress=fe80::5/64",
            RadvPrefixDelegation::STATIC,
            false,
        ),
    ] {
        let n = adjusted(&m, &format!("{line}\n"));
        assert_eq!(
            (n.router_prefix_delegation, n.dhcp_pd),
            (expected, Some(dhcp_pd)),
            "{line}"
        );
    }
}

#[test]
fn router_settings() {
    let m = manager_new(true).unwrap();
    let n = settings(
        &m,
        "[IPv6SendRA]\nRouterLifetimeSec=20m\nReachableTimeSec=1ms\nRetransmitSec=infinity\nManaged=yes\n\
         OtherInformation=yes\nRouterPreference=high\nHopLimit=7\nEmitDNS=no\nDNS=_link_local 2001:db8::53 :: foo\n\
         EmitDomains=no\nDomains=example.com foo.test\nDNSLifetimeSec=5min\nUplinkInterface=uplink\nHomeAgent=yes\n\
         HomeAgentLifetimeSec=4min\nHomeAgentPreference=65535\n",
    );
    assert_eq!(
        (
            n.router_lifetime_usec,
            n.router_reachable_usec,
            n.router_retransmit_usec
        ),
        (20 * MIN, 1000, USEC_INFINITY)
    );
    assert!(
        n.router_managed
            && n.router_other_information
            && !n.router_emit_dns
            && !n.router_emit_domains
    );
    assert_eq!(
        (n.router_preference, n.router_hop_limit),
        (SD_NDISC_PREFERENCE_HIGH, 7)
    );
    assert_eq!(n.router_dns, [Ipv6Addr::UNSPECIFIED, v6("2001:db8::53")]);
    assert!(
        n.router_search_domains
            .iter()
            .eq(["example.com", "foo.test"])
    );
    assert_eq!(
        (n.router_dns_lifetime_usec, n.router_uplink_name.as_deref()),
        (5 * MIN, Some("uplink"))
    );
    assert!(n.router_home_agent_information);
    assert_eq!(
        (n.home_agent_lifetime_usec, n.router_home_agent_preference),
        (4 * MIN, u16::MAX)
    );

    // Clamped, reset, and what is not valid.
    let set = |lines: &str| {
        settings(
            &m,
            &format!("[IPv6SendRA]\nHomeAgentLifetimeSec=9\nReachableTimeSec=9\n{lines}\n"),
        )
    };
    let lifetime = |s| {
        set(&format!("RouterLifetimeSec=8\nRouterLifetimeSec={s}")).router_lifetime_usec
            / USEC_PER_SEC
    };
    assert_eq!(
        ["0", "3", "4", "9000", "9001", "infinity", "", "foo"].map(lifetime),
        [0, 4, 4, 9000, 9000, 9000, 1800, 8]
    );
    let reachable = |s| set(&format!("ReachableTimeSec={s}")).router_reachable_usec / USEC_PER_SEC;
    assert_eq!(
        ["", "0", "4294967", "4294968", "foo"].map(reachable),
        [0, 0, 4_294_967, 9, 9]
    );
    let home_agent =
        |s| set(&format!("HomeAgentLifetimeSec={s}")).home_agent_lifetime_usec / USEC_PER_SEC;
    assert_eq!(
        ["", "0", "65535", "65536", "infinity"].map(home_agent),
        [0, 9, 65_535, 9, 9]
    );
    let preference =
        |s| set(&format!("RouterPreference=high\nRouterPreference={s}")).router_preference;
    assert_eq!(
        ["", "medium", "normal", "default", "low", "foo"].map(preference),
        [0, 0, 0, 0, 3, 1]
    );
    assert!(set("DNS=2001:db8::53\nDNS=").router_dns.is_empty());
    assert!(
        set("Domains=example.com\nDomains=")
            .router_search_domains
            .is_empty()
    );
}

#[test]
fn prefixes() {
    let m = manager_new(true).unwrap();
    let n = adjusted(
        &m,
        "IPv6SendRA=yes\n\
         [IPv6Prefix]\nPrefix=2001:db8:1::1/64\n\
         [IPv6Prefix]\nPrefix=2001:db8:2::/80\nOnLink=no\nAddressAutoconfiguration=no\nAssign=yes\nRouteMetric=8\n\
         ValidLifetimeSec=infinity\nPreferredLifetimeSec=1h\n\
         [IPv6RoutePrefix]\nRoute=2001:db8:3::/48\nLifetimeSec=1h\nPreference=low\n\
         [IPv6RoutePrefix]\nRoute=::/0\n\
         [IPv6PREF64Prefix]\nPrefix=64:ff9b::/96\nLifetimeSec=65528\n",
    );
    let of = |i: usize| {
        let p = &n.prefixes_by_section[i];
        assert!(!p.assign, "too long");
        let NDiscPrefix {
            flags,
            prefixlen,
            address,
            valid_lifetime,
            preferred_lifetime,
            ..
        } = p.prefix;
        (
            address,
            prefixlen,
            flags,
            valid_lifetime / MIN,
            preferred_lifetime / MIN,
            p.route_metric,
        )
    };
    assert_eq!(of(0), (v6("2001:db8:1::"), 64, 0xc0, 60, 30, 0));
    assert_eq!(
        of(1),
        (v6("2001:db8:2::"), 80, 0, USEC_INFINITY / MIN, 60, 8)
    );
    assert_eq!(n.prefixes_by_section.len(), 2);

    let routes: Vec<_> = n
        .route_prefixes_by_section
        .values()
        .map(|r| r.route)
        .collect();
    let route = |address, prefixlen, preference| NDiscRoute {
        address: v6(address),
        prefixlen,
        preference,
        lifetime: 60 * MIN,
        valid_until: USEC_INFINITY,
    };
    assert_eq!(
        routes,
        [
            route("2001:db8:3::", 48, SD_NDISC_PREFERENCE_LOW),
            route("::", 0, 0)
        ]
    );
    let NDiscPrefix64 {
        prefix,
        prefixlen,
        lifetime,
        ..
    } = n.pref64_prefixes_by_section[0].prefix64;
    assert_eq!(
        (prefix, prefixlen, lifetime),
        (v6("64:ff9b::"), 96, 65_528 * USEC_PER_SEC)
    );
}

#[test]
fn invalid_sections() {
    let m = manager_new(true).unwrap();
    let count = |n: &Network| {
        [
            n.prefixes_by_section.len(),
            n.route_prefixes_by_section.len(),
            n.pref64_prefixes_by_section.len(),
        ]
    };
    for section in [
        "[IPv6Prefix]\n",
        "[IPv6Prefix]\nAssign=yes\n",
        "[IPv6Prefix]\nPrefix=::/64\n",
        "[IPv6Prefix]\nPrefix=2000::/2\n",
        "[IPv6Prefix]\nPrefix=2001:db8::/129\n",
        "[IPv6Prefix]\nPrefix=192.0.2.0/24\n",
        "[IPv6Prefix]\nPrefix=2001:db8::/64\nOnLink=foo\n",
        "[IPv6Prefix]\nPrefix=2001:db8::/64\nAssign=foo\n",
        "[IPv6Prefix]\nPrefix=2001:db8::/64\nRouteMetric=foo\nRouteMetric=1\n",
        "[IPv6Prefix]\nPrefix=2001:db8::/64\nValidLifetimeSec=4294967295\n",
        "[IPv6Prefix]\nPrefix=2001:db8::/64\nValidLifetimeSec=1min\n",
        "[IPv6RoutePrefix]\nRoute=foo\n",
        "[IPv6RoutePrefix]\nRoute=2001:db8::/64\nLifetimeSec=foo\n",
        "[IPv6RoutePrefix]\nRoute=2001:db8::/64\nPreference=foo\n",
        "[IPv6PREF64Prefix]\nPrefix=64:ff9b::/95\n",
        "[IPv6PREF64Prefix]\nPrefix=64:ff9b::/96\nLifetimeSec=65529\n",
    ] {
        assert_eq!(
            count(&adjusted(&m, &format!("IPv6SendRA=yes\n{section}"))),
            [0; 3],
            "{section}"
        );
    }

    let valid = "[IPv6Prefix]\nPrefix=2001:db8::/64\nToken=foo\nPreferredLifetimeSec=4294967294\nValidLifetimeSec=infinity\n\
                 [IPv6RoutePrefix]\n[IPv6RoutePrefix]\nLifetimeSec=0\n[IPv6PREF64Prefix]\nPrefix=64:ff9b::/96\n";
    // A section without settings is not there at all.
    assert_eq!(
        count(&adjusted(&m, &format!("IPv6SendRA=yes\n{valid}"))),
        [1, 1, 1]
    );
    assert_eq!(
        count(&adjusted(&m, &format!("IPv6SendRA=no\n{valid}"))),
        [0; 3]
    );
    assert_eq!(
        count(&adjusted(
            &m,
            &format!("IPv6PrefixDelegation=dhcpv6\n{valid}")
        )),
        [0; 3]
    );
}

#[test]
fn assigned_addresses() {
    let m = &mut manager_new(true).unwrap();
    let link = link(
        m,
        "IPv6SendRA=yes\n\
         [IPv6Prefix]\nPrefix=2001:db8:1::/64\nAssign=yes\nRouteMetric=8\nToken=static:::7\nToken=eui64\n\
         [IPv6Prefix]\nPrefix=2001:db8:2::/64\n\
         [IPv6Prefix]\nPrefix=2001:db8:3::/80\nAssign=yes\n",
    );
    link_request_radv_addresses(m, &link).unwrap();
    let addresses: Vec<_> = m
        .request_queue
        .iter()
        .map(|req| match &req.object {
            RequestObject::Address(a) => (
                a.in_addr.to_string(),
                a.prefixlen.get(),
                a.route_metric.get(),
            ),
            _ => panic!(),
        })
        .collect();
    let expected = ["2001:db8:1::7", "2001:db8:1::ff:fe00:2a"].map(|a| (a.to_owned(), 64, 8));
    assert_eq!(addresses, expected);
    assert_eq!(link.static_address_messages.get(), 2);
}

#[test]
fn dns_and_domains() {
    let m = &mut manager_new(true).unwrap();
    let uplink_network = settings(
        m,
        "[Network]\nDNS=2001:db8::1 192.0.2.1 fe80::1 ::1\nDomains=uplink.test ~route.test\n",
    );
    let uplink = add_link(m, 1, "uplink", uplink_network);
    let mut get = |text: &str, uplink: Option<&Link>| {
        let link = link(m, &format!("IPv6SendRA=yes\n{text}"));
        link.ipv6ll_address.set(v6("fe80::42"));
        let network = link.network().unwrap();
        (
            radv_get_dns(&link, &network, uplink),
            radv_get_domains(&network, uplink),
        )
    };
    assert_eq!(get("", None), (vec![], vec![]));
    assert_eq!(
        get("", Some(&uplink)),
        (vec![v6("2001:db8::1")], vec!["uplink.test".into()])
    );
    let own = "DNS=2001:db8::2\nDomains=own.test\n";
    assert_eq!(
        get(own, Some(&uplink)),
        (vec![v6("2001:db8::2")], vec!["own.test".into()])
    );
    let router = format!("{own}[IPv6SendRA]\nDNS=_link_local 2001:db8::3\nDomains=router.test\n");
    assert_eq!(
        get(&router, Some(&uplink)),
        (
            vec![v6("fe80::42"), v6("2001:db8::3")],
            vec!["router.test".into()]
        )
    );
}

#[test]
fn configure() {
    let m = &mut manager_new(true).unwrap();
    let text = "IPv6SendRA=yes\nConfigureWithoutCarrier=yes\nDNS=2001:db8::1\n[IPv6SendRA]\nHomeAgent=yes\nEmitDomains=no\n[IPv6Prefix]\nPrefix=2001:db8::/64\n\
                [IPv6Prefix]\nPrefix=2001:db8::/63\n[IPv6RoutePrefix]\nRoute=2001:db8::/64\n[IPv6PREF64Prefix]\nPrefix=64:ff9b::/96\n";
    let link = link(m, text);
    assert!(link_radv_enabled(&link));
    assert!(
        !radv_is_ready_to_configure(m, &link),
        "no link-local address"
    );
    link.ipv6ll_address.set(v6("fe80::42"));
    link.activated.set(true);
    assert!(radv_is_ready_to_configure(m, &link));

    link_request_radv(m, &link).unwrap();
    assert_eq!(
        m.request_queue
            .iter()
            .map(|req| req.request_type)
            .collect::<Vec<_>>(),
        [RequestType::Radv]
    );
    radv_configure(m, &link).unwrap();
    assert_eq!(radv_configure(m, &link), Err(Errno::EBUSY));
    // Without a carrier it is not started.
    radv_start(m, &link).unwrap();
    assert!(!link.radv.borrow().as_ref().unwrap().is_running());
    radv_add_prefix(
        m,
        &link,
        v6("2001:db8:1::"),
        64,
        USEC_INFINITY,
        USEC_INFINITY,
    )
    .unwrap();
    radv_add_prefix(
        m,
        &link,
        v6("2001:db8:1::"),
        63,
        USEC_INFINITY,
        USEC_INFINITY,
    )
    .unwrap();

    let same = link.network();
    link_drop_radv_config(m, &link, same.as_ref()).unwrap();
    assert!(link.radv.borrow().is_some());
    link_drop_radv_config(m, &link, None).unwrap();
    assert!(link.radv.borrow().is_none());
}

/// Upstream takes it for a lack of memory that its set has the domain already.
#[test]
fn domains_given_twice_are_errors() {
    let c = |rvalue| ParseContext {
        unit: None,
        filename: "filename",
        line: 1,
        section: Some("IPv6SendRA"),
        section_line: 1,
        lvalue: "Domains",
        ltype: 0,
        rvalue,
    };
    let mut domains = IndexSet::new();
    let mut parse = |rvalue| config_parse_radv_search_domains(&c(rvalue), &mut domains);
    assert_eq!(parse("a.test b.test"), Ok(false));
    assert_eq!(parse("c.test a.test d.test"), Err(Errno::ENOMEM));
    assert_eq!(parse(""), Ok(false));
    assert_eq!(parse("a.test a.test"), Err(Errno::ENOMEM));
}
