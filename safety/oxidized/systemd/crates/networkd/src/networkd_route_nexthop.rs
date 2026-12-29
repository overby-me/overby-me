//! `networkd-route-nexthop.c`: where a route leads, one or several gateways or interfaces, or the ID of a nexthop.

use std::hash::{DefaultHasher, Hash, Hasher};

use sd_basic::conf_log_errno_field;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::{
    in_addr_family, in_addr_from_string_auto, in_addr_is_null, in_addr_to_string,
};
use sd_basic::parse_util::{parse_ifindex, safe_atou};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_netlink::linux::{RTN_BLACKHOLE, RTNH_F_ONLINK};
use sd_netlink::netlink_types_rtnl::{RTA_GATEWAY, RTA_MULTIPATH, RTA_NH_ID, RTA_OIF, RTA_VIA};
use sd_netlink::netlink_util::{RouteVia, rtattr_append_attribute, rtattr_iter};

use crate::forward::AddressFamily;
use crate::networkd_link::{
    link_get_by_index, link_get_by_name, link_has_carrier, link_is_ready_to_configure,
};
use crate::networkd_nexthop::{nexthop_get_by_id, nexthop_is_ready};
use crate::networkd_route::Route;
use crate::networkd_route_util::{gateway_is_ready, route_is_reject};
use crate::prelude::*;

/// As members of a set, these differ also by their weight.
#[derive(Clone, Debug, Default)]
pub struct RouteNextHop {
    /// Of the gateway, which an IPv4 route can have of IPv6.
    pub family: i32,
    pub gw: Option<IpAddr>,
    /// One less than what ip(8) and files have. Only that of [`Route::nexthop`] ever changes.
    pub weight: Cell<u32>,
    pub ifindex: i32,
    /// Only in .network files, if there is no index.
    pub ifname: Option<String>,
}

impl RouteNextHop {
    /// Unless it is null.
    pub fn gateway(&self) -> Option<IpAddr> {
        self.gw.filter(|gw| !in_addr_is_null(*gw))
    }

    /// What two of them are compared by, apart from the weight.
    fn key(&self) -> (i32, Option<IpAddr>, i32, Option<&str>) {
        let ifname = if self.ifindex == 0 {
            self.ifname.as_deref()
        } else {
            None
        };
        (self.family, self.gateway(), self.ifindex, ifname)
    }
}

/// `route_nexthop_compare_func()`
impl PartialEq for RouteNextHop {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key() && self.weight == other.weight
    }
}

impl Eq for RouteNextHop {}

impl Hash for RouteNextHop {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
        self.weight.get().hash(state);
    }
}

pub fn route_detach_from_nexthop(m: &Manager, route: &Route) {
    if let Some(nh) = nexthop_get_by_id(m, route.nexthop_id) {
        nh.routes.borrow_mut().swap_remove(route);
    }
}

pub fn route_attach_to_nexthop(m: &Manager, route: &Rc<Route>) {
    if route.nexthop_id == 0 {
        return;
    }
    let Some(nh) = nexthop_get_by_id(m, route.nexthop_id) else {
        if m.manage_foreign_nexthops {
            log_debug!(
                "Route has unknown nexthop ID ({}), ignoring.",
                route.nexthop_id
            );
        }
        return;
    };
    if !nh.routes.borrow_mut().insert(Rc::clone(route)) {
        log_debug!("Duplicated route assigned to nexthop, ignoring.");
    }
}

fn route_n_nexthops(route: &Route) -> usize {
    if route.nexthop_id != 0 || route_is_reject(route) {
        0
    } else {
        route.nexthops.len().max(1)
    }
}

pub fn route_nexthops_hash<H: Hasher>(route: &Route, state: &mut H) {
    let n = route_n_nexthops(route);
    n.hash(state);
    match n {
        0 => route.nexthop_id.hash(state),
        1 => route.nexthop.key().hash(state),
        // Their order does not matter.
        _ => {
            let hash = |nh: &RouteNextHop| {
                let mut state = DefaultHasher::new();
                nh.hash(&mut state);
                state.finish()
            };
            route
                .nexthops
                .iter()
                .fold(0, |x, nh| x ^ hash(nh))
                .hash(state);
        }
    }
}

