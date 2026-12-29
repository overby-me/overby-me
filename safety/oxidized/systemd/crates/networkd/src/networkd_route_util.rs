//! `networkd-route-util.c`: names of what routes consist of, gateways, and what can be reached.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::OnceLock;

use sd_basic::conf_log_errno_field;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::{in_addr_is_null, in_addr_prefix_covers, in6_addr_is_link_local};
use sd_basic::parse_util::{safe_atou, safe_atou8};
use sd_basic::string_util::{DIGITS, in_charset};
use sd_basic::sysctl_util::sysctl_read_ip_property_int;
use sd_basic::time::now;
use sd_netlink::linux::*;

use crate::networkd_address::{Address, address_is_ready, link_get_address};
use crate::networkd_link::{link_get_by_index, link_is_up};
use crate::networkd_route::Route;
use crate::prelude::*;

const ROUTES_DEFAULT_MAX_PER_FAMILY: i32 = 4096;

pub fn routes_max() -> usize {
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let max = |family| {
            // The kernel's default stands for "no limit".
            let v = sysctl_read_ip_property_int(family, None, "route/max_size")
                .ok()
                .filter(|v| *v != i32::MAX);
            v.unwrap_or(0).max(ROUTES_DEFAULT_MAX_PER_FAMILY) as usize
        };
        max(AF_INET) + max(AF_INET6)
    })
}

pub fn route_type_is_reject(route_type: u8) -> bool {
    matches!(
        route_type,
        RTN_UNREACHABLE | RTN_PROHIBIT | RTN_BLACKHOLE | RTN_THROW
    )
}

pub fn route_is_reject(route: &Route) -> bool {
    route_type_is_reject(route.route_type)
}

fn route_lifetime_is_valid(route: &Route) -> bool {
    let lifetime_usec = route.lifetime_usec.get();
    lifetime_usec == USEC_INFINITY || lifetime_usec > now(libc::CLOCK_BOOTTIME)
}

/// `link_find_default_gateway()`: better than `gw`, if there is one already.
fn find_default_gateway(
    m: &Manager,
    link: &Link,
    family: i32,
    gw: Option<Rc<Route>>,
) -> Option<Rc<Route>> {
    m.routes
        .iter()
        .filter(|route| is_default_gateway(route, link, family))
        .fold(gw, |gw, route| match gw {
            Some(gw)
                if route.nexthop.weight.get() > gw.nexthop.weight.get()
                    || route.priority >= gw.priority =>
            {
                Some(gw)
            }
            _ => Some(Rc::clone(route)),
        })
}

fn is_default_gateway(route: &Route, link: &Link, family: i32) -> bool {
    route.nexthop.ifindex == link.ifindex
        && route.exists()
        && (family == AF_UNSPEC || route.family == family)
        && route.dst_prefixlen == 0
        && route.src_prefixlen == 0
        && route.table == RT_TABLE_MAIN
        && route.route_type == RTN_UNICAST
        && route.scope == RT_SCOPE_UNIVERSE
        && route.nexthop.gateway().is_some()
}

pub fn link_has_default_gateway(m: &Manager, link: &Link, family: i32) -> bool {
    m.routes
        .iter()
        .any(|route| is_default_gateway(route, link, family))
}

/// The interface that the default route with the highest priority points to. ENOENT if there is none.
pub fn manager_find_uplink(
    m: &Manager,
    family: i32,
    exclude: Option<&Rc<Link>>,
) -> Result<Rc<Link>> {
    let mut gw = None;
    for link in m.links_by_index.values() {
        if exclude.is_some_and(|e| Rc::ptr_eq(e, link)) || link.state.get() != LinkState::Configured
        {
            continue;
        }
        gw = find_default_gateway(m, link, family, gw);
    }
    link_get_by_index(m, gw.ok_or(Errno::ENOENT)?.nexthop.ifindex)
}

