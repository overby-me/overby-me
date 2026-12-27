use super::*;
use crate::networkd_dhcp_server::tests::{add_link, settings};
use crate::networkd_manager::manager_new;

fn v6(s: &str) -> Ipv6Addr {
    s.parse().unwrap()
}

#[test]
fn calculate_subnet_prefix() {
    for (prefix, prefixlen, subnet_id, expected) in [
        ("2001:db8::", 64, 0, Ok("2001:db8::")),
        ("2001:db8::", 64, 1, Err(Errno::ERANGE)),
        ("2001:db8:1::", 48, 0xffff, Ok("2001:db8:1:ffff::")),
        ("2001:db8:1::", 48, 0x10000, Err(Errno::ERANGE)),
        ("2001:db8::", 32, 0xffff_ffff, Ok("2001:db8:ffff:ffff::")),
        ("2000::", 16, 0x1234_5678_9abc, Ok("2000:1234:5678:9abc::")),
        ("::", 0, u64::MAX, Ok("ffff:ffff:ffff:ffff::")),
    ] {
        let subnet = dhcp_pd_calculate_subnet_prefix(v6(prefix), prefixlen, subnet_id);
        assert_eq!(
            subnet,
            expected.map(v6),
            "{prefix}/{prefixlen} {subnet_id:#x}"
        );
    }
}

#[test]
fn calculate_pd_prefix() {
    for (ipv4address, masklen, prefix, prefixlen, expected, expected_len) in [
        (
            [10, 100, 100, 1],
            8,
            "2001:db8::",
            32,
            "2001:db8:6464:100::",
            56,
        ),
        (
            [192, 0, 2, 1],
            0,
            "2001:db8::",
            32,
            "2001:db8:c000:201::",
            64,
        ),
        ([10, 0, 0, 1], 32, "2001:db8:1::", 48, "2001:db8:1::", 48),
        (
            [192, 0, 2, 129],
            24,
            "2001:db8:8000::",
            33,
            "2001:db8:c080::",
            41,
        ),
        (
            [255, 255, 255, 255],
            0,
            "2001:db8::",
            96,
            "2001:db8::ffff:ffff",
            128,
        ),
    ] {
        let r = dhcp4_calculate_pd_prefix(ipv4address.into(), masklen, v6(prefix), prefixlen);
        assert_eq!(
            r,
            Ok((v6(expected), expected_len)),
            "{ipv4address:?}/{masklen} {prefix}/{prefixlen}"
        );
    }
    let host = Ipv4Addr::LOCALHOST;
    assert_eq!(
        dhcp4_calculate_pd_prefix(host, 0, Ipv6Addr::UNSPECIFIED, 97),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        dhcp4_calculate_pd_prefix(host, 33, Ipv6Addr::UNSPECIFIED, 32),
        Err(Errno::EINVAL)
    );
}

#[test]
fn parsers() {
    let m = manager_new(true).unwrap();
    for section in ["DHCPPrefixDelegation", "DHCPv6PrefixDelegation"] {
        let subnet_id = |lines: &str| {
            settings(&m, &format!("[{section}]\nSubnetId=2a\n{lines}\n")).dhcp_pd_subnet_id
        };
        assert_eq!(subnet_id(""), Some(0x2a));
        assert_eq!(subnet_id("SubnetId=0x10"), Some(0x10));
        assert_eq!(subnet_id("SubnetId=auto"), None);
        assert_eq!(subnet_id("SubnetId="), None);
        assert_eq!(subnet_id("SubnetId=foo"), Some(0x2a));
        assert_eq!(
            subnet_id("SubnetId=7fffffffffffffff"),
            Some(i64::MAX as u64)
        );
        assert_eq!(subnet_id("SubnetId=8000000000000000"), Some(0x2a));
    }

    let route_type = |s: &str| {
        let text =
            format!("[DHCPv6]\nUnassignedSubnetPolicy=blackhole\nUnassignedSubnetPolicy={s}\n");
        settings(&m, &text).dhcp6_pd_prefix_route_type
    };
    assert_eq!(route_type("none"), RTN_UNSPEC);
    assert_eq!(route_type(""), RTN_UNREACHABLE);
    assert_eq!(route_type("prohibit"), RTN_PROHIBIT);
    assert_eq!(route_type("unicast"), RTN_BLACKHOLE);
    assert_eq!(route_type("foo"), RTN_BLACKHOLE);
}