/// `route_nexthops_compare_func()`
pub fn route_nexthops_equal(a: &Route, b: &Route) -> bool {
    let n = route_n_nexthops(a);
    n == route_n_nexthops(b)
        && match n {
            0 => a.nexthop_id == b.nexthop_id,
            1 => a.nexthop.key() == b.nexthop.key(),
            _ => a.nexthops == b.nexthops,
        }
}

fn route_nexthop_copy(src: &RouteNextHop) -> RouteNextHop {
    let ifname = if src.ifindex > 0 {
        None
    } else {
        src.ifname.clone()
    };
    RouteNextHop {
        ifname,
        weight: src.weight.clone(),
        ..*src
    }
}

/// With only one of them if that is given.
pub fn route_nexthops_copy(src: &Route, nh: Option<&RouteNextHop>, dest: &mut Route) {
    if src.nexthop_id != 0 || route_is_reject(src) {
        return;
    }
    if let Some(nh) = nh {
        dest.nexthop = route_nexthop_copy(nh);
    } else if src.nexthops.is_empty() {
        dest.nexthop = route_nexthop_copy(&src.nexthop);
    } else {
        dest.nexthops = src.nexthops.iter().map(route_nexthop_copy).collect();
    }
}

fn multipath_routes_needs_adjust(route: &Route) -> bool {
    !route.nexthops.is_empty() && route.nexthop.ifindex == 0
}

pub fn route_nexthops_needs_adjust(route: &Route) -> bool {
    if route.nexthop_id != 0 {
        // At this stage, the nexthop may not be configured, or may be under reconfiguring. Hence, we cannot know if the nexthop is
        // blackhole or not.
        route.route_type != RTN_BLACKHOLE
    } else if route_is_reject(route) {
        false
    } else if route.nexthops.is_empty() {
        route.nexthop.ifindex == 0
    } else {
        multipath_routes_needs_adjust(route)
    }
}

/// `link` is the interface that requests the route. Returns whether something changed.
fn route_nexthop_set_ifindex(m: &Manager, nh: &mut RouteNextHop, link: &Link) -> bool {
    if nh.ifindex > 0 {
        nh.ifname = None;
        return false;
    }
    nh.ifindex = match &nh.ifname {
        Some(ifname) => match link_get_by_name(m, ifname) {
            Ok(link) => link.ifindex,
            Err(_) => return false,
        },
        None => link.ifindex,
    };
    nh.ifname = None;
    true
}

/// Returns whether something changed.
pub fn route_adjust_nexthops(m: &Manager, route: &mut Route, link: &Link) -> bool {
    // When an IPv4 route has nexthop id and the nexthop type is blackhole, even though kernel sends RTM_NEWROUTE netlink message with
    // blackhole type, kernel's internal route type may not be blackhole. Thus, we cannot know the internal value. Moreover, on route
    // removal, the matching is done with the hidden value if we set non-zero type in RTM_DELROUTE message.
    if route.nexthop_id != 0 {
        let blackhole = nexthop_is_ready(m, route.nexthop_id).is_some_and(|nh| nh.blackhole);
        if !blackhole || route.route_type == RTN_BLACKHOLE {
            return false;
        }
        route.route_type = RTN_BLACKHOLE;
        return true;
    }
    if route_is_reject(route) {
        return false;
    }
    if route.nexthops.is_empty() {
        return route_nexthop_set_ifindex(m, &mut route.nexthop, link);
    }
    if !multipath_routes_needs_adjust(route) {
        return false;
    }
    let adjusted = std::mem::take(&mut route.nexthops)
        .into_iter()
        .map(|mut nh| {
            route_nexthop_set_ifindex(m, &mut nh, link);
            nh
        });
    route.nexthops = adjusted.collect();
    true
}

pub fn route_nexthop_get_link(m: &Manager, nh: &RouteNextHop) -> Result<Rc<Link>> {
    if nh.ifindex > 0 {
        return link_get_by_index(m, nh.ifindex);
    }
    link_get_by_name(m, nh.ifname.as_deref().ok_or(Errno::ENOENT)?)
}