pub fn gateway_is_ready(m: &Manager, link: &Link, onlink: bool, gw: Option<IpAddr>) -> bool {
    if link.set_flags_messages.get() > 0 || !link_is_up(link) {
        return false;
    }
    if onlink {
        return true;
    }
    let Some(gw) = gw.filter(|gw| !in_addr_is_null(*gw)) else {
        return true;
    };
    if matches!(gw, IpAddr::V6(a) if in6_addr_is_link_local(a)) {
        return true;
    }

    let covered = m.routes.iter().any(|route| {
        route.nexthop.ifindex == link.ifindex
            && route.exists()
            && route_lifetime_is_valid(route)
            && !(in_addr_is_null(route.dst) && route.dst_prefixlen == 0)
            && in_addr_prefix_covers(route.dst, route.dst_prefixlen, gw)
    });
    if covered || m.manage_foreign_routes {
        return covered;
    }

    // If we do not manage foreign routes, then there may exist a prefix route we do not know, which was created on configuring an
    // address. Hence, also check the addresses.
    link.addresses().iter().any(|a| {
        address_is_ready(link, a)
            && a.flags.get() & IFA_F_NOPREFIXROUTE == 0
            && in_addr_prefix_covers(
                a.in_addr_peer.get().unwrap_or(a.in_addr),
                a.prefixlen.get(),
                gw,
            )
    })
}

fn link_address_is_reachable_internal(
    m: &Manager,
    link: &Link,
    address: IpAddr,
    prefsrc: Option<IpAddr>,
) -> Result<Rc<Route>> {
    let prefsrc = prefsrc.filter(|a| !in_addr_is_null(*a));
    let reaches = |route: &&Rc<Route>| {
        route.nexthop.ifindex == link.ifindex
            && route.exists()
            && route_lifetime_is_valid(route)
            && route.route_type == RTN_UNICAST
            && in_addr_prefix_covers(route.dst, route.dst_prefixlen, address)
            && prefsrc.is_none_or(|a| in_addr_is_null(route.prefsrc) || a == route.prefsrc)
    };
    m.routes
        .iter()
        .filter(reaches)
        .min_by_key(|route| route.priority)
        .cloned()
        .ok_or(Errno::ENOENT)
}

fn preferred_source(link: &Link, route: &Route) -> Result<Rc<Address>> {
    let a = link_get_address(link, route.prefsrc).ok_or(Errno::ENOENT)?;
    if address_is_ready(link, &a) {
        Ok(a)
    } else {
        Err(Errno::EBUSY)
    }
}

/// Returns the address that packets are sent from if the route says that. ENOENT if there is no route.
pub fn link_address_is_reachable(
    m: &Manager,
    link: &Link,
    address: IpAddr,
    prefsrc: Option<IpAddr>,
) -> Result<Option<Rc<Address>>> {
    let route = link_address_is_reachable_internal(m, link, address, prefsrc)?;
    if in_addr_is_null(route.prefsrc) {
        return Ok(None);
    }
    preferred_source(link, &route).map(Some)
}

/// The same for all interfaces.
pub fn manager_address_is_reachable(
    m: &Manager,
    address: IpAddr,
    prefsrc: Option<IpAddr>,
) -> Result<Option<(Rc<Link>, Rc<Address>)>> {
    let route = m
        .links_by_index
        .values()
        .filter(|link| {
            matches!(
                link.state.get(),
                LinkState::Configuring | LinkState::Configured
            )
        })
        .filter_map(|link| link_address_is_reachable_internal(m, link, address, prefsrc).ok())
        .min_by_key(|route| route.priority)
        .ok_or(Errno::ENOENT)?;
    if in_addr_is_null(route.prefsrc) {
        return Ok(None);
    }
    let link = link_get_by_index(m, route.nexthop.ifindex)?;
    let a = preferred_source(&link, &route)?;
    Ok(Some((link, a)))
}

