use std::net::IpAddr;

use sd_netlink::linux::{IFA_F_NODAD, RTPROT_STATIC};
use sd_netlink::testing::may_change_kernel;

use super::*;

const IPV4: i32 = libc::AF_INET;
const IPV6: i32 = libc::AF_INET6;
const ANY: i32 = libc::AF_UNSPEC;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn local(ifindex: i32, scope: u8, priority: u32, weight: u32, address: &str) -> LocalAddress {
    LocalAddress {
        ifindex,
        scope,
        priority,
        weight,
        address: ip(address),
    }
}

#[test]
fn order() {
    let sorted = [
        local(3, 0, 0, 0, "10.0.0.1"),
        local(3, 0, 0, 0, "10.0.0.2"),
        local(9, 0, 0, 0, "10.0.0.1"),
        local(1, 0, 0, 5, "10.0.0.1"),
        local(1, 0, 7, 0, "10.0.0.1"),
        local(1, 200, 0, 0, "10.0.0.1"),
        local(1, 0, 0, 0, "::1"),
    ];
    let mut shuffled = sorted.to_vec();
    shuffled.reverse();
    shuffled.push(sorted[2]);
    assert_eq!(sort_uniq(shuffled), sorted);
}

/// A `struct rtnexthop` with attributes.
fn nexthop(ifindex: i32, hops: u8, attributes: &[(u16, &[u8])]) -> Vec<u8> {
    let mut b = vec![0, 0, 0, hops];
    b.extend(ifindex.to_ne_bytes());
    for (attr_type, data) in attributes {
        b.extend((4 + data.len() as u16).to_ne_bytes());
        b.extend(attr_type.to_ne_bytes());
        b.extend(*data);
        b.resize(b.len().next_multiple_of(4), 0);
    }
    let len = b.len() as u16;
    b[..2].copy_from_slice(&len.to_ne_bytes());
    b
}

fn parse(ifindex: i32, allow_via: bool, family: i32, nexthops: &[u8]) -> Result<Vec<LocalAddress>> {
    let mut list = Vec::new();
    parse_nexthops(&mut list, ifindex, allow_via, family, 7, nexthops)?;
    Ok(list)
}

#[test]
fn nexthops() {
    let via = RouteVia(ip("2001:db8::1")).to_bytes();
    let both = [
        nexthop(2, 4, &[(RTA_GATEWAY, &[10, 0, 0, 1])]),
        nexthop(3, 0, &[(RTA_VIA, &via)]),
    ]
    .concat();
    let (first, second) = (
        local(2, 0, 7, 4, "10.0.0.1"),
        local(3, 0, 7, 0, "2001:db8::1"),
    );

    assert_eq!(parse(0, true, IPV4, &both), Ok(vec![first, second]));
    assert_eq!(parse(0, false, IPV4, &both), Ok(vec![first]));
    assert_eq!(parse(3, true, IPV4, &both), Ok(vec![second]));
    assert_eq!(parse(9, true, IPV4, &both), Ok(vec![]));
    assert_eq!(parse(0, true, IPV4, &nexthop(2, 0, &[])), Ok(vec![]));

    // The gateway has to fit the family, and there may only be one.
    let bad = Err(Errno::EBADMSG);
    assert_eq!(parse(0, true, IPV6, &both), bad);
    let gateway: (u16, &[u8]) = (RTA_GATEWAY, &[10, 0, 0, 1]);
    assert_eq!(
        parse(0, true, IPV4, &nexthop(2, 0, &[gateway, gateway])),
        bad
    );
    assert_eq!(
        parse(0, true, IPV4, &nexthop(2, 0, &[gateway, (RTA_VIA, &via)])),
        bad
    );
    let via4 = RouteVia(ip("10.0.0.1")).to_bytes();
    assert_eq!(
        parse(0, true, IPV4, &nexthop(2, 0, &[(RTA_VIA, &via4)])),
        bad
    );
}

#[test]
fn damaged_nexthops() {
    let good = nexthop(2, 4, &[(RTA_GATEWAY, &[10, 0, 0, 1])]);
    for end in 0..good.len() {
        assert_eq!(parse(0, true, IPV4, &good[..end]), Err(Errno::EBADMSG));
    }
    for at in 0..good.len() {
        for value in [0, 1, 7, 0xff] {
            let mut damaged = good.clone();
            damaged[at] = value;
            let _ = parse(0, true, IPV4, &damaged);
        }
    }
}

/// `TEST(local_addresses)`: whatever this machine has.
#[test]
fn enumeration_works() {
    let rtnl = Netlink::open().unwrap();
    for ifindex in [0, 1] {
        for af in [ANY, IPV4, IPV6] {
            local_addresses(&rtnl, ifindex, af).unwrap();
            local_gateways(&rtnl, ifindex, af).unwrap();
        }
    }
}