fn route_nexthop_is_ready_to_configure(m: &Manager, nh: &RouteNextHop, onlink: bool) -> bool {
    let Ok(link) = route_nexthop_get_link(m, nh) else {
        return false;
    };
    if !link_is_ready_to_configure(m, &link, true) {
        return false;
    }
    // If the interface is not managed by us, we request that the interface has carrier. That is, ConfigureWithoutCarrier=no is the
    // default even for unmanaged interfaces.
    if link.network().is_none() && !link_has_carrier(&link) {
        return false;
    }
    gateway_is_ready(m, &link, onlink, nh.gw)
}

pub fn route_nexthops_is_ready_to_configure(m: &Manager, route: &Route) -> bool {
    if route.nexthop_id != 0 {
        return nexthop_is_ready(m, route.nexthop_id)
            .is_some_and(|nh| nh.group.keys().all(|id| nexthop_is_ready(m, *id).is_some()));
    }
    if route_is_reject(route) {
        return true;
    }
    let onlink = route.flags & RTNH_F_ONLINK != 0;
    if route.nexthops.is_empty() {
        return route_nexthop_is_ready_to_configure(m, &route.nexthop, onlink);
    }
    route
        .nexthops
        .iter()
        .all(|nh| route_nexthop_is_ready_to_configure(m, nh, onlink))
}

pub fn route_nexthops_to_string(route: &Route) -> String {
    if route.nexthop_id != 0 {
        return format!("nexthop: {}", route.nexthop_id);
    }
    if route_is_reject(route) {
        return "gw: n/a".into();
    }
    if route.nexthops.is_empty() {
        return match route.nexthop.gateway() {
            Some(gw) => format!(
                "gw: {}:{}",
                in_addr_to_string(gw),
                route.nexthop.weight.get().wrapping_add(1)
            ),
            None if route.gateway_from_dhcp_or_ra => match route.nexthop.family {
                AF_INET => "gw: _dhcp4".into(),
                AF_INET6 => "gw: _ipv6ra".into(),
                _ => "gw: _dhcp".into(),
            },
            None => "gw: n/a".into(),
        };
    }
    let one = |nh: &RouteNextHop| {
        let gw = nh.gateway().map(in_addr_to_string).unwrap_or_default();
        let weight = nh.weight.get().wrapping_add(1);
        match &nh.ifname {
            _ if nh.ifindex > 0 => format!("{gw}@{}:{weight}", nh.ifindex),
            Some(ifname) => format!("{gw}@{ifname}:{weight}"),
            None => format!("{gw}:{weight}"),
        }
    };
    format!(
        "gw: {}",
        route.nexthops.iter().map(one).collect::<Vec<_>>().join(",")
    )
}

/// `struct rtnexthop`
const RTNEXTHOP_SIZE: usize = 8;

fn append_nexthop_one(route: &Route, nh: &RouteNextHop, rta: &mut Vec<u8>) -> Result {
    let start = rta.len();
    rta.extend([0, 0, 0, nh.weight.get() as u8]);
    rta.extend(nh.ifindex.to_ne_bytes());
    match nh.gateway() {
        Some(IpAddr::V4(gw)) if route.family == AF_INET => {
            rtattr_append_attribute(rta, RTA_GATEWAY, &gw.octets())?
        }
        Some(IpAddr::V6(gw)) if route.family == AF_INET6 => {
            rtattr_append_attribute(rta, RTA_GATEWAY, &gw.octets())?
        }
        Some(gw @ IpAddr::V6(_)) => {
            rtattr_append_attribute(rta, RTA_VIA, &RouteVia(gw).to_bytes())?
        }
        Some(IpAddr::V4(_)) => return Err(Errno::EINVAL),
        // The kernel uses the interface without requiring a gateway address.
        None => {}
    }
    let len = (rta.len() - start) as u16;
    if let Some(field) = rta.get_mut(start..start + 2) {
        field.copy_from_slice(&len.to_ne_bytes());
    }
    Ok(())
}

