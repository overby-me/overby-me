//! `src/shared/local-addresses.c`: the addresses of the network interfaces and the gateways. Not `local_outbounds()`, nor
//! what only that needs.

use std::cmp::Ordering;
use std::net::IpAddr;

use sd_basic::{Errno, Result};
use sd_netlink::linux::{IFA_F_DEPRECATED, IFA_F_TENTATIVE, RTN_UNICAST, RTPROT_UNSPEC};
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::{RouteVia, rtattr_iter};
use sd_netlink::{Message, Netlink};

/// `struct rtnexthop`, which attributes follow.
const RTNEXTHOP_SIZE: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalAddress {
    pub ifindex: i32,
    pub scope: u8,
    /// This and the weight are those of routes.
    pub priority: u32,
    pub weight: u32,
    pub address: IpAddr,
}

/// IPv4 before IPv6, then what is lowest first.
fn address_compare(a: &LocalAddress, b: &LocalAddress) -> Ordering {
    let key = |a: &LocalAddress| {
        (
            a.address.is_ipv6(),
            a.scope,
            a.priority,
            a.weight,
            a.ifindex,
            a.address,
        )
    };
    key(a).cmp(&key(b))
}

fn sort_uniq(mut list: Vec<LocalAddress>) -> Vec<LocalAddress> {
    list.sort_by(address_compare);
    list.dedup();
    list
}

fn optional<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::ENODATA) => Ok(None),
        r => r.map(Some),
    }
}

fn is_wanted(family: i32, af: i32) -> bool {
    matches!(family, libc::AF_INET | libc::AF_INET6) && (af == libc::AF_UNSPEC || af == family)
}

/// Those of one interface, or of all if `ifindex` is 0.
pub fn local_addresses(rtnl: &Netlink, ifindex: i32, af: i32) -> Result<Vec<LocalAddress>> {
    let mut req = Message::new_addr(rtnl, RTM_GETADDR, ifindex, af)?;
    req.set_request_dump(true)?;

    let mut list = Vec::new();
    for m in rtnl.call_dump(&mut req, 0)? {
        m.errno()?;
        if m.message_type() != RTM_NEWADDR {
            continue;
        }
        let ifi = m.addr_get_ifindex()?;
        if ifindex > 0 && ifi != ifindex {
            continue;
        }
        let family = m.addr_get_family()?;
        if !is_wanted(family, af)
            || m.read_u32(IFA_FLAGS)? & (IFA_F_DEPRECATED | IFA_F_TENTATIVE) != 0
        {
            continue;
        }
        let scope = m.addr_get_scope()?;
        if ifindex == 0 && matches!(scope, libc::RT_SCOPE_HOST | libc::RT_SCOPE_NOWHERE) {
            continue;
        }
        if let Ok(address) = m
            .read_in_addr(IFA_LOCAL, family)
            .or_else(|_| m.read_in_addr(IFA_ADDRESS, family))
        {
            list.push(LocalAddress {
                ifindex: ifi,
                scope,
                priority: 0,
                weight: 0,
                address,
            });
        }
    }
    Ok(sort_uniq(list))
}

/// The gateway among the attributes of one next hop. One of another family is skipped unless `allow_via`.
fn parse_nexthop_one(allow_via: bool, family: i32, attributes: &[u8]) -> Result<Option<IpAddr>> {
    let mut has_gw = false;
    let mut gateway = None;
    for (attr_type, data) in rtattr_iter(attributes) {
        if !matches!(attr_type, RTA_GATEWAY | RTA_VIA) {
            continue;
        }
        if std::mem::replace(&mut has_gw, true) {
            return Err(Errno::EBADMSG);
        }
        if attr_type == RTA_GATEWAY {
            gateway = Some(match family {
                libc::AF_INET => <[u8; 4]>::try_from(data).map(IpAddr::from),
                _ => <[u8; 16]>::try_from(data).map(IpAddr::from),
            });
        } else if allow_via {
            // Only IPv4 routes have such gateways, and these are IPv6.
            let via = <[u8; RouteVia::SIZE]>::try_from(data)
                .ok()
                .ok_or(Errno::EBADMSG)
                .and_then(RouteVia::from_bytes);
            match via {
                Ok(RouteVia(a)) if family == libc::AF_INET && a.is_ipv6() => gateway = Some(Ok(a)),
                _ => return Err(Errno::EBADMSG),
            }
        }
    }
    gateway.transpose().ok().ok_or(Errno::EBADMSG)
}

