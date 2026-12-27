//! What test-networkd-conf.c has about `MultiPathRoute=`.

use std::hash::BuildHasher;

use super::*;

fn parse_mpr(rvalue: &str, nexthops: &mut IndexSet<RouteNextHop>) -> bool {
    let c = ParseContext {
        unit: Some("network"),
        filename: "filename",
        line: 1,
        section: Some("section"),
        section_line: 1,
        lvalue: "MultiPathRoute",
        ltype: 0,
        rvalue,
    };
    config_parse_multipath_route(&c, nexthops).unwrap()
}

fn parsed(rvalues: &[&str]) -> IndexSet<RouteNextHop> {
    let mut nexthops = IndexSet::new();
    for rvalue in rvalues {
        assert!(parse_mpr(rvalue, &mut nexthops), "{rvalue}");
    }
    nexthops
}

#[test]
fn config_parse_multipath_route_accepts() {
    let expect = |rvalue: &str, gw: Option<&str>, ifname: Option<&str>, ifindex, weight| {
        let nexthops = parsed(&[rvalue]);
        assert_eq!(nexthops.len(), 1);
        let gw = gw.map(|gw| gw.parse::<IpAddr>().unwrap());
        let nh = &nexthops[0];
        assert_eq!(
            (nh.family, nh.gateway()),
            (gw.map_or(AF_UNSPEC, in_addr_family), gw),
            "{rvalue}"
        );
        assert_eq!(
            (nh.ifname.as_deref(), nh.ifindex, nh.weight.get()),
            (ifname, ifindex, weight),
            "{rvalue}"
        );
    };

    // Device only routes
    expect("@wg0", None, Some("wg0"), 0, 0);
    expect("@wg0 10", None, Some("wg0"), 0, 9);
    expect("@eth0 255", None, Some("eth0"), 0, 254);
    expect("@1 15", None, None, 1, 14);

    // Gateway with device
    expect("10.0.0.1@eth0", Some("10.0.0.1"), Some("eth0"), 0, 0);
    expect("10.0.0.1@eth0 20", Some("10.0.0.1"), Some("eth0"), 0, 19);
    expect(
        "2001:db8::1@wg0 15",
        Some("2001:db8::1"),
        Some("wg0"),
        0,
        14,
    );

    // Gateway without device
    expect("192.168.1.1", Some("192.168.1.1"), None, 0, 0);
    expect("192.168.1.1 100", Some("192.168.1.1"), None, 0, 99);
    expect("fe80::1", Some("fe80::1"), None, 0, 0);

    // Interface index instead of name
    expect("10.0.0.1@5", Some("10.0.0.1"), None, 5, 0);
    expect("@10", None, None, 10, 0);
    expect("@10 50", None, None, 10, 49);
}

#[test]
fn config_parse_multipath_route_collects() {
    // Empty value clears nexthops
    let mut nexthops = parsed(&["@wg0 15"]);
    assert_eq!(nexthops.len(), 1);
    assert!(parse_mpr("", &mut nexthops));
    assert!(nexthops.is_empty());

    // Make sure device-only/AF_UNSPEC routes do not collapse into a single entry.
    let steps: [(&[&str], usize); 9] = [
        (&["@wg0 15"], 1),
        (&["@wg1 15"], 2),
        // Same interface, different weights
        (&["@eth0 10", "@eth0 20"], 4),
        // Interface name vs interface index
        (&["@5 15"], 5),
        // Mixing device-only and gateway routes
        (&["10.0.0.1@eth0 20", "192.168.1.1 30"], 7),
        // Large interface index
        (&["@999999 10"], 8),
        // IPv4 and IPv6 mixing
        (&["2001:db8::1@eth0 20"], 9),
        // Default weight handling
        (&["@wg2", "@wg3"], 11),
        (&[], 11),
    ];
    for (rvalues, size) in steps {
        assert!(
            rvalues
                .iter()
                .all(|rvalue| parse_mpr(rvalue, &mut nexthops))
        );
        assert_eq!(nexthops.len(), size, "{rvalues:?}");
    }

    // Insertion order does not affect deduplication
    assert_eq!(
        parsed(&["@wg0 10", "@wg1 20"]),
        parsed(&["@wg1 20", "@wg0 10"])
    );

    // Exact duplicates are rejected, and the default weight is 1.
    for (first, second) in [
        ("@wg0 15", "@wg0 15"),
        ("@eth0", "@eth0 1"),
        ("@wg0 1", "@wg0"),
    ] {
        let mut nexthops = parsed(&[first]);
        assert!(!parse_mpr(second, &mut nexthops));
        assert_eq!(nexthops.len(), 1);
    }

    // Device-only vs gateway with device are semantically distinct, both accepted
    assert_eq!(parsed(&["@eth0 10", "10.0.0.1@eth0 10"]).len(), 2);
}

#[test]
fn config_parse_multipath_route_refuses() {
    for rvalue in [
        "999.999.999.999",
        "not-an-ip",
        "10",
        "@wg0 0",
        "@wg0 257",
        "@wg0 -1",
        "@wg0 abc",
        "@",
        "10.0.0.1@a/b",
    ] {
        let mut nexthops = IndexSet::new();
        assert!(!parse_mpr(rvalue, &mut nexthops), "{rvalue}");
        assert!(nexthops.is_empty());
    }
}

#[test]
fn route_nexthops_compare() {
    let route = |rvalues: &[&str]| Route {
        family: AF_INET,
        nexthops: parsed(rvalues),
        ..Route::default()
    };
    let a = route(&["10.0.0.1@1 10", "10.0.0.2@2 20"]);

    assert!(route_nexthops_equal(
        &a,
        &route(&["10.0.0.1@1 10", "10.0.0.2@2 20"])
    ));
    assert!(!route_nexthops_equal(
        &a,
        &route(&["10.0.0.1@1 10", "10.0.0.3@2 20"])
    ));
    assert!(!route_nexthops_equal(
        &a,
        &route(&["10.0.0.1@1 10", "10.0.0.2@2 30"])
    ));

    let mut b = route(&["10.0.0.2@2 20", "10.0.0.1@1 10"]);
    assert!(route_nexthops_equal(&a, &b));
    let routes = IndexSet::from([a]);
    assert_eq!(
        routes.hasher().hash_one(&routes[0]),
        routes.hasher().hash_one(&b)
    );
    assert!(routes.contains(&b));

    assert!(parse_mpr("10.0.0.3@3 30", &mut b.nexthops));
    assert!(!route_nexthops_equal(&routes[0], &b));
}

#[test]
fn to_string() {
    let text = |route: Route| route_nexthops_to_string(&route);
    let nexthops = parsed(&["10.0.0.1@1 10", "@wg0", "fe80::1 2"]);
    assert_eq!(
        text(Route {
            nexthops,
            ..Route::default()
        }),
        "gw: 10.0.0.1@1:10,@wg0:1,fe80::1:2"
    );
    assert_eq!(
        text(Route {
            nexthop: parsed(&["10.0.0.1@1 10"])[0].clone(),
            ..Route::default()
        }),
        "gw: 10.0.0.1:10"
    );
    assert_eq!(
        text(Route {
            nexthop_id: 5,
            ..Route::default()
        }),
        "nexthop: 5"
    );
    assert_eq!(text(Route::default()), "gw: n/a");
}