type Table = [(u8, &'static str)];

fn lookup_to_string(table: &Table, i: u8) -> Option<&'static str> {
    table.iter().find(|t| t.0 == i).map(|t| t.1)
}

fn lookup_from_string(table: &Table, s: &str) -> Option<u8> {
    table.iter().find(|t| t.1 == s).map(|t| t.0)
}

/// `string_table_lookup_to_string_fallback()`
fn lookup_to_string_fallback(table: &Table, i: u8) -> String {
    lookup_to_string(table, i).map_or_else(|| i.to_string(), Into::into)
}

fn lookup_from_string_fallback(table: &Table, s: &str) -> Option<u8> {
    lookup_from_string(table, s).or_else(|| safe_atou8(s).ok())
}

const ROUTE_TYPE_TABLE: &Table = &[
    (RTN_UNICAST, "unicast"),
    (RTN_LOCAL, "local"),
    (RTN_BROADCAST, "broadcast"),
    (RTN_ANYCAST, "anycast"),
    (RTN_MULTICAST, "multicast"),
    (RTN_BLACKHOLE, "blackhole"),
    (RTN_UNREACHABLE, "unreachable"),
    (RTN_PROHIBIT, "prohibit"),
    (RTN_THROW, "throw"),
    (RTN_NAT, "nat"),
    (RTN_XRESOLVE, "xresolve"),
];

pub fn route_type_to_string(route_type: u8) -> Option<&'static str> {
    lookup_to_string(ROUTE_TYPE_TABLE, route_type)
}

pub fn route_type_from_string(s: &str) -> Option<u8> {
    lookup_from_string(ROUTE_TYPE_TABLE, s)
}

const ROUTE_SCOPE_TABLE: &Table = &[
    (RT_SCOPE_UNIVERSE, "global"),
    (RT_SCOPE_SITE, "site"),
    (RT_SCOPE_LINK, "link"),
    (RT_SCOPE_HOST, "host"),
    (RT_SCOPE_NOWHERE, "nowhere"),
];

pub fn route_scope_from_string(s: &str) -> Option<u8> {
    lookup_from_string_fallback(ROUTE_SCOPE_TABLE, s)
}

pub fn route_scope_to_string(scope: u8) -> String {
    lookup_to_string_fallback(ROUTE_SCOPE_TABLE, scope)
}

const ROUTE_PROTOCOL_TABLE: &Table = &[
    (RTPROT_KERNEL, "kernel"),
    (RTPROT_BOOT, "boot"),
    (RTPROT_STATIC, "static"),
];

pub fn route_protocol_from_string(s: &str) -> Option<u8> {
    lookup_from_string_fallback(ROUTE_PROTOCOL_TABLE, s)
}

pub fn route_protocol_to_string(protocol: u8) -> String {
    lookup_to_string_fallback(ROUTE_PROTOCOL_TABLE, protocol)
}

const ROUTE_PROTOCOL_FULL_TABLE: &Table = &[
    (RTPROT_REDIRECT, "redirect"),
    (RTPROT_KERNEL, "kernel"),
    (RTPROT_BOOT, "boot"),
    (RTPROT_STATIC, "static"),
    (RTPROT_GATED, "gated"),
    (RTPROT_RA, "ra"),
    (RTPROT_MRT, "mrt"),
    (RTPROT_ZEBRA, "zebra"),
    (RTPROT_BIRD, "bird"),
    (RTPROT_DNROUTED, "dnrouted"),
    (RTPROT_XORP, "xorp"),
    (RTPROT_NTK, "ntk"),
    (RTPROT_DHCP, "dhcp"),
    (RTPROT_MROUTED, "mrouted"),
    (RTPROT_KEEPALIVED, "keepalived"),
    (RTPROT_BABEL, "babel"),
    (RTPROT_OVN, "ovn"),
    (RTPROT_OPENR, "openr"),
    (RTPROT_BGP, "bgp"),
    (RTPROT_ISIS, "isis"),
    (RTPROT_OSPF, "ospf"),
    (RTPROT_RIP, "rip"),
    (RTPROT_EIGRP, "eigrp"),
];

pub fn route_protocol_full_to_string(protocol: u8) -> String {
    lookup_to_string_fallback(ROUTE_PROTOCOL_FULL_TABLE, protocol)
}

/// `route_flags_to_string_alloc()`: empty if none is set.
pub fn route_flags_to_string(flags: u32) -> String {
    let names = [
        (RTNH_F_DEAD, "dead"),
        (RTNH_F_PERVASIVE, "pervasive"),
        (RTNH_F_ONLINK, "onlink"),
        (RTNH_F_OFFLOAD, "offload"),
        (RTNH_F_LINKDOWN, "linkdown"),
        (RTNH_F_UNRESOLVED, "unresolved"),
        (RTNH_F_TRAP, "trap"),
    ];
    names
        .iter()
        .filter(|(flag, _)| flags & flag != 0)
        .map(|n| n.1)
        .collect::<Vec<_>>()
        .join(",")
}