pub fn route_nexthops_set_netlink_message(route: &Route, message: &mut Message) -> Result {
    if route.nexthop_id != 0 {
        return message.append_u32(RTA_NH_ID, route.nexthop_id);
    }
    if route_is_reject(route) {
        return Ok(());
    }

    let nh = &route.nexthop;
    // We request IPv6 multipath routes separately. Even though, if weight is non-zero, we need to use RTA_MULTIPATH, as we have no way
    // to specify the weight of the nexthop.
    if route.nexthops.is_empty() && nh.weight.get() == 0 {
        if let Some(gw) = nh.gateway() {
            if in_addr_family(gw) == route.family {
                message.append_in_addr(RTA_GATEWAY, gw)?;
            } else if gw.is_ipv6() {
                message.append_data(RTA_VIA, &RouteVia(gw).to_bytes())?;
            } else {
                return Err(Errno::EINVAL);
            }
        }
        let ifindex = u32::try_from(nh.ifindex)
            .ok()
            .filter(|i| *i > 0)
            .ok_or(Errno::EINVAL)?;
        return message.append_u32(RTA_OIF, ifindex);
    }

    let mut rta = Vec::new();
    if route.nexthops.is_empty() {
        append_nexthop_one(route, nh, &mut rta)?;
    }
    for nh in &route.nexthops {
        append_nexthop_one(route, nh, &mut rta)?;
    }
    message.append_data(RTA_MULTIPATH, &rta)
}

fn route_parse_nexthops(route: &mut Route, mut data: &[u8]) -> Result {
    if data.len() < RTNEXTHOP_SIZE {
        return Err(Errno::EBADMSG);
    }
    let mut nexthops = IndexSet::new();
    while let Some(&[l0, l1, _flags, hops, i0, i1, i2, i3]) = data.first_chunk::<RTNEXTHOP_SIZE>() {
        let len = usize::from(u16::from_ne_bytes([l0, l1]));
        let (Some(attributes), Some(rest)) = (
            data.get(RTNEXTHOP_SIZE..len),
            data.get(len.next_multiple_of(4)..),
        ) else {
            return Err(Errno::EBADMSG);
        };
        let mut nh = RouteNextHop {
            ifindex: i32::from_ne_bytes([i0, i1, i2, i3]),
            weight: Cell::new(hops.into()),
            ..RouteNextHop::default()
        };
        for (attr_type, value) in rtattr_iter(attributes) {
            let gw = match attr_type {
                RTA_GATEWAY => match route.family {
                    AF_INET => <[u8; 4]>::try_from(value).ok().map(IpAddr::from),
                    AF_INET6 => <[u8; 16]>::try_from(value).ok().map(IpAddr::from),
                    _ => None,
                },
                RTA_VIA if route.family == AF_INET => {
                    let via = value
                        .try_into()
                        .ok()
                        .and_then(|bytes| RouteVia::from_bytes(bytes).ok());
                    via.map(|via| via.0).filter(IpAddr::is_ipv6)
                }
                RTA_VIA => None,
                _ => continue,
            };
            let gw = gw.filter(|_| nh.gw.is_none()).ok_or(Errno::EBADMSG)?;
            nh.family = in_addr_family(gw);
            nh.gw = Some(gw);
        }
        nexthops.insert(nh);
        data = rest;
    }
    route.nexthops = nexthops;
    Ok(())
}

/// Logs what is wrong with the message.
pub fn route_nexthops_read_netlink_message(route: &mut Route, message: &Message) -> Result {
    match message.read_u32(RTA_NH_ID) {
        Ok(id) => route.nexthop_id = id,
        Err(Errno::ENODATA) => {}
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "rtnl: received route message with invalid nexthop id, ignoring"
            ));
        }
    }
    // IPv6 routes with reject type are always assigned to the loopback interface. See kernel's fib6_nh_init(). However, we'd like to
    // make it consistent with IPv4 routes. Hence, skip reading of RTA_OIF.
    if route.nexthop_id != 0 || route_is_reject(route) {
        return Ok(());
    }

    match message.read_u32(RTA_OIF) {
        Ok(ifindex) => route.nexthop.ifindex = ifindex as i32,
        Err(Errno::ENODATA) => {}
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "rtnl: could not get ifindex from route message, ignoring"
            ));
        }
    }
    if route.nexthop.ifindex > 0 {
        let mut gw = message.read_in_addr(RTA_GATEWAY, route.family);
        if gw == Err(Errno::ENODATA) && route.family == AF_INET {
            gw = message
                .read(RTA_VIA)
                .and_then(RouteVia::from_bytes)
                .map(|via| via.0);
        }
        match gw {
            Ok(gw) => {
                route.nexthop.family = in_addr_family(gw);
                route.nexthop.gw = Some(gw);
            }
            Err(Errno::ENODATA) => {}
            Err(e) => {
                return Err(log_warning_errno!(
                    e,
                    "rtnl: received route message without valid gateway, ignoring"
                ));
            }
        }
        return Ok(());
    }

    match message.read_data(RTA_MULTIPATH) {
        Ok(rta) => route_parse_nexthops(route, rta).map_err(|e| {
            log_warning_errno!(e, "rtnl: failed to parse RTA_MULTIPATH attribute, ignoring")
        }),
        Err(Errno::ENODATA) => Ok(()),
        Err(e) => Err(log_warning_errno!(
            e,
            "rtnl: failed to read RTA_MULTIPATH attribute, ignoring"
        )),
    }
}