fn parse_nexthops(
    list: &mut Vec<LocalAddress>,
    ifindex: i32,
    allow_via: bool,
    family: i32,
    priority: u32,
    mut nexthops: &[u8],
) -> Result {
    if nexthops.len() < RTNEXTHOP_SIZE {
        return Err(Errno::EBADMSG);
    }
    while let Some(([l0, l1, _, hops, i0, i1, i2, i3], _)) =
        nexthops.split_first_chunk::<RTNEXTHOP_SIZE>()
    {
        let len = usize::from(u16::from_ne_bytes([*l0, *l1]));
        let attributes = nexthops.get(RTNEXTHOP_SIZE..len).ok_or(Errno::EBADMSG)?;
        let next = nexthops
            .get(len.next_multiple_of(4)..)
            .ok_or(Errno::EBADMSG)?;
        let ifi = i32::from_ne_bytes([*i0, *i1, *i2, *i3]);
        if (ifindex <= 0 || ifi == ifindex)
            && let Some(address) = parse_nexthop_one(allow_via, family, attributes)?
        {
            list.push(LocalAddress {
                ifindex: ifi,
                scope: 0,
                priority,
                weight: (*hops).into(),
                address,
            });
        }
        nexthops = next;
    }
    Ok(())
}

/// Those of the default routes of one interface, or of all if `ifindex` is 0. IPv6 gateways of IPv4 routes are part of
/// the result only for `AF_UNSPEC`.
pub fn local_gateways(rtnl: &Netlink, ifindex: i32, af: i32) -> Result<Vec<LocalAddress>> {
    let allow_via = af == libc::AF_UNSPEC;

    let mut req = Message::new_route(rtnl, RTM_GETROUTE, af, RTPROT_UNSPEC)?;
    req.route_set_type(RTN_UNICAST)?;
    req.route_set_table(libc::RT_TABLE_MAIN)?;
    req.set_request_dump(true)?;

    let mut list = Vec::new();
    for m in rtnl.call_dump(&mut req, 0)? {
        m.errno()?;
        if m.message_type() != RTM_NEWROUTE {
            continue;
        }
        if m.route_get_dst_prefixlen()? != 0
            || m.route_get_src_prefixlen()? != 0
            || m.route_get_table()? != libc::RT_TABLE_MAIN
        {
            continue;
        }
        let priority = optional(m.read_u32(RTA_PRIORITY))?.unwrap_or(0);
        let family = m.route_get_family()?;
        if !is_wanted(family, af) {
            continue;
        }

        if let Some(ifi) = optional(m.read_u32(RTA_OIF))? {
            let ifi = i32::try_from(ifi)
                .ok()
                .filter(|i| *i > 0)
                .ok_or(Errno::EINVAL)?;
            if ifindex > 0 && ifi != ifindex {
                continue;
            }
            let mut gateway = optional(m.read_in_addr(RTA_GATEWAY, family))?;
            if gateway.is_none() && allow_via && family == libc::AF_INET {
                gateway = match optional(m.read(RTA_VIA))?.map(RouteVia::from_bytes) {
                    None => None,
                    Some(Ok(RouteVia(a))) if a.is_ipv6() => Some(a),
                    Some(_) => return Err(Errno::EBADMSG),
                };
            }
            if let Some(address) = gateway {
                list.push(LocalAddress {
                    ifindex: ifi,
                    scope: 0,
                    priority,
                    weight: 0,
                    address,
                });
            }
            // Then there is no RTA_MULTIPATH.
            continue;
        }

        if let Some(nexthops) = optional(m.read_data(RTA_MULTIPATH))? {
            parse_nexthops(&mut list, ifindex, allow_via, family, priority, nexthops)?;
        }
    }
    Ok(sort_uniq(list))
}

#[cfg(test)]
#[path = "tests/local_addresses.rs"]
mod tests;
