use super::*;
use crate::networkd_manager::manager_new;
use crate::test_util::parse_network;

fn parse(rvalues: &[&str]) -> IndexSet<IpAddr> {
    let mut addresses = IndexSet::new();
    for rvalue in rvalues {
        let c = ParseContext {
            unit: None,
            filename: "filename",
            line: 1,
            section: Some("Network"),
            section_line: 1,
            lvalue: "ProxyNeighbor",
            ltype: 0,
            rvalue,
        };
        config_parse_neighbor_proxy_address(&c, &mut addresses).unwrap();
    }
    addresses
}

#[test]
fn addresses() {
    let invalid = [
        "foo",
        "10.0.0.1/24",
        "0.0.0.0",
        "::",
        "224.0.0.1",
        "ff02::1",
        "255.255.255.255",
    ];
    assert!(parse(&invalid).is_empty());
    let valid = parse(&["10.0.0.1", "fd00::1", "10.0.0.1"]);
    assert_eq!(
        valid,
        IndexSet::from(["10.0.0.1", "fd00::1"].map(|a| a.parse().unwrap()))
    );
    assert!(parse(&["10.0.0.1", ""]).is_empty());
}

#[test]
fn sysctl_is_needed_for_ipv6_only() {
    let m = manager_new(true).unwrap();
    let adjust = |addresses: &[&str], ipv6_proxy_ndp| {
        let mut network = parse_network(&m, "");
        network.neighbor_proxy_addresses = parse(addresses);
        network.ipv6_proxy_ndp = ipv6_proxy_ndp;
        network_adjust_neighbor_proxy(&mut network);
        (
            network.neighbor_proxy_addresses.len(),
            network.ipv6_proxy_ndp,
        )
    };
    assert_eq!(adjust(&["10.0.0.1"], None), (1, None));
    if socket_ipv6_is_supported() {
        assert_eq!(adjust(&["10.0.0.1", "fd00::1"], None), (2, Some(true)));
    }
    assert_eq!(
        adjust(&["10.0.0.1", "fd00::1"], Some(false)),
        (1, Some(false))
    );
}