/// `network` is `None` for the routes of WireGuard peers.
pub fn route_section_verify_nexthops(route: &mut Route, network: Option<&Network>) -> Result {
    let section = route.section.clone().ok_or(Errno::EINVAL)?;
    let refuse = |reason: &str| {
        conf_log!(&section, LOG_WARNING, "{reason} Ignoring [Route] section.");
        Err(Errno::EINVAL)
    };

    if let Some(network) = network.filter(|_| route.gateway_from_dhcp_or_ra) {
        // When deprecated Gateway=_dhcp is set, then assume gateway family based on other settings.
        if route.nexthop.family == AF_UNSPEC {
            if route.family == AF_UNSPEC {
                conf_log!(
                    &section,
                    LOG_WARNING,
                    "Deprecated value \"_dhcp\" is specified for Gateway=. Please use \"_dhcp4\" or \"_ipv6ra\" instead. \
                     Assuming \"_dhcp4\"."
                );
                route.family = AF_INET;
            } else {
                conf_log!(
                    &section,
                    LOG_WARNING,
                    "Deprecated value \"_dhcp\" is specified for Gateway=. Assuming \"{}\" based on Destination=, Source=, or \
                     PreferredSource= setting.",
                    if route.family == AF_INET {
                        "_dhcp4"
                    } else {
                        "_ipv6ra"
                    }
                );
            }
            route.nexthop.family = route.family;
        }

        if route.nexthop.family == AF_INET {
            if !network.dhcp.contains(AddressFamily::IPV4) {
                return refuse("Gateway=\"_dhcp4\" is specified but DHCPv4 client is disabled.");
            }
            route.source.set(NetworkConfigSource::Dhcp4);
        } else {
            if network.ndisc == Some(false) {
                return refuse("Gateway=\"_ipv6ra\" is specified but IPv6AcceptRA= is disabled.");
            }
            route.source.set(NetworkConfigSource::NDisc);
        }
    }

    // When only Gateway= is specified, assume the route family based on the Gateway address.
    if route.family == AF_UNSPEC {
        route.family = route.nexthop.family;
    }
    if route.family == AF_UNSPEC {
        return refuse(
            "Route section without Gateway=, Destination=, Source=, or PreferredSource= field configured.",
        );
    }

    let has_gateway = route.nexthop.gateway().is_some();
    if route.gateway_onlink.is_none()
        && has_gateway
        && network.is_some_and(|n| n.addresses_by_section.is_empty())
    {
        // If no address is configured, in most cases the gateway cannot be reachable.
        conf_log!(
            &section,
            LOG_WARNING,
            "Gateway= without static address configured. Enabling GatewayOnLink= option."
        );
        route.gateway_onlink = Some(true);
    }
    match route.gateway_onlink {
        Some(true) => route.flags |= RTNH_F_ONLINK,
        Some(false) => route.flags &= !RTNH_F_ONLINK,
        None => {}
    }

    if route.family == AF_INET6 {
        if route.nexthop.family == AF_INET {
            return refuse("IPv4 gateway is configured for IPv6 route.");
        }
        if route.nexthops.iter().any(|nh| nh.family == AF_INET) {
            return refuse("IPv4 multipath route is specified for IPv6 route.");
        }
    }

    let has_gateway = route.gateway_from_dhcp_or_ra || has_gateway;
    let has_multipath = !route.nexthops.is_empty();
    if route.nexthop_id != 0 && (has_gateway || has_multipath) {
        return refuse("NextHopId= cannot be specified with Gateway= or MultiPathRoute=.");
    }
    if route_is_reject(route) && (has_gateway || has_multipath) {
        return refuse("Reject type route cannot be specified with Gateway= or MultiPathRoute=.");
    }
    if has_gateway && has_multipath {
        return refuse("Gateway= cannot be specified with MultiPathRoute=.");
    }

    if route.nexthops.len() == 1
        && let Some(nh) = route.nexthops.pop()
    {
        route.nexthop = nh;
    }
    Ok(())
}

