//! `src/shared/local-addresses.c`: the addresses of this host, its gateways, and the addresses it uses towards them.

use std::cmp::Ordering;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::os::fd::{AsFd, AsRawFd};

use nix::sys::socket::{
    AddressFamily, SockFlag, SockType, SockaddrStorage, connect, getsockname, socket,
};
use sd_basic::socket_util::{socket_bind_to_ifindex, socket_set_unicast_if};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_netlink::linux::{IFA_F_DEPRECATED, IFA_F_TENTATIVE, RTN_UNICAST, RTPROT_UNSPEC};
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::{RouteVia, rtattr_iter};
use sd_netlink::{Message, Netlink};

/// `struct rtnexthop`, which attributes follow.
const RTNEXTHOP_SIZE: usize = 8;

/// `struct local_address`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalAddress {
    pub ifindex: i32,
    pub scope: u8,
    /// This and the weight are those of routes.
    pub priority: u32,
    pub weight: u32,
    pub address: IpAddr,
    /// The source address that the route asks for.
    pub prefsrc: Option<IpAddr>,
}

impl LocalAddress {
    pub fn family(&self) -> i32 {
        match self.address {
            IpAddr::V4(_) => libc::AF_INET,
            IpAddr::V6(_) => libc::AF_INET6,
        }
    }
}

/// IPv4 before IPv6, then what is lowest first. The preferred source does not count.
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

pub fn has_local_address(addresses: &[LocalAddress], needle: &LocalAddress) -> bool {
    addresses.iter().any(|a| address_compare(a, needle).is_eq())
}

fn sort_uniq(mut list: Vec<LocalAddress>) -> Vec<LocalAddress> {
    list.sort_by(address_compare);
    list.dedup_by(|a, b| address_compare(a, b).is_eq());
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

/// `context` or a connection of our own.
fn rtnl_ref<'a>(context: Option<&'a Netlink>, own: &'a mut Option<Netlink>) -> Result<&'a Netlink> {
    Ok(match context {
        Some(rtnl) => rtnl,
        None => own.insert(Netlink::open()?),
    })
}

/// Those of one interface, or of all if `ifindex` is 0. Then those that are only for the host itself are left out.
pub fn local_addresses(
    context: Option<&Netlink>,
    ifindex: i32,
    af: i32,
) -> Result<Vec<LocalAddress>> {
    let mut own = None;
    let rtnl = rtnl_ref(context, &mut own)?;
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
                prefsrc: None,
            });
        }
    }
    Ok(sort_uniq(list))
}

/// The gateway among the attributes of one next hop, and whether it is one of the family of the route. One of another
/// family is skipped unless `allow_via`.
fn parse_nexthop_one(
    allow_via: bool,
    family: i32,
    attributes: &[u8],
) -> Result<Option<(IpAddr, bool)>> {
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
            let address = match family {
                libc::AF_INET => <[u8; 4]>::try_from(data).map(IpAddr::from),
                _ => <[u8; 16]>::try_from(data).map(IpAddr::from),
            };
            gateway = Some((address.map_err(|_e| Errno::EBADMSG)?, true));
        } else if allow_via {
            // Only IPv4 routes have such gateways, and these are IPv6.
            let via = <[u8; RouteVia::SIZE]>::try_from(data)
                .map_err(|_e| Errno::EBADMSG)
                .and_then(RouteVia::from_bytes);
            match via {
                Ok(RouteVia(a)) if family == libc::AF_INET && a.is_ipv6() => {
                    gateway = Some((a, false));
                }
                _ => return Err(Errno::EBADMSG),
            }
        }
    }
    Ok(gateway)
}

fn parse_nexthops(
    list: &mut Vec<LocalAddress>,
    ifindex: i32,
    allow_via: bool,
    family: i32,
    priority: u32,
    prefsrc: Option<IpAddr>,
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
            && let Some((address, same_family)) = parse_nexthop_one(allow_via, family, attributes)?
        {
            list.push(LocalAddress {
                ifindex: ifi,
                scope: 0,
                priority,
                weight: (*hops).into(),
                address,
                prefsrc: prefsrc.filter(|_| same_family),
            });
        }
        nexthops = next;
    }
    Ok(())
}