fn route_table_from_string(s: &str) -> Option<u32> {
    match s {
        "default" => Some(RT_TABLE_DEFAULT),
        "main" => Some(RT_TABLE_MAIN),
        "local" => Some(RT_TABLE_LOCAL),
        _ => None,
    }
}

fn route_table_to_string(table: u32) -> Option<&'static str> {
    match table {
        RT_TABLE_DEFAULT => Some("default"),
        RT_TABLE_MAIN => Some("main"),
        RT_TABLE_LOCAL => Some("local"),
        _ => None,
    }
}

/// Takes the names of the manager, of which a .network file has a copy while it is being parsed.
pub fn manager_get_route_table_from_string(
    numbers_by_name: &HashMap<String, u32>,
    s: &str,
) -> Result<u32> {
    if let Some(table) = route_table_from_string(s).or_else(|| numbers_by_name.get(s).copied()) {
        return Ok(table);
    }
    match safe_atou(s)? {
        0 => Err(Errno::ERANGE),
        table => Ok(table),
    }
}

/// Unlike the counterpart this accepts 0, as the kernel may create routes with table 0.
pub fn manager_get_route_table_to_string(m: &Manager, table: u32, append_num: bool) -> String {
    let name = route_table_to_string(table).or_else(|| {
        m.route_table_names_by_number
            .get(&table)
            .map(String::as_str)
    });
    match name {
        Some(name) if append_num => format!("{name}({table})"),
        Some(name) => name.into(),
        None => table.to_string(),
    }
}

/// `RouteTable=` in networkd.conf.
pub fn config_parse_route_table_names(c: &ParseContext<'_>, m: &mut Manager) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        m.route_table_names_by_number.clear();
        m.route_table_numbers_by_name.clear();
        return Ok(false);
    }

    let mut p = Some(rvalue);
    loop {
        let pair = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(pair)) => pair,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid RouteTable=, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
        };
        let Some((name, num)) = pair.split_once(':') else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid route table name and number pair, ignoring assignment: {pair}"
            );
            continue;
        };
        if name.is_empty() {
            conf_log!(
                c,
                LOG_WARNING,
                "Route table name cannot be empty. Ignoring assignment: {pair}"
            );
            continue;
        }
        if in_charset(name, DIGITS) {
            conf_log!(
                c,
                LOG_WARNING,
                "Route table name cannot be numeric. Ignoring assignment: {pair}"
            );
            continue;
        }
        if let Some(table) = route_table_from_string(name) {
            conf_log!(
                c,
                LOG_WARNING,
                "Route table name {name} is predefined for {table}. Ignoring assignment: {pair}"
            );
            continue;
        }

        let table = match safe_atou(num) {
            Ok(0) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid route table number, ignoring assignment: {pair}"
                );
                continue;
            }
            Ok(table) => table,
            Err(_) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Failed to parse route table number '{num}', ignoring assignment: {pair}"
                );
                continue;
            }
        };
        if let Some(predefined) = route_table_to_string(table) {
            conf_log!(
                c,
                LOG_WARNING,
                "Route table name for {num} is predefined ({predefined}). Ignoring assignment: {pair}"
            );
            continue;
        }

        let conflict = match m.route_table_numbers_by_name.get(name) {
            Some(existing) if *existing == table => continue,
            Some(_) => true,
            None => match m.route_table_names_by_number.entry(table) {
                Entry::Occupied(_) => true,
                Entry::Vacant(e) => {
                    e.insert(name.into());
                    m.route_table_numbers_by_name.insert(name.into(), table);
                    false
                }
            },
        };
        if conflict {
            conf_log!(
                c,
                LOG_WARNING,
                "Specified route table name and number pair conflicts with others, ignoring assignment: {pair}"
            );
        }
    }
}

#[cfg(test)]
#[path = "tests/networkd_route_util.rs"]
mod tests;