#[test]
fn uplink() {
    let m = &mut manager_new(true).unwrap();
    let network = settings(m, "[Network]\nDHCPPrefixDelegation=yes\n");
    let uplink = add_link(m, 1, "up", network);
    uplink
        .alternative_names
        .borrow_mut()
        .push("alternative".into());
    // The setting of the interface, and whether it gets its subnets from the other, with and without automatic selection, or
    // from itself.
    for (i, (setting, expected)) in [
        ("yes\n", (false, true, false)),
        ("no\n", (false, false, false)),
        (
            "yes\n[DHCPPrefixDelegation]\nUplinkInterface=up\n",
            (true, true, false),
        ),
        (
            "yes\n[DHCPPrefixDelegation]\nUplinkInterface=alternative\n",
            (true, true, false),
        ),
        (
            "yes\n[DHCPPrefixDelegation]\nUplinkInterface=other\n",
            (false, false, false),
        ),
        (
            "yes\n[DHCPPrefixDelegation]\nUplinkInterface=:self\n",
            (false, false, true),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let network = settings(m, &format!("[Network]\nDHCPPrefixDelegation={setting}"));
        let link = add_link(m, i as i32 + 2, &format!("down{i}"), network);
        let is_uplink = |target, accept_auto| dhcp_pd_is_uplink(m, &link, target, accept_auto);
        assert_eq!(
            (
                is_uplink(&uplink, false),
                is_uplink(&uplink, true),
                is_uplink(&link, false)
            ),
            expected,
            "{setting}"
        );
        // Nobody has a lease.
        assert!(dhcp_pd_find_uplink(m, &link).is_none());
        dhcp_request_prefix_delegation(m, &link).unwrap();
    }
}

#[test]
fn preferred_subnet_prefix() {
    let m = &mut manager_new(true).unwrap();
    m.dhcp_pd_subnet_ids.insert(1);
    let links: Vec<_> = (1..=4)
        .map(|i| {
            let network = settings(m, "[Network]\nDHCPPrefixDelegation=yes\n");
            add_link(m, i, &format!("link{i}"), network)
        })
        .collect();

    let get = |m: &mut Manager, i: usize| {
        dhcp_pd_get_preferred_subnet_prefix(m, &links[i], v6("2001:db8::"), 62)
    };
    assert_eq!(get(m, 0), Ok(v6("2001:db8::")));
    assert_eq!(get(m, 1), Ok(v6("2001:db8:0:2::")));
    assert_eq!(get(m, 0), Ok(v6("2001:db8::")));
    assert_eq!(get(m, 2), Ok(v6("2001:db8:0:3::")));
    assert_eq!(get(m, 3), Err(Errno::ERANGE));

    // What is assigned already is kept, even if another one is free now.
    let address = Address {
        source: Cell::new(NetworkConfigSource::DhcpPd),
        ..Address::new(v6("2001:db8:0:3::1").into(), SUBNET_PREFIXLEN)
    };
    links[2].addresses_set.borrow_mut().insert(Rc::new(address));
    link_remove_dhcp_pd_subnet_prefix(m, &links[2], v6("2001:db8::"));
    assert_eq!(m.links_by_dhcp_pd_subnet_prefix.len(), 3);
    link_remove_dhcp_pd_subnet_prefix(m, &links[0], v6("2001:db8::"));
    assert_eq!(get(m, 2), Ok(v6("2001:db8:0:3::")));
    assert_eq!(get(m, 3), Ok(v6("2001:db8::")));

    let network = settings(
        m,
        "[Network]\nDHCPPrefixDelegation=yes\n[DHCPPrefixDelegation]\nSubnetId=1\n",
    );
    *links[3].network_cell.borrow_mut() = Some(Rc::new(network));
    assert_eq!(get(m, 3), Ok(v6("2001:db8:0:1::")));
}