struct Route<'a> {
    family: i32,
    attr_type: u16,
    gateway: &'a [u8],
}

/// `TEST(local_addresses_with_dummy)`, without what is about `local_outbounds()`.
#[test]
fn local_addresses_with_dummy() {
    if !may_change_kernel() {
        return;
    }
    const NAME: &str = "test-local-addr";
    let rtnl = Netlink::open().unwrap();

    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, 0).unwrap();
    message.append_string(IFLA_IFNAME, NAME).unwrap();
    message.open_container(IFLA_LINKINFO).unwrap();
    message.append_string(IFLA_INFO_KIND, "dummy").unwrap();
    message.close_container().unwrap();
    rtnl.call(&mut message, 0).unwrap();

    let mut message = Message::new_link(&rtnl, RTM_GETLINK, 0).unwrap();
    message.append_string(IFLA_IFNAME, NAME).unwrap();
    let ifindex = rtnl
        .call(&mut message, 0)
        .unwrap()
        .unwrap()
        .link_get_ifindex()
        .unwrap();

    // It may be off by default.
    std::fs::write(format!("/proc/sys/net/ipv6/conf/{NAME}/disable_ipv6"), "0").unwrap();
    let mut message = Message::new_link(&rtnl, RTM_SETLINK, ifindex).unwrap();
    message
        .link_set_flags(libc::IFF_UP as u32, libc::IFF_UP as u32)
        .unwrap();
    rtnl.call(&mut message, 0).unwrap();

    for (family, prefixlen, address) in [
        (IPV4, 16, "10.123.123.123"),
        (IPV6, 64, "2001:db8:0:123::123"),
        (IPV6, 64, "2001:db8:1:123::123"),
    ] {
        let mut message = Message::new_addr_update(&rtnl, ifindex, family).unwrap();
        message.addr_set_scope(libc::RT_SCOPE_UNIVERSE).unwrap();
        message.addr_set_prefixlen(prefixlen).unwrap();
        message.append_in_addr(IFA_LOCAL, ip(address)).unwrap();
        if family == IPV6 {
            message.append_u32(IFA_FLAGS, IFA_F_NODAD).unwrap();
        }
        rtnl.call(&mut message, 0).unwrap();
    }

    let via = RouteVia(ip("2001:db8:0:123::1")).to_bytes();
    let IpAddr::V6(gateway6) = ip("2001:db8:1:123::1") else {
        unreachable!()
    };
    for route in [
        Route {
            family: IPV4,
            attr_type: RTA_GATEWAY,
            gateway: &[10, 123, 0, 1],
        },
        Route {
            family: IPV4,
            attr_type: RTA_VIA,
            gateway: &via,
        },
        Route {
            family: IPV6,
            attr_type: RTA_GATEWAY,
            gateway: &gateway6.octets(),
        },
    ] {
        let mut message =
            Message::new_route(&rtnl, RTM_NEWROUTE, route.family, RTPROT_STATIC).unwrap();
        message.route_set_type(RTN_UNICAST).unwrap();
        message.append_u32(RTA_PRIORITY, 1234).unwrap();
        message
            .append_u32(RTA_TABLE, libc::RT_TABLE_MAIN.into())
            .unwrap();
        message.append_data(route.attr_type, route.gateway).unwrap();
        message.append_u32(RTA_OIF, ifindex as u32).unwrap();
        rtnl.call(&mut message, 0).unwrap();
    }

    for request in [0, ifindex] {
        for family in [ANY, IPV4, IPV6] {
            let addresses = local_addresses(&rtnl, request, family).unwrap();
            let has = |a: &str| addresses.contains(&local(ifindex, 0, 0, 0, a));
            assert_eq!(has("10.123.123.123"), family != IPV6);
            assert_eq!(has("2001:db8:0:123::123"), family != IPV4);
            assert_eq!(has("2001:db8:1:123::123"), family != IPV4);

            let gateways = local_gateways(&rtnl, request, family).unwrap();
            let has = |a: &str| gateways.contains(&local(ifindex, 0, 1234, 0, a));
            assert_eq!(has("10.123.0.1"), family != IPV6);
            assert_eq!(has("2001:db8:0:123::1"), family == ANY);
            assert_eq!(has("2001:db8:1:123::1"), family != IPV4);
        }
    }

    let mut message = Message::new_link(&rtnl, RTM_DELLINK, ifindex).unwrap();
    rtnl.call(&mut message, 0).unwrap();
}