/// Those of the default routes of one interface, or of all if `ifindex` is 0. IPv6 gateways of IPv4 routes are part of
/// the result only for `AF_UNSPEC`.
pub fn local_gateways(
    context: Option<&Netlink>,
    ifindex: i32,
    af: i32,
) -> Result<Vec<LocalAddress>> {
    let allow_via = af == libc::AF_UNSPEC;

    let mut own = None;
    let rtnl = rtnl_ref(context, &mut own)?;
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
        let prefsrc = optional(m.read_in_addr(RTA_PREFSRC, family))?;

        if let Some(ifi) = optional(m.read_u32(RTA_OIF))? {
            let ifi = i32::try_from(ifi)
                .ok()
                .filter(|i| *i > 0)
                .ok_or(Errno::EINVAL)?;
            if ifindex > 0 && ifi != ifindex {
                continue;
            }
            let mut gateway = optional(m.read_in_addr(RTA_GATEWAY, family))?.map(|a| (a, prefsrc));
            if gateway.is_none() && allow_via && family == libc::AF_INET {
                gateway = match optional(m.read(RTA_VIA))?.map(RouteVia::from_bytes) {
                    None => None,
                    Some(Ok(RouteVia(a))) if a.is_ipv6() => Some((a, None)),
                    Some(_) => return Err(Errno::EBADMSG),
                };
            }
            if let Some((address, prefsrc)) = gateway {
                list.push(LocalAddress {
                    ifindex: ifi,
                    scope: 0,
                    priority,
                    weight: 0,
                    address,
                    prefsrc,
                });
            }
            // Then there is no RTA_MULTIPATH.
            continue;
        }

        if let Some(nexthops) = optional(m.read_data(RTA_MULTIPATH))? {
            parse_nexthops(
                &mut list, ifindex, allow_via, family, priority, prefsrc, nexthops,
            )?;
        }
    }
    Ok(sort_uniq(list))
}

/// The preferred source of a route, if it is an address of the same interface, as with SO_BINDTOINDEX. EHOSTUNREACH if
/// it is not.
fn local_outbound_by_prefsrc(
    gateway: &LocalAddress,
    addresses: &[LocalAddress],
) -> Result<Option<IpAddr>> {
    let Some(prefsrc) = gateway.prefsrc.filter(|a| !a.is_unspecified()) else {
        return Ok(None);
    };
    if addresses
        .iter()
        .any(|a| a.ifindex == gateway.ifindex && a.address == prefsrc)
    {
        Ok(Some(prefsrc))
    } else {
        Err(Errno::EHOSTUNREACH)
    }
}

/// The address the kernel chooses for a socket that is connected to the gateway. None if it did not choose.
fn local_outbound_by_routing(gateway: &LocalAddress) -> Result<Option<IpAddr>> {
    let family = gateway.family();
    let fd = socket(
        if family == libc::AF_INET {
            AddressFamily::Inet
        } else {
            AddressFamily::Inet6
        },
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;

    // The port does not matter, nothing is sent.
    let sa = match gateway.address {
        IpAddr::V4(a) => SocketAddr::from((a, 53)),
        IpAddr::V6(a) => SocketAddrV6::new(a, 53, 0, gateway.ifindex as u32).into(),
    };

    // This has no influence on the routing decision for UDP in current kernels, though it should.
    if let Err(e) = socket_set_unicast_if(fd.as_fd(), family, gateway.ifindex) {
        log_debug_errno!(
            e,
            "Failed to set unicast interface index {}, ignoring",
            gateway.ifindex
        );
    }
    // This has, but needs privileges before Linux 5.7.
    if let Err(e) = socket_bind_to_ifindex(fd.as_fd(), gateway.ifindex) {
        log_debug_errno!(
            e,
            "Failed to bind socket to interface {}, ignoring",
            gateway.ifindex
        );
    }
    // Even if this fails the socket can be bound already, which the address tells.
    if let Err(e) = connect(fd.as_raw_fd(), &SockaddrStorage::from(sa)) {
        log_debug_errno!(
            e,
            "Failed to connect SOCK_DGRAM socket to gateway, ignoring"
        );
    }

    let sa: SockaddrStorage = getsockname(fd.as_raw_fd())?;
    let address = match (sa.as_sockaddr_in(), sa.as_sockaddr_in6()) {
        (Some(sin), _) => IpAddr::from(sin.ip()),
        (_, Some(sin6)) => IpAddr::from(sin6.ip()),
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    Ok(Some(address).filter(|a| !a.is_unspecified()))
}

/// The addresses that this host most likely uses to talk to those behind the default routes. Network address translation
/// is not taken into account.
pub fn local_outbounds(
    context: Option<&Netlink>,
    ifindex: i32,
    af: i32,
) -> Result<Vec<LocalAddress>> {
    let gateways = local_gateways(context, ifindex, af)?;
    if gateways.is_empty() {
        return Ok(Vec::new());
    }
    let addresses = local_addresses(context, ifindex, af)?;

    let mut list = Vec::new();
    for gateway in &gateways {
        let address = match local_outbound_by_prefsrc(gateway, &addresses) {
            Ok(Some(a)) => Some(a),
            Ok(None) => local_outbound_by_routing(gateway)?,
            Err(_) => None,
        };
        if let Some(address) = address {
            list.push(LocalAddress {
                ifindex: gateway.ifindex,
                scope: 0,
                priority: 0,
                weight: 0,
                address,
                prefsrc: None,
            });
        }
    }
    Ok(sort_uniq(list))
}

#[cfg(test)]
#[path = "tests/local_addresses.rs"]
mod tests;