/// `Gateway=` of [Network], which has to be an address.
pub fn config_parse_gateway_network(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    match in_addr_from_string_auto(c.rvalue) {
        Ok(gw) => {
            route.nexthop.family = in_addr_family(gw);
            route.nexthop.gw = Some(gw);
            route.gateway_from_dhcp_or_ra = false;
            Ok(true)
        }
        Err(e) => c.parse_error(e),
    }
}

pub fn config_parse_gateway(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    let (from_dhcp_or_ra, family) = match c.rvalue {
        "" => (false, AF_UNSPEC),
        "_dhcp" => (true, AF_UNSPEC),
        "_dhcp4" => (true, AF_INET),
        "_ipv6ra" => (true, AF_INET6),
        _ => return config_parse_gateway_network(c, route),
    };
    route.gateway_from_dhcp_or_ra = from_dhcp_or_ra;
    route.nexthop.family = family;
    route.nexthop.gw = None;
    Ok(true)
}

pub fn config_parse_route_nexthop(c: &ParseContext<'_>, id: &mut u32) -> Result<bool> {
    if c.rvalue.is_empty() {
        *id = 0;
        return Ok(true);
    }
    match safe_atou(c.rvalue) {
        Ok(0) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid nexthop ID, ignoring assignment: {}",
                c.rvalue
            );
            Ok(false)
        }
        Ok(v) => {
            *id = v;
            Ok(true)
        }
        Err(e) => c.parse_error(e),
    }
}

/// `ADDRESS[@INTERFACE] [WEIGHT]`, or `@INTERFACE [WEIGHT]`
pub fn config_parse_multipath_route(
    c: &ParseContext<'_>,
    nexthops: &mut IndexSet<RouteNextHop>,
) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        nexthops.clear();
        return Ok(true);
    }

    let mut p = Some(rvalue);
    let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
        Ok(Some(word)) => word,
        Ok(None) => return c.parse_error_full(None, false),
        Err(e) => return c.parse_error(e),
    };
    let (address, dev) = match word.split_once('@') {
        Some((address, dev)) => (address, Some(dev)),
        None => (word.as_str(), None),
    };

    let mut nh = RouteNextHop::default();
    if let Some(dev) = dev {
        if let Ok(ifindex) = parse_ifindex(dev) {
            nh.ifindex = ifindex;
        } else if ifname_valid_full(dev, IfnameValidFlags::ALTERNATIVE) {
            nh.ifname = Some(dev.into());
        } else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid interface name '{dev}' in {}=, ignoring: {rvalue}",
                c.lvalue
            );
            return Ok(false);
        }
    }

    if !address.is_empty() {
        match in_addr_from_string_auto(address) {
            Ok(gw) => {
                nh.family = in_addr_family(gw);
                nh.gw = Some(gw);
            }
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid multipath route gateway '{rvalue}', ignoring assignment"
                );
                return Ok(false);
            }
        }
    } else if dev.is_none() {
        return c.parse_error(Errno::EINVAL);
    }

    if let Some(p) = p.filter(|p| !p.is_empty()) {
        match safe_atou(p) {
            // The range of ip(8), while the kernel takes 0 to 255.
            Ok(weight @ 1..=256) => nh.weight.set(weight - 1),
            r => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    r,
                    "Invalid multipath route weight, ignoring assignment: {p}"
                );
                return Ok(false);
            }
        }
    }

    if !nexthops.insert(nh) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            Errno::EEXIST,
            "Failed to store multipath route, ignoring assignment"
        );
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
#[path = "tests/networkd_route_nexthop.rs"]
mod tests;
