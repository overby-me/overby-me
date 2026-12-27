//! Router Advertisements: addresses, routes and the rest that IPv6 routers tell us.

use std::hash::{Hash, Hasher};

use libc::CLOCK_BOOTTIME;
use libsystemd_network::event_util::{event_reset_time, event_source_disable_unref, weak_handler};
use libsystemd_network::sd_ndisc::NDiscEvent;
use libsystemd_network::sd_ndisc_neighbor::NDiscNeighbor;
use libsystemd_network::sd_ndisc_protocol::{
    ND_OPT_PI_FLAG_AUTO, ND_OPT_PI_FLAG_ONLINK, ND_RA_FLAG_MANAGED, ND_RA_FLAG_OTHER,
    SD_NDISC_OPTION_CAPTIVE_PORTAL, SD_NDISC_OPTION_DNSSL, SD_NDISC_OPTION_ENCRYPTED_DNS,
    SD_NDISC_OPTION_PREF64, SD_NDISC_OPTION_PREFIX_INFORMATION, SD_NDISC_OPTION_RDNSS,
    SD_NDISC_OPTION_ROUTE_INFORMATION, SD_NDISC_PREFERENCE_HIGH, SD_NDISC_PREFERENCE_LOW,
    SD_NDISC_PREFERENCE_MEDIUM,
};
use sd_basic::conf_parser::{
    ConfigParseStringFlags, Disabled, config_parse_bool, config_parse_enum, config_parse_string,
    config_parse_tristate, config_parse_warn_compat,
};
use sd_basic::id128::{Id128, sd_id128_get_machine_app_specific};
use sd_basic::in_addr_util::{
    InAddrPrefix, in_addr_prefix_to_string, in_addr_to_string, in6_addr_is_link_local,
};
use sd_basic::siphash24::Siphash;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::string_table;
use sd_basic::sysctl_util::{sysctl_write_ip_neighbor_property, sysctl_write_ip_property};
use sd_basic::time::{USEC_PER_HOUR, USEC_PER_MSEC, timestamp_is_set};
use sd_event::HasEventLoop;
use sd_netlink::firewall_util::{NFT_SET_PARSE_NETWORK, config_parse_nft_set};
use sd_netlink::linux::{
    ARPHRD_CAN, IFA_F_MANAGETEMPADDR, IFA_F_NOPREFIXROUTE, IFF_LOOPBACK, RTPROT_RA, RTPROT_REDIRECT,
};
use sd_netlink::netlink_types_rtnl::RTAX_QUICKACK;

use crate::conf_parser::config_parse_in_addr_prefixes;
use crate::forward::*;
use crate::networkd_address::{
    Address, address_can_update, address_configure_handler_internal, address_dup, address_get,
    address_get_harder, address_is_ready, address_remove, address_remove_and_cancel,
    link_get_address, link_request_address,
};
use crate::networkd_address_generation::{
    config_parse_address_generation_type, ndisc_generate_addresses, regenerate_address,
};
use crate::networkd_dhcp_common::{
    address_is_filtered, config_parse_dhcp_or_ra_route_table, config_parse_ndisc_route_metric,
    link_get_ndisc_route_table,
};
use crate::networkd_dhcp6::dhcp6_start_on_ra;
use crate::networkd_dns::{
    UseDomains, config_parse_use_domains, link_get_use_dnr, link_get_use_dns, link_get_use_domains,
};
use crate::networkd_ipv6ll::{link_ipv6ll_enabled_harder, network_has_static_ipv6ll_address};
use crate::networkd_link::{
    link_check_ready, link_drop_requests, link_enter_failed, link_has_carrier,
    link_is_ready_to_configure, link_multicast_enabled, link_request_stacked_netdevs,
    link_set_state,
};
use crate::networkd_nexthop::{
    NextHop, link_request_nexthop, log_nexthop_debug, nexthop_configure_handler_internal,
    nexthop_get_by_id, nexthop_get_request_by_id, nexthop_remove_and_cancel, request_get_nexthop,
};
use crate::networkd_radv::link_radv_enabled;
use crate::networkd_route::{
    Route, link_request_route, request_get_route, route_can_update,
    route_configure_handler_internal, route_dup, route_get, route_get_request,
    route_is_bound_to_link, route_remove_and_cancel,
};
use crate::networkd_route_metric::route_metric_set;
use crate::networkd_route_nexthop::{RouteNextHop, route_adjust_nexthops};
use crate::networkd_state_file::link_dirty;
use crate::networkd_sysctl::{link_get_ip_forwarding, link_set_ipv6_mtu};
use crate::prelude::*;

const NDISC_DNSSL_MAX: usize = 64;
const NDISC_RDNSS_MAX: usize = 64;
const NDISC_ENCRYPTED_DNS_MAX: usize = 64;
// The RFCs know no limits for these, but nobody shall be able to make us use up the memory.
const NDISC_CAPTIVE_PORTAL_MAX: usize = 64;
const NDISC_PREF64_MAX: usize = 64;
const NDISC_ROUTER_MAX: usize = 64;
const NDISC_ROUTE_MAX: usize = 512;
const NDISC_ADDRESS_MAX: usize = 64;
const NDISC_REDIRECT_MAX: usize = 64;

const NDISC_NEXTHOP_APP_ID: Id128 = Id128::make("76d20f1f761e44d1973a525c0568b50d");

string_table! {
    pub enum Ipv6AcceptRaStartDhcp6Client {
        No = "no",
        Always = "always",
        Yes = "yes",
    }
}

/// Something a router announced. The times are of CLOCK_BOOTTIME. Two are equal, as members of sets, if the content is: another
/// router may take over an entry.
#[derive(Clone, Debug)]
pub struct Announced<T> {
    pub router: Ipv6Addr,
    pub lifetime_usec: Usec,
    pub data: T,
}

impl<T: PartialEq> PartialEq for Announced<T> {
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
    }
}

impl<T: Eq> Eq for Announced<T> {}

impl<T: Hash> Hash for Announced<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.data.hash(state);
    }
}

/// The address of a DNS server.
pub type NDiscRdnss = Announced<Ipv6Addr>;
/// A search domain.
pub type NDiscDnssl = Announced<String>;
/// Its URI.
pub type NDiscCaptivePortal = Announced<String>;
/// The length of the prefix, and the prefix.
pub type NDiscPref64 = Announced<(u8, Ipv6Addr)>;
pub type NDiscDnr = Announced<DnsResolver>;

type AnnouncedSet<T> = RefCell<IndexSet<Announced<T>>>;

enum Remembered {
    New,
    Renewed,
    TooMany,
}

fn remember<T: Eq + Hash>(set: &AnnouncedSet<T>, entry: Announced<T>, max: usize) -> Remembered {
    let mut set = set.borrow_mut();
    if set.contains(&entry) {
        set.replace(entry);
        return Remembered::Renewed;
    }
    if set.len() >= max {
        return Remembered::TooMany;
    }
    set.insert(entry);
    Remembered::New
}

/// Returns whether it was there.
fn forget<T: Eq + Hash>(set: &AnnouncedSet<T>, entry: &Announced<T>) -> bool {
    set.borrow_mut().shift_remove(entry)
}

/// Returns whether there were such entries.
fn forget_outdated<T>(set: &AnnouncedSet<T>, timestamp_usec: Usec) -> bool {
    let mut set = set.borrow_mut();
    let n = set.len();
    set.retain(|entry| entry.lifetime_usec > timestamp_usec);
    set.len() != n
}

fn least_lifetime<T>(set: &AnnouncedSet<T>) -> Usec {
    set.borrow()
        .iter()
        .map(|entry| entry.lifetime_usec)
        .min()
        .unwrap_or(USEC_INFINITY)
}

fn change_router<T: Eq + Hash>(set: &AnnouncedSet<T>, original: Ipv6Addr, current: Ipv6Addr) {
    let mut set = set.borrow_mut();
    let change = |entry: Announced<T>| {
        let router = if entry.router == original {
            current
        } else {
            entry.router
        };
        Announced { router, ..entry }
    };
    *set = std::mem::take(&mut *set).into_iter().map(change).collect();
}

pub fn link_ndisc_enabled(m: &Manager, link: &Rc<Link>) -> bool {
    if !socket_ipv6_is_supported()
        || link.flags.get() & IFF_LOOPBACK != 0
        || link.iftype == ARPHRD_CAN
    {
        return false;
    }
    let Some(network) = link.network() else {
        return false;
    };
    if !link_multicast_enabled(link) || !link_ipv6ll_enabled_harder(link) {
        return false;
    }
    if let Some(b) = network.ndisc {
        return b;
    }
    // Routers ignore what other routers say.
    !link_radv_enabled(link) && link_get_ip_forwarding(m, link, AF_INET6) != Some(true)
}

pub fn network_adjust_ndisc(network: &mut Network) {
    let link_local = network
        .link_local
        .is_some_and(|f| f.contains(AddressFamily::IPV6));
    if !link_local && !network_has_static_ipv6ll_address(network) {
        if network.ndisc == Some(true) {
            log_warning!(
                "{}: IPv6AcceptRA= is enabled but IPv6 link-local addressing is disabled or not supported. \
                 Disabling IPv6AcceptRA=.",
                network.filename
            );
        }
        network.ndisc = Some(false);
    }

    for (allowed, denied) in [
        (
            &network.ndisc_allow_listed_router,
            &mut network.ndisc_deny_listed_router,
        ),
        (
            &network.ndisc_allow_listed_prefix,
            &mut network.ndisc_deny_listed_prefix,
        ),
        (
            &network.ndisc_allow_listed_route_prefix,
            &mut network.ndisc_deny_listed_route_prefix,
        ),
    ] {
        if !allowed.is_empty() {
            denied.clear();
        }
    }
}

fn is_ours(object: &impl ConfigObject) -> bool {
    object.source().get() == NetworkConfigSource::NDisc
}

fn ndisc_addresses(link: &Link) -> Vec<Rc<Address>> {
    link.addresses()
        .into_iter()
        .filter(|a| is_ours(&**a))
        .collect()
}

fn ndisc_routes(m: &Manager, link: &Link) -> Vec<Rc<Route>> {
    m.routes
        .iter()
        .filter(|r| is_ours(&***r) && route_is_bound_to_link(m, r, link))
        .cloned()
        .collect()
}

fn ndisc_address_ready_callback(
    m: &mut Manager,
    link: &Rc<Link>,
    _address: &Rc<Address>,
) -> Result {
    ndisc_addresses(link)
        .iter()
        .for_each(|a| a.callback.set(None));
    ndisc_check_ready(m, link);
    Ok(())
}

fn ndisc_check_ready(m: &mut Manager, link: &Rc<Link>) {
    if link.ndisc_messages.get() > 0 {
        log_link_debug!(
            link,
            "ndisc_check_ready(): SLAAC addresses and routes are not set."
        );
        return;
    }

    let addresses = ndisc_addresses(link);
    if !addresses.is_empty() && !addresses.iter().any(|a| address_is_ready(link, a)) {
        addresses
            .iter()
            .for_each(|a| a.callback.set(Some(ndisc_address_ready_callback)));
        log_link_debug!(link, "ndisc_check_ready(): no SLAAC address is ready.");
        return;
    }

    link.ndisc_configured.set(true);
    log_link_debug!(link, "SLAAC addresses and routes set.");
    link_check_ready(m, link);
}

fn ndisc_remove_unused_nexthop(m: &mut Manager, link: &Link, nexthop: &Rc<NextHop>) -> Result {
    if !is_ours(&**nexthop) || nexthop.ifindex != link.ifindex {
        return Ok(());
    }
    if nexthop
        .routes
        .borrow()
        .iter()
        .any(|r| r.exists() || r.is_requesting())
    {
        return Ok(());
    }
    if m.request_queue
        .iter()
        .filter_map(|req| request_get_route(req))
        .any(|r| r.nexthop_id == nexthop.id)
    {
        return Ok(());
    }
    nexthop_remove_and_cancel(m, nexthop)
        .map_err(|e| log_link_debug_errno!(link, e, "Failed to remove unused nexthop"))
}

fn ndisc_remove_unused_nexthop_by_id(m: &mut Manager, link: &Link, id: u32) -> Result {
    // Until the kernel has replied, a nexthop is only known to its request.
    let requested = || {
        nexthop_get_request_by_id(m, id)
            .as_deref()
            .and_then(request_get_nexthop)
            .cloned()
    };
    match nexthop_get_by_id(m, id).or_else(requested) {
        Some(nexthop) => ndisc_remove_unused_nexthop(m, link, &nexthop),
        None => Ok(()),
    }
}

fn ndisc_remove_unused_nexthops(m: &mut Manager, link: &Link) -> Result {
    let mut ret = Ok(());
    let nexthops: Vec<_> = m.nexthops_by_id.values().cloned().collect();
    for nexthop in &nexthops {
        let r = ndisc_remove_unused_nexthop(m, link, nexthop);
        ret = ret.and(r);
    }
    ret
}

fn ndisc_generate_nexthop_id(nexthop: &NextHop, link: &Link, app_id: Id128, trial: u64) -> u32 {
    let octets = |a: Option<IpAddr>| match a {
        Some(IpAddr::V6(a)) => a.octets(),
        _ => [0; 16],
    };
    let mut state = Siphash::new(&app_id.bytes);
    state.compress_byte(nexthop.protocol);
    state.compress_string(&link.ifname());
    state.compress(octets(nexthop.gw));
    state.compress(octets(nexthop.provider.get()));
    state.compress_u64(trial);
    let result = state.finalize();
    (result ^ (result >> 32)) as u32
}

fn ndisc_nexthop_equal(a: &NextHop, b: &NextHop) -> bool {
    a.source == b.source
        && a.protocol == b.protocol
        && a.ifindex == b.ifindex
        && a.provider == b.provider
        && a.gateway() == b.gateway()
}

/// 0 if there is none that is like this one.
fn ndisc_nexthop_find_id(m: &Manager, nexthop: &NextHop, link: &Link) -> Result<u32> {
    let app_id = sd_id128_get_machine_app_specific(NDISC_NEXTHOP_APP_ID)?;
    let take = |existing: &NextHop| {
        let equal = ndisc_nexthop_equal(nexthop, existing);
        if equal {
            log_nexthop_debug(existing, "Found matching", m);
        }
        equal.then_some(existing.id)
    };
    let id = ndisc_generate_nexthop_id(nexthop, link, app_id, 0);
    let found = nexthop_get_by_id(m, id)
        .and_then(|n| take(&n))
        .or_else(|| {
            nexthop_get_request_by_id(m, id).and_then(|req| take(request_get_nexthop(&req)?))
        })
        .or_else(|| m.nexthops_by_id.values().find_map(|n| take(n)))
        .or_else(|| {
            m.request_queue
                .iter()
                .filter_map(|req| request_get_nexthop(req))
                .find_map(|n| take(n))
        });
    Ok(found.unwrap_or(0))
}

fn ndisc_nexthop_new(m: &Manager, route: &Route, link: &Link) -> Result<NextHop> {
    let mut nexthop = NextHop {
        source: Cell::new(NetworkConfigSource::NDisc),
        provider: route.provider.clone(),
        protocol: if route.protocol == RTPROT_REDIRECT {
            RTPROT_REDIRECT
        } else {
            RTPROT_RA
        },
        family: AF_INET6,
        gw: route.nexthop.gw,
        ifindex: link.ifindex,
        ..NextHop::default()
    };
    nexthop.id = ndisc_nexthop_find_id(m, &nexthop, link)?;
    Ok(nexthop)
}

fn ndisc_nexthop_acquire_id(m: &Manager, nexthop: &mut NextHop, link: &Link) -> Result {
    let app_id = sd_id128_get_machine_app_specific(NDISC_NEXTHOP_APP_ID)?;
    let gw = nexthop.gw.map(in_addr_to_string).unwrap_or_default();
    let used = |id: u32| {
        id == 0
            || m.nexthop_ids.contains(&id)
            || nexthop_get_by_id(m, id).is_some()
            || nexthop_get_request_by_id(m, id).is_some()
    };
    let free = (0..100).map(|trial| {
        (
            trial,
            ndisc_generate_nexthop_id(nexthop, link, app_id, trial),
        )
    });
    let Some((trial, id)) = free.into_iter().find(|(_, id)| !used(*id)) else {
        log_link_debug!(link, "Cannot find free nexthop ID for {gw}.");
        return Err(Errno::EBUSY);
    };
    log_link_debug!(
        link,
        "Generated new ndisc nexthop ID for {gw} with trial {trial}: {id}"
    );
    nexthop.id = id;
    Ok(())
}

fn ndisc_nexthop_handler(
    m: &mut Manager,
    message: &mut Message,
    _req: &Rc<Request>,
    link: &Rc<Link>,
    nexthop: &Rc<NextHop>,
) -> Result {
    if nexthop_configure_handler_internal(m, message, link, nexthop)? {
        ndisc_check_ready(m, link);
    }
    Ok(())
}

/// Does nothing if the nexthop has an ID, since it exists then.
fn ndisc_request_nexthop(m: &mut Manager, nexthop: &mut NextHop, link: &Rc<Link>) -> Result {
    if nexthop.id > 0 {
        return Ok(());
    }
    ndisc_nexthop_acquire_id(m, nexthop, link)?;
    if link_request_nexthop(
        m,
        link,
        nexthop,
        Some(&link.ndisc_messages),
        Some(ndisc_nexthop_handler),
    )? {
        link.ndisc_configured.set(false);
    }
    Ok(())
}

/// Has the route refer to a nexthop, which is made if there is none and `request` is true.
fn ndisc_set_route_nexthop(
    m: &mut Manager,
    route: &mut Route,
    link: &Rc<Link>,
    request: bool,
) -> Result {
    if m.manage_foreign_nexthops
        && route.nexthop.family == AF_INET6
        && route.nexthop.gateway().is_some()
    {
        let mut nexthop = ndisc_nexthop_new(m, route, link)?;
        if nexthop.id > 0 || request {
            ndisc_request_nexthop(m, &mut nexthop, link)?;
            route.nexthop = RouteNextHop::default();
            route.nexthop_id = nexthop.id;
        }
    }
    route_adjust_nexthops(m, route, link);
    Ok(())
}

fn ndisc_route_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Rc<Route>,
) -> Result {
    if route_configure_handler_internal(m, message, req, route)? {
        ndisc_check_ready(m, link);
    }
    Ok(())
}

/// The metric depends on the preference, unless it is explicitly configured.
fn ndisc_set_route_preference(network: &Network, route: &mut Route, pref: u8) {
    route.pref = pref;
    if !route.priority_set {
        route.priority = match pref {
            SD_NDISC_PREFERENCE_LOW => network.ndisc_route_metric_low,
            SD_NDISC_PREFERENCE_HIGH => network.ndisc_route_metric_high,
            _ => network.ndisc_route_metric_medium,
        };
    }
}

/// How many there will be: those that are being removed do not count, those that are only requested do.
fn ndisc_route_count(m: &Manager, link: &Rc<Link>) -> usize {
    let requested = |req: &&Rc<Request>| {
        req.link().is_some_and(|l| Rc::ptr_eq(l, link))
            && request_get_route(req).is_some_and(|route| {
                is_ours(&**route) && !route_get(m, route).is_some_and(|existing| existing.exists())
            })
    };
    ndisc_routes(m, link).iter().filter(|r| r.exists()).count()
        + m.request_queue.iter().filter(requested).count()
}

/// See [`ndisc_route_count`].
fn ndisc_address_count(m: &Manager, link: &Rc<Link>) -> usize {
    let requested = |req: &&Rc<Request>| match &req.object {
        RequestObject::Address(address) => {
            req.link().is_some_and(|l| Rc::ptr_eq(l, link))
                && is_ours(&**address)
                && !address_get(link, address).is_some_and(|existing| existing.exists())
        }
        _ => false,
    };
    ndisc_addresses(link).iter().filter(|a| a.exists()).count()
        + m.request_queue.iter().filter(requested).count()
}

/// If the user configured the preference, and not a router, then only that one.
fn preferences(route: &Route) -> Vec<u8> {
    let all = [
        SD_NDISC_PREFERENCE_LOW,
        SD_NDISC_PREFERENCE_MEDIUM,
        SD_NDISC_PREFERENCE_HIGH,
    ];
    all.into_iter()
        .filter(|pref| !route.pref_set || *pref == route.pref)
        .collect()
}

/// Removes what is in the way of the route. Returns false if that is static.
fn ndisc_remove_conflicting_routes(
    m: &mut Manager,
    network: &Network,
    route: &mut Route,
    link: &Rc<Link>,
) -> Result<bool> {
    let original = route.pref;
    for pref in preferences(route) {
        // The request comes first, since it may change the source of the existing route.
        for requested in [true, false] {
            ndisc_set_route_preference(network, route, pref);
            let existing = if requested {
                route_get_request(m, route)
                    .as_deref()
                    .and_then(request_get_route)
                    .cloned()
            } else {
                route_get(m, route)
            };
            ndisc_set_route_preference(network, route, original);

            let Some(existing) = existing.filter(|existing| !route_can_update(m, existing, route))
            else {
                continue;
            };
            let what = if requested {
                "a pending route request that conflicts with new request"
            } else {
                "an existing route that conflicts with new route"
            };
            if existing.source.get() == NetworkConfigSource::Static {
                log_link_debug!(
                    link,
                    "Found {what} based on a received RA, ignoring request."
                );
                return Ok(false);
            }
            let verb = if requested { "cancelling" } else { "removing" };
            log_link_debug!(link, "Found {what} based on a received RA, {verb}.");
            // Not `route` itself, or else routes would be removed needlessly.
            route_remove_and_cancel(m, &existing)?;
        }
    }
    Ok(true)
}

/// Returns false if the route is refused, because there are too many or a static one is in the way.
fn ndisc_request_route(m: &mut Manager, route: &mut Route, link: &Rc<Link>) -> Result<bool> {
    let network = link.network().ok_or(Errno::EINVAL)?;
    route_metric_set(
        route.metric.get_mut(),
        RTAX_QUICKACK,
        network.ndisc_quickack.into(),
    );
    ndisc_set_route_nexthop(m, route, link, /* request= */ true)?;
    let pref = route.pref;
    ndisc_set_route_preference(&network, route, pref);

    // This has to be known before anything is removed.
    let too_many = route_get(m, route).is_none()
        && route_get_request(m, route).is_none()
        && ndisc_route_count(m, link) >= NDISC_ROUTE_MAX;
    if too_many {
        let dst = in_addr_prefix_to_string(route.dst, route.dst_prefixlen.into());
        log_link_debug!(
            link,
            "Too many NDisc routes per link ({NDISC_ROUTE_MAX}), ignoring route {dst}."
        );
    }
    if too_many || !ndisc_remove_conflicting_routes(m, &network, route, link)? {
        // It may have been requested above, only for this route.
        let _ = ndisc_remove_unused_nexthop_by_id(m, link, route.nexthop_id);
        return Ok(false);
    }

    let is_new = route_get(m, route).is_none();
    if link_request_route(
        m,
        link,
        route,
        Some(&link.ndisc_messages),
        Some(ndisc_route_handler),
    )? && is_new
    {
        link.ndisc_configured.set(false);
    }
    Ok(true)
}

fn ndisc_route_prepare(route: &mut Route, link: &Link) {
    route.source.set(NetworkConfigSource::NDisc);
    if !route.table_set {
        route.table = link_get_ndisc_route_table(link);
    }
}

fn ndisc_router_route_prepare(route: &mut Route, link: &Link, rt: &NDiscRouter) -> Result {
    ndisc_route_prepare(route, link);
    if !route.protocol_set {
        route.protocol = RTPROT_RA;
    }
    route.provider.set(Some(rt.get_sender_address()?.into()));
    Ok(())
}

fn ndisc_request_router_route(
    m: &mut Manager,
    route: &mut Route,
    link: &Rc<Link>,
    rt: &NDiscRouter,
) -> Result<bool> {
    ndisc_router_route_prepare(route, link, rt)?;
    ndisc_request_route(m, route, link)
}

fn ndisc_remove_route(m: &mut Manager, route: &mut Route, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    ndisc_set_route_nexthop(m, route, link, /* request= */ false)?;

    let mut ret = Ok(());
    for pref in preferences(route) {
        ndisc_set_route_preference(&network, route, pref);

        // A static route may be the same. The request comes first, since it may change the source of the existing route.
        let requested = route_get_request(m, route)
            .as_deref()
            .and_then(request_get_route)
            .cloned();
        if let Some(requested) = requested {
            if requested.source.get() == NetworkConfigSource::Static {
                continue;
            }
            let r = route_remove_and_cancel(m, &requested);
            ret = ret.and(r);
        }
        if let Some(existing) =
            route_get(m, route).filter(|r| r.source.get() != NetworkConfigSource::Static)
        {
            let r = route_remove_and_cancel(m, &existing);
            ret = ret.and(r);
        }
    }
    let r = ndisc_remove_unused_nexthop_by_id(m, link, route.nexthop_id);
    ret.and(r)
}

fn ndisc_remove_router_route(
    m: &mut Manager,
    route: &mut Route,
    link: &Rc<Link>,
    rt: &NDiscRouter,
) -> Result {
    ndisc_router_route_prepare(route, link, rt)?;
    ndisc_remove_route(m, route, link)
}

fn ndisc_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _req: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)? {
        ndisc_check_ready(m, link);
    }
    Ok(())
}

fn ndisc_request_address(m: &mut Manager, address: &Address, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    address.source.set(NetworkConfigSource::NDisc);
    address.netlabel.replace(network.ndisc_netlabel.clone());

    let existing = address_get_harder(m, link, address);
    let conflicting = existing
        .as_ref()
        .filter(|existing| !address_can_update(link, existing, address));
    let is_new = existing.is_none() || conflicting.is_some();
    let to_string = |a: &Address| in_addr_prefix_to_string(a.in_addr, a.prefixlen.get().into());

    if let Some(conflicting) = conflicting.filter(|a| a.source.get() != NetworkConfigSource::Dhcp6)
    {
        log_link_debug!(
            link,
            "Conflicting address {} exists, ignoring request.",
            to_string(conflicting)
        );
        return Ok(());
    }
    // This has to be known before the address from DHCPv6 is removed, or else there would be neither.
    if is_new && ndisc_address_count(m, link) >= NDISC_ADDRESS_MAX {
        let a = in_addr_to_string(address.in_addr);
        log_link_debug!(
            link,
            "Too many NDisc addresses per link ({NDISC_ADDRESS_MAX}), ignoring address {a}."
        );
        return Ok(());
    }
    if let Some(conflicting) = conflicting {
        log_link_debug!(
            link,
            "Conflicting DHCPv6 address {} exists, removing.",
            to_string(conflicting)
        );
        address_remove(m, conflicting, link)?;
    }

    if link_request_address(
        m,
        link,
        address,
        Some(&link.ndisc_messages),
        Some(ndisc_address_handler),
    )? && is_new
    {
        link.ndisc_configured.set(false);
    }
    Ok(())
}

/// Complains if the RA does not have what it has to have by now.
fn get<T>(link: &Link, what: &str, r: Result<T>) -> Result<T> {
    r.map_err(|e| log_link_warning_errno!(link, e, "Failed to get {what}"))
}

/// Tries another address if there is one, after somebody else has turned out to use this one.
pub fn ndisc_reconfigure_address(
    m: &mut Manager,
    address: &Rc<Address>,
    link: &Rc<Link>,
) -> Result {
    let mut address = address_dup(address);
    if !regenerate_address(&mut address, link)? {
        return Ok(());
    }
    ndisc_request_address(m, &address, link)?;

    if !link.ndisc_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
    }
    link_check_ready(m, link);
    Ok(())
}

fn via(gateway: Ipv6Addr) -> RouteNextHop {
    RouteNextHop {
        family: AF_INET6,
        gw: Some(gateway.into()),
        ..RouteNextHop::default()
    }
}

fn ndisc_redirect_route_new(rd: &NDiscRedirect) -> Result<Route> {
    let (gateway, destination) = (rd.get_target_address(), rd.get_destination_address());
    Ok(Route {
        family: AF_INET6,
        // Equal ones mean that the destination is on the link.
        nexthop: if gateway == destination {
            RouteNextHop::default()
        } else {
            via(gateway)
        },
        dst: destination.into(),
        dst_prefixlen: 128,
        protocol: RTPROT_REDIRECT,
        provider: Cell::new(Some(rd.get_sender_address()?.into())),
        ..Route::default()
    })
}

fn ndisc_remove_redirect_route(m: &mut Manager, link: &Rc<Link>, rd: &NDiscRedirect) -> Result {
    let mut route = ndisc_redirect_route_new(rd)?;
    ndisc_route_prepare(&mut route, link);
    ndisc_remove_route(m, &mut route, link)
}

/// Forgets what there was for the destination, and removes the route unless the new one is the same.
fn ndisc_redirect_drop_conflict(m: &mut Manager, link: &Rc<Link>, rd: &NDiscRedirect) -> Result {
    let existing = link
        .ndisc_redirects
        .borrow_mut()
        .swap_remove(&rd.get_destination_address());
    match existing {
        Some(existing) if existing.get_target_address() != rd.get_target_address() => {
            ndisc_remove_redirect_route(m, link, &existing)
        }
        _ => Ok(()),
    }
}

/// RFC 4861 section 8.1: the source of the Redirect is the current first-hop router for the destination.
fn ndisc_redirect_verify_sender(link: &Link, rd: &NDiscRedirect) -> Result<bool> {
    // The route gets the lifetime of the sender, so we must have an RA from it.
    let sender = rd.get_sender_address()?;
    let routers = link.ndisc_routers_by_sender.borrow();
    let Some(router) = routers.get(&sender) else {
        return Ok(false);
    };

    if let Some(existing) = link
        .ndisc_redirects
        .borrow()
        .get(&rd.get_destination_address())
    {
        let target = existing.get_target_address();
        if sender == target {
            return Ok(true);
        }
        // The RFC does not say so, but if the destination is on the link, only the default router can tell that it is not anymore.
        if target != existing.get_destination_address() {
            return Ok(false);
        }
    }

    // It has to be one of those with the highest preference.
    let rank = |rt: &NDiscRouter| match rt.get_preference() {
        SD_NDISC_PREFERENCE_HIGH => 2,
        SD_NDISC_PREFERENCE_LOW => 0,
        _ => 1,
    };
    Ok(routers.values().all(|rt| rank(rt) <= rank(router)))
}

fn ndisc_redirect_handler(m: &mut Manager, link: &Rc<Link>, rd: &Rc<NDiscRedirect>) -> Result {
    if !link.network().is_some_and(|n| n.ndisc_use_redirect) {
        return Ok(());
    }

    let now = m.event_loop().now(CLOCK_BOOTTIME);
    ndisc_drop_outdated(m, link, now)?;
    if !ndisc_redirect_verify_sender(link, rd)? {
        return Ok(());
    }
    ndisc_redirect_drop_conflict(m, link, rd)?;

    let destination = rd.get_destination_address();
    if link.ndisc_redirects.borrow().len() >= NDISC_REDIRECT_MAX {
        let dest = in_addr_to_string(destination.into());
        log_link_debug!(
            link,
            "Too many NDisc redirects per link ({NDISC_REDIRECT_MAX}), ignoring redirect for {dest}."
        );
        return Ok(());
    }
    link.ndisc_redirects
        .borrow_mut()
        .insert(destination, Rc::clone(rd));

    let mut route = ndisc_redirect_route_new(rd)?;
    let router = link
        .ndisc_routers_by_sender
        .borrow()
        .get(&rd.get_sender_address()?)
        .cloned();
    let router = router.ok_or(Errno::EADDRNOTAVAIL)?;
    route
        .lifetime_usec
        .set(router.get_lifetime_timestamp(CLOCK_BOOTTIME)?);
    ndisc_route_prepare(&mut route, link);
    if !ndisc_request_route(m, &mut route, link)? {
        link.ndisc_redirects.borrow_mut().swap_remove(&destination);
    }

    // If the route was refused, its nexthop may have made the link unconfigured, and there is no reply that would change that.
    ndisc_check_ready(m, link);
    Ok(())
}

/// Those from or to the router, or all of them.
fn ndisc_drop_redirect(m: &mut Manager, link: &Rc<Link>, router: Option<Ipv6Addr>) -> Result {
    let concerns = |rd: &NDiscRedirect| {
        router.is_none_or(|router| {
            rd.get_sender_address() == Ok(router) || rd.get_target_address() == router
        })
    };
    let redirects: Vec<_> = link
        .ndisc_redirects
        .borrow()
        .values()
        .filter(|rd| concerns(rd))
        .cloned()
        .collect();

    let mut ret = Ok(());
    for rd in redirects {
        let r = ndisc_remove_redirect_route(m, link, &rd).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to remove redirect route, ignoring")
        });
        ret = ret.and(r);
        link.ndisc_redirects
            .borrow_mut()
            .swap_remove(&rd.get_destination_address());
    }
    ret
}

/// The routes with `Gateway=_ipv6ra`, through this router.
fn semi_static_routes(network: &Network, gateway: Ipv6Addr) -> Vec<Route> {
    let through_gateway = |route: &Rc<Route>| {
        let mut route = route_dup(route, None);
        route.nexthop.gw = Some(gateway.into());
        route
    };
    network
        .routes_by_section
        .values()
        .filter(|r| is_ours(&***r))
        .map(through_gateway)
        .collect()
}

fn ndisc_router_drop_default(m: &mut Manager, link: &Rc<Link>, rt: &NDiscRouter) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let gateway = get(link, "router address from RA", rt.get_sender_address())?;

    let mut route = Route {
        family: AF_INET6,
        nexthop: via(gateway),
        ..Route::default()
    };
    ndisc_remove_router_route(m, &mut route, link, rt).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to remove the default gateway configured by RA"
        )
    })?;

    for mut route in semi_static_routes(&network, gateway) {
        ndisc_remove_router_route(m, &mut route, link, rt).map_err(|e| {
            log_link_warning_errno!(link, e, "Could not remove semi-static gateway")
        })?;
    }
    Ok(())
}

fn ndisc_router_process_default(m: &mut Manager, link: &Rc<Link>, rt: &NDiscRouter) -> Result {
    // Then it should not be used as default gateway.
    if rt.get_lifetime() == 0 {
        return ndisc_router_drop_default(m, link, rt);
    }
    let network = link.network().ok_or(Errno::EINVAL)?;
    if !network.ndisc_use_gateway && network.routes_by_section.is_empty() {
        return Ok(());
    }

    let lifetime_usec = get(
        link,
        "gateway lifetime from RA",
        rt.get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    let gateway = get(link, "gateway address from RA", rt.get_sender_address())?;
    // It is not remembered if there are too many.
    if !link.ndisc_routers_by_sender.borrow().contains_key(&gateway) {
        return Ok(());
    }
    let preference = rt.get_preference();

    if network.ndisc_use_gateway {
        let mut route = Route {
            family: AF_INET6,
            pref: preference,
            nexthop: via(gateway),
            lifetime_usec: Cell::new(lifetime_usec),
            ..Route::default()
        };
        ndisc_request_router_route(m, &mut route, link, rt)
            .map_err(|e| log_link_warning_errno!(link, e, "Could not request default route"))?;
    }
    for mut route in semi_static_routes(&network, gateway) {
        if !route.pref_set {
            route.pref = preference;
        }
        route.lifetime_usec.set(lifetime_usec);
        ndisc_request_router_route(m, &mut route, link, rt)
            .map_err(|e| log_link_warning_errno!(link, e, "Could not request gateway"))?;
    }
    Ok(())
}

fn ndisc_update_router_address(link: &Link, original: Ipv6Addr, current: Ipv6Addr) {
    let mut routers = link.ndisc_routers_by_sender.borrow_mut();
    // If there is an RA from the new address already, then the old one is of no use anymore.
    if let Some(rt) = routers.remove(&original)
        && !routers.contains_key(&current)
    {
        rt.set_sender_address(Some(current));
        routers.insert(current, rt);
    }
}

fn ndisc_drop_routers(m: &mut Manager, link: &Rc<Link>, timestamp_usec: Usec) -> Result {
    let mut ret = Ok(());
    let routers: Vec<_> = link
        .ndisc_routers_by_sender
        .borrow()
        .iter()
        .map(|(a, rt)| (*a, Rc::clone(rt)))
        .collect();
    for (router, rt) in routers {
        let r = match rt.get_lifetime_timestamp(CLOCK_BOOTTIME) {
            Ok(lifetime_usec) if lifetime_usec > timestamp_usec => continue,
            Ok(_) => {
                let r = ndisc_drop_redirect(m, link, Some(router));
                link.ndisc_routers_by_sender.borrow_mut().remove(&router);
                r
            }
            Err(e) => Err(e),
        };
        ret = ret.and(r);
    }
    ret
}

/// Only if it has a lifetime.
fn ndisc_remember_router(link: &Link, router: Ipv6Addr, rt: &Rc<NDiscRouter>) {
    let mut routers = link.ndisc_routers_by_sender.borrow_mut();
    routers.remove(&router);
    if rt.get_lifetime() == 0 {
        return;
    }
    if routers.len() >= NDISC_ROUTER_MAX {
        let router = in_addr_to_string(router.into());
        log_link_debug!(
            link,
            "Too many routers remembered per link ({NDISC_ROUTER_MAX}), ignoring RA from {router}."
        );
        return;
    }
    routers.insert(router, Rc::clone(rt));
}

/// Sets a time in milliseconds for neighbors. The null value means "not specified" in RAs, and must not be set, see RFC 4861
/// section 6.3.4.
fn ndisc_set_neighbor_time(m: &mut Manager, link: &Link, usec: Usec, property: &str, name: &str) {
    if !timestamp_is_set(usec) {
        return;
    }
    let msec = usec.div_ceil(USEC_PER_MSEC);
    if msec > u32::MAX.into() {
        log_link_debug!(
            link,
            "Failed to get {name} time from RA - out of range ({msec}), ignoring"
        );
        return;
    }
    let (ifname, shadow) = (link.ifname(), Some(&mut m.sysctl_shadow));
    if let Err(e) = sysctl_write_ip_neighbor_property(
        AF_INET6,
        Some(&ifname),
        property,
        &msec.to_string(),
        shadow,
    ) {
        log_link_warning_errno!(
            link,
            e,
            "Failed to apply neighbor {name} time ({msec}), ignoring"
        );
    }
}

fn ndisc_router_process_hop_limit(m: &mut Manager, link: &Link, rt: &NDiscRouter) {
    // Again, null is no value.
    let hop_limit = rt.get_hop_limit();
    if hop_limit == 0 {
        return;
    }
    let (ifname, shadow) = (link.ifname(), Some(&mut m.sysctl_shadow));
    if let Err(e) = sysctl_write_ip_property(
        AF_INET6,
        Some(&ifname),
        "hop_limit",
        &hop_limit.to_string(),
        shadow,
    ) {
        log_link_warning_errno!(link, e, "Failed to apply hop_limit ({hop_limit}), ignoring");
    }
}

fn ndisc_router_process_mtu(m: &mut Manager, link: &Rc<Link>, rt: &NDiscRouter) -> Result {
    match rt.get_mtu() {
        Ok(mtu) => {
            link.ndisc_mtu.set(mtu);
            let _ = link_set_ipv6_mtu(m, link, LOG_DEBUG);
            Ok(())
        }
        Err(Errno::ENODATA) => Ok(()),
        Err(e) => Err(log_link_warning_errno!(
            link,
            e,
            "Failed to get MTU from RA"
        )),
    }
}

/// RFC 4862 section 5.5.3 (e): without authentication, which we do not support, a router can shorten the lifetime of an address to 2
/// hours, but not more. The RFC does not say what the remaining lifetime of an address is that is not assigned yet. If it was zero,
/// then the conformance test v6LC.3.2.5 Part C would fail, so there is no limit then.
fn ndisc_address_set_lifetime(address: &Address, link: &Link, rt: &NDiscRouter) -> Result {
    address
        .lifetime_valid_usec
        .set(rt.prefix_get_valid_lifetime_timestamp(CLOCK_BOOTTIME)?);
    address
        .lifetime_preferred_usec
        .set(rt.prefix_get_preferred_lifetime_timestamp(CLOCK_BOOTTIME)?);
    if rt.prefix_get_valid_lifetime()? > 2 * USEC_PER_HOUR {
        return Ok(());
    }

    let Some(existing) = address_get(link, address).filter(|a| is_ours(&**a)) else {
        return Ok(());
    };
    let remaining = existing.lifetime_valid_usec.get();
    if address.lifetime_valid_usec.get() <= remaining {
        let least = rt
            .get_timestamp(CLOCK_BOOTTIME)?
            .saturating_add(2 * USEC_PER_HOUR);
        address.lifetime_valid_usec.set(remaining.min(least));
    }
    Ok(())
}

fn ndisc_router_process_autonomous_prefix(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
) -> Result {
    if !link
        .network()
        .is_some_and(|n| n.ndisc_use_autonomous_prefix)
    {
        return Ok(());
    }

    let router = get(link, "router address", rt.get_sender_address())?;
    let prefix = get(link, "prefix address", rt.prefix_get_address())?;
    let prefixlen = get(link, "prefix length", rt.prefix_get_prefixlen())?;
    if prefixlen > 64 {
        let prefix = in_addr_prefix_to_string(prefix.into(), prefixlen.into());
        log_link_debug!(
            link,
            "Prefix is longer than 64, ignoring autonomous prefix {prefix}."
        );
        return Ok(());
    }

    let valid = get(
        link,
        "prefix valid lifetime",
        rt.prefix_get_valid_lifetime(),
    )?;
    let preferred = get(
        link,
        "prefix preferred lifetime",
        rt.prefix_get_preferred_lifetime(),
    )?;
    // RFC 4862 section 5.5.3 (c) says to do this silently.
    if preferred > valid {
        return Ok(());
    }

    let tokens_by_address = ndisc_generate_addresses(link, prefix, prefixlen)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to generate SLAAC addresses"))?;
    for (a, token) in tokens_by_address {
        let address = Address {
            provider: Cell::new(Some(router.into())),
            flags: Cell::new(IFA_F_NOPREFIXROUTE | IFA_F_MANAGETEMPADDR),
            token: RefCell::new(Some(token)),
            ..Address::new(a.into(), prefixlen)
        };
        ndisc_address_set_lifetime(&address, link, rt).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to set lifetime of SLAAC address")
        })?;
        ndisc_request_address(m, &address, link)
            .map_err(|e| log_link_warning_errno!(link, e, "Could not request SLAAC address"))?;
    }
    Ok(())
}

fn ndisc_router_process_onlink_prefix(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
) -> Result {
    if !link.network().is_some_and(|n| n.ndisc_use_onlink_prefix) {
        return Ok(());
    }

    let lifetime_usec = get(
        link,
        "prefix lifetime",
        rt.prefix_get_valid_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    let prefix = get(link, "prefix address", rt.prefix_get_address())?;
    let prefixlen = get(link, "prefix length", rt.prefix_get_prefixlen())?;

    let mut route = Route {
        family: AF_INET6,
        dst: prefix.into(),
        dst_prefixlen: prefixlen,
        // The option has none of its own.
        pref: rt.get_preference(),
        lifetime_usec: Cell::new(lifetime_usec),
        ..Route::default()
    };
    // RFC 4861 section 6.3.4
    if lifetime_usec == 0 {
        ndisc_remove_router_route(m, &mut route, link, rt)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to remove prefix route"))
    } else {
        ndisc_request_router_route(m, &mut route, link, rt)
            .map(drop)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to request prefix route"))
    }
}

/// `what` is "Prefix", or "Route prefix".
fn ndisc_prefix_is_filtered(
    link: &Link,
    what: &str,
    prefix: Ipv6Addr,
    prefixlen: u8,
    allow_list: &IndexSet<InAddrPrefix>,
    deny_list: &IndexSet<InAddrPrefix>,
) -> bool {
    let filtered = address_is_filtered(prefix.into(), prefixlen, allow_list, deny_list);
    if filtered {
        let prefix = in_addr_prefix_to_string(prefix.into(), prefixlen.into());
        let why = if allow_list.is_empty() {
            "in deny list"
        } else {
            "not in allow list"
        };
        log_link_debug!(link, "{what} '{prefix}' is {why}, ignoring.");
    }
    filtered
}

fn ndisc_router_process_prefix(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let lifetime_usec = get(link, "prefix lifetime", rt.prefix_get_valid_lifetime())?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(());
    }

    let prefix = get(link, "prefix address", rt.prefix_get_address())?;
    // RFC 4861 section 4.6.2
    if in6_addr_is_link_local(prefix) {
        log_link_debug!(link, "Received link-local prefix, ignoring prefix.");
        return Ok(());
    }
    let prefixlen = get(link, "prefix length", rt.prefix_get_prefixlen())?;
    let (allowed, denied) = (
        &network.ndisc_allow_listed_prefix,
        &network.ndisc_deny_listed_prefix,
    );
    if ndisc_prefix_is_filtered(link, "Prefix", prefix, prefixlen, allowed, denied) {
        return Ok(());
    }

    let flags = get(link, "RA prefix flags", rt.prefix_get_flags())?;
    if flags & ND_OPT_PI_FLAG_ONLINK != 0 {
        ndisc_router_process_onlink_prefix(m, link, rt)?;
    }
    if flags & ND_OPT_PI_FLAG_AUTO != 0 {
        ndisc_router_process_autonomous_prefix(m, link, rt)?;
    }
    Ok(())
}

fn ndisc_router_process_route(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    if !network.ndisc_use_route_prefix {
        return Ok(());
    }
    let lifetime_usec = get(
        link,
        "route lifetime from RA",
        rt.route_get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(());
    }

    let dst = get(link, "route destination address", rt.route_get_address())?;
    let prefixlen = get(link, "route prefix length", rt.route_get_prefixlen())?;
    let (allowed, denied) = (
        &network.ndisc_allow_listed_route_prefix,
        &network.ndisc_deny_listed_route_prefix,
    );
    if ndisc_prefix_is_filtered(link, "Route prefix", dst, prefixlen, allowed, denied) {
        return Ok(());
    }

    let gateway = get(link, "gateway address from RA", rt.get_sender_address())?;
    if link_get_address(link, gateway.into()).is_some() {
        let gateway = in_addr_to_string(gateway.into());
        log_link_debug!(
            link,
            "Advertised route gateway {gateway} is local to the link, ignoring route"
        );
        return Ok(());
    }
    let preference = get(link, "router preference from RA", rt.route_get_preference())?;

    let mut route = Route {
        family: AF_INET6,
        pref: preference,
        nexthop: via(gateway),
        dst: dst.into(),
        dst_prefixlen: prefixlen,
        lifetime_usec: Cell::new(lifetime_usec),
        ..Route::default()
    };
    if lifetime_usec != 0 {
        ndisc_request_router_route(m, &mut route, link, rt)
            .map(drop)
            .map_err(|e| log_link_warning_errno!(link, e, "Could not request additional route"))
    } else {
        ndisc_remove_router_route(m, &mut route, link, rt).map_err(|e| {
            log_link_warning_errno!(
                link,
                e,
                "Could not remove additional route with zero lifetime"
            )
        })
    }
}

/// Entries without a lifetime are to be forgotten. `what` is "RDNSS" or "DNSSL".
fn ndisc_update_dns<T: Eq + Hash>(
    m: &mut Manager,
    link: &Rc<Link>,
    set: &AnnouncedSet<T>,
    entries: impl Iterator<Item = Announced<T>>,
    max: usize,
    what: &str,
) {
    let (mut updated, mut too_many) = (false, false);
    for entry in entries {
        if entry.lifetime_usec == 0 {
            forget(set, &entry);
            updated = true;
            continue;
        }
        match remember(set, entry, max) {
            Remembered::New => updated = true,
            Remembered::Renewed => {}
            Remembered::TooMany => too_many = true,
        }
    }
    if too_many {
        log_link_warning!(
            link,
            "Too many {what} records per link. Only first {max} records will be used."
        );
    }
    if updated {
        link_dirty(m, link);
    }
}

fn ndisc_router_process_rdnss(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result {
    if !link_get_use_dns(link, NetworkConfigSource::NDisc) {
        return Ok(());
    }
    let router = get(link, "router address from RA", rt.get_sender_address())?;
    let lifetime_usec = get(
        link,
        "RDNSS lifetime",
        rt.rdnss_get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(());
    }
    let addresses = get(link, "RDNSS addresses", rt.rdnss_get_addresses())?;
    let entries = addresses.iter().map(|a| Announced {
        router,
        lifetime_usec,
        data: *a,
    });
    ndisc_update_dns(
        m,
        link,
        &link.ndisc_rdnss,
        entries,
        NDISC_RDNSS_MAX,
        "RDNSS",
    );
    Ok(())
}

fn ndisc_router_process_dnssl(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result {
    if link_get_use_domains(m, link, NetworkConfigSource::NDisc) == UseDomains::No {
        return Ok(());
    }
    let router = get(link, "router address from RA", rt.get_sender_address())?;
    let lifetime_usec = get(
        link,
        "DNSSL lifetime",
        rt.dnssl_get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(());
    }
    let domains = get(link, "DNSSL addresses", rt.dnssl_get_domains())?;
    let entries = domains.iter().map(|d| Announced {
        router,
        lifetime_usec,
        data: d.clone(),
    });
    ndisc_update_dns(
        m,
        link,
        &link.ndisc_dnssl,
        entries,
        NDISC_DNSSL_MAX,
        "DNSSL",
    );
    Ok(())
}

/// Returns whether the portal is used.
fn ndisc_router_process_captive_portal(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result<bool> {
    if !link.network().is_some_and(|n| n.ndisc_use_captive_portal) {
        return Ok(false);
    }
    let router = get(link, "router address from RA", rt.get_sender_address())?;
    // RFC 4861 section 4.2 says that this lifetime is only for the default gateway, but the option has none.
    let lifetime_usec = get(
        link,
        "lifetime of RA message",
        rt.get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(false);
    }
    let uri = get(link, "captive portal from RA", rt.get_captive_portal())?;

    let portals = &link.ndisc_captive_portals;
    let entry = Announced {
        router,
        lifetime_usec,
        data: uri.to_owned(),
    };
    if lifetime_usec == 0 {
        forget(portals, &entry);
        return Ok(false);
    }
    if portals.borrow().len() >= NDISC_CAPTIVE_PORTAL_MAX && !portals.borrow().contains(&entry) {
        let first_to_expire = portals
            .borrow()
            .iter()
            .min_by_key(|p| p.lifetime_usec)
            .cloned();
        if let Some(p) = first_to_expire {
            forget(portals, &p);
        }
    }
    if matches!(
        remember(portals, entry, NDISC_CAPTIVE_PORTAL_MAX),
        Remembered::New
    ) {
        link_dirty(m, link);
    }
    Ok(true)
}

fn ndisc_router_process_pref64(link: &Link, rt: &NDiscRouter, zero_lifetime: bool) -> Result {
    if !link.network().is_some_and(|n| n.ndisc_use_pref64) {
        return Ok(());
    }
    let router = get(link, "router address from RA", rt.get_sender_address())?;
    let prefix = get(link, "pref64 prefix", rt.prefix64_get_prefix())?;
    let prefixlen = get(link, "pref64 prefix length", rt.prefix64_get_prefixlen())?;
    let lifetime_usec = get(
        link,
        "pref64 prefix lifetime",
        rt.prefix64_get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(());
    }

    let entry = Announced {
        router,
        lifetime_usec,
        data: (prefixlen, prefix),
    };
    if lifetime_usec == 0 {
        forget(&link.ndisc_pref64, &entry);
    } else if matches!(
        remember(&link.ndisc_pref64, entry, NDISC_PREF64_MAX),
        Remembered::TooMany
    ) {
        log_link_debug!(
            link,
            "Too many PREF64 records received. Only first {NDISC_PREF64_MAX} records will be used."
        );
    }
    Ok(())
}

fn ndisc_router_process_encrypted_dns(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result {
    if !link_get_use_dnr(link, NetworkConfigSource::NDisc) {
        return Ok(());
    }
    let router = get(link, "gateway address from RA", rt.get_sender_address())?;
    let lifetime_usec = get(
        link,
        "lifetime of RA message",
        rt.encrypted_dns_get_lifetime_timestamp(CLOCK_BOOTTIME),
    )?;
    if (lifetime_usec == 0) != zero_lifetime {
        return Ok(());
    }
    let resolver = get(
        link,
        "encrypted dns resolvers",
        rt.encrypted_dns_get_resolver(),
    )?;

    let entry = Announced {
        router,
        lifetime_usec,
        data: resolver.clone(),
    };
    let updated = if lifetime_usec == 0 {
        forget(&link.ndisc_dnr, &entry)
    } else {
        match remember(&link.ndisc_dnr, entry, NDISC_ENCRYPTED_DNS_MAX) {
            Remembered::New => true,
            Remembered::Renewed => false,
            Remembered::TooMany => {
                log_link_warning!(
                    link,
                    "Too many Encrypted DNS records received. Only first {NDISC_ENCRYPTED_DNS_MAX} records will be used."
                );
                false
            }
        }
    };
    if updated {
        link_dirty(m, link);
    }
    Ok(())
}

/// Only options with or without a lifetime. The latter have to come first.
fn ndisc_router_process_options(
    m: &mut Manager,
    link: &Rc<Link>,
    rt: &NDiscRouter,
    zero_lifetime: bool,
) -> Result {
    let mut n_captive_portal = 0;
    let mut more = rt.option_rewind();
    while more {
        let option_type = get(link, "RA option type", rt.option_get_type())?;
        let r = match option_type {
            SD_NDISC_OPTION_PREFIX_INFORMATION => {
                ndisc_router_process_prefix(m, link, rt, zero_lifetime)
            }
            SD_NDISC_OPTION_ROUTE_INFORMATION => {
                ndisc_router_process_route(m, link, rt, zero_lifetime)
            }
            SD_NDISC_OPTION_RDNSS => ndisc_router_process_rdnss(m, link, rt, zero_lifetime),
            SD_NDISC_OPTION_DNSSL => ndisc_router_process_dnssl(m, link, rt, zero_lifetime),
            SD_NDISC_OPTION_CAPTIVE_PORTAL if n_captive_portal > 0 => {
                if n_captive_portal == 1 {
                    log_link_notice!(
                        link,
                        "Received RA with multiple captive portals, only using the first one."
                    );
                }
                n_captive_portal += 1;
                Ok(())
            }
            SD_NDISC_OPTION_CAPTIVE_PORTAL => {
                ndisc_router_process_captive_portal(m, link, rt, zero_lifetime)
                    .map(|used| n_captive_portal += i32::from(used))
            }
            SD_NDISC_OPTION_PREF64 => ndisc_router_process_pref64(link, rt, zero_lifetime),
            SD_NDISC_OPTION_ENCRYPTED_DNS => {
                ndisc_router_process_encrypted_dns(m, link, rt, zero_lifetime)
            }
            _ => Ok(()),
        };
        match r {
            Ok(()) | Err(Errno::EBADMSG) => {}
            Err(e) => return Err(e),
        }
        more = rt.option_next();
    }
    Ok(())
}

/// Removes what is not valid anymore. This is not quite RFC 4862, section 5.5.3 (e), but honors all lifetimes, to react better to
/// renumbering. See draft-ietf-6man-slaac-renum-02, section 4.2.
fn ndisc_drop_outdated(m: &mut Manager, link: &Rc<Link>, timestamp_usec: Usec) -> Result {
    let mut ret = ndisc_drop_routers(m, link, timestamp_usec).map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to drop outdated default router, ignoring")
    });

    for route in ndisc_routes(m, link) {
        // Those of redirects are for ndisc_drop_redirect().
        if route.protocol == RTPROT_REDIRECT || route.lifetime_usec.get() > timestamp_usec {
            continue;
        }
        let r = route_remove_and_cancel(m, &route).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to remove outdated SLAAC route, ignoring")
        });
        ret = ret.and(r);
    }
    let r = ndisc_remove_unused_nexthops(m, link);
    ret = ret.and(r);

    for address in ndisc_addresses(link)
        .iter()
        .filter(|a| a.lifetime_valid_usec.get() <= timestamp_usec)
    {
        let r = address_remove_and_cancel(m, address, link).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to remove outdated SLAAC address, ignoring")
        });
        ret = ret.and(r);
    }

    let mut updated = forget_outdated(&link.ndisc_rdnss, timestamp_usec);
    updated |= forget_outdated(&link.ndisc_dnssl, timestamp_usec);
    updated |= forget_outdated(&link.ndisc_captive_portals, timestamp_usec);
    updated |= forget_outdated(&link.ndisc_dnr, timestamp_usec);
    // These are not in the state file.
    forget_outdated(&link.ndisc_pref64, timestamp_usec);

    let r = link_request_stacked_netdevs(m, link, Some(NetDevLocalAddressType::Slaac));
    if updated {
        link_dirty(m, link);
    }
    ret.and(r)
}

fn ndisc_expire_handler(link: &Rc<Link>, m: &mut Manager) -> Result {
    let now = m.event_loop().now(CLOCK_BOOTTIME);
    let _ = ndisc_drop_outdated(m, link, now);
    let _ = ndisc_setup_expire(m, link);
    Ok(())
}

fn ndisc_setup_expire(m: &mut Manager, link: &Rc<Link>) -> Result {
    let routers = link.ndisc_routers_by_sender.borrow();
    let routers = routers
        .values()
        .filter_map(|rt| rt.get_lifetime_timestamp(CLOCK_BOOTTIME).ok())
        .min();
    let routes = ndisc_routes(m, link)
        .iter()
        .filter(|r| r.exists())
        .map(|r| r.lifetime_usec.get())
        .min();
    let addresses = ndisc_addresses(link)
        .iter()
        .filter(|a| a.exists())
        .map(|a| a.lifetime_valid_usec.get())
        .min();
    let lifetime_usec = [
        least_lifetime(&link.ndisc_rdnss),
        least_lifetime(&link.ndisc_dnssl),
        least_lifetime(&link.ndisc_captive_portals),
        least_lifetime(&link.ndisc_pref64),
        least_lifetime(&link.ndisc_dnr),
    ]
    .into_iter()
    .chain(routers)
    .chain(routes)
    .chain(addresses)
    .fold(USEC_INFINITY, Usec::min);
    if lifetime_usec == USEC_INFINITY {
        return Ok(());
    }

    let handler = weak_handler(link, ndisc_expire_handler);
    event_reset_time(
        m.event_loop(),
        &link.ndisc_expire,
        CLOCK_BOOTTIME,
        lifetime_usec,
        0,
        handler,
        0,
        "ndisc-expiration",
    )
    .map(drop)
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to update expiration timer for ndisc"))
}

fn ndisc_start_dhcp6_client(m: &mut Manager, link: &Rc<Link>, rt: &NDiscRouter) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let information_request = match network.ndisc_start_dhcp6_client {
        Ipv6AcceptRaStartDhcp6Client::No => return Ok(()),
        // Even if the flags say otherwise.
        Ipv6AcceptRaStartDhcp6Client::Always => false,
        Ipv6AcceptRaStartDhcp6Client::Yes => {
            let flags = rt.get_flags();
            let (managed, other) = (u64::from(ND_RA_FLAG_MANAGED), u64::from(ND_RA_FLAG_OTHER));
            if flags & (managed | other) == 0 {
                return Ok(());
            }
            // RFC 4861: with the former, the latter is redundant.
            flags & managed == 0
        }
    };
    dhcp6_start_on_ra(m, link, information_request).map_err(|e| {
        log_link_warning_errno!(link, e, "Could not acquire DHCPv6 lease on NDisc request")
    })?;
    log_link_debug!(link, "Acquiring DHCPv6 lease on NDisc request");
    Ok(())
}

fn ndisc_router_handler(m: &mut Manager, link: &Rc<Link>, rt: &Rc<NDiscRouter>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let router = match rt.get_sender_address() {
        Err(Errno::ENODATA) => {
            log_link_debug!(link, "Received RA without router address, ignoring.");
            return Ok(());
        }
        r => {
            r.map_err(|e| log_link_warning_errno!(link, e, "Failed to get router address from RA"))?
        }
    };
    let (allowed, denied) = (
        &network.ndisc_allow_listed_router,
        &network.ndisc_deny_listed_router,
    );
    if address_is_filtered(router.into(), 128, allowed, denied) {
        let why = if allowed.is_empty() {
            "in deny list"
        } else {
            "not in allow list"
        };
        log_link_debug!(
            link,
            "Router {} is {why}, ignoring.",
            in_addr_to_string(router.into())
        );
        return Ok(());
    }
    let timestamp_usec = match rt.get_timestamp(CLOCK_BOOTTIME) {
        Err(Errno::ENODATA) => {
            log_link_debug!(link, "Received RA without timestamp, ignoring.");
            return Ok(());
        }
        r => r?,
    };

    ndisc_drop_outdated(m, link, timestamp_usec)?;
    ndisc_remember_router(link, router, rt);
    ndisc_start_dhcp6_client(m, link, rt)?;
    if network.ndisc_use_reachable_time {
        ndisc_set_neighbor_time(
            m,
            link,
            rt.get_reachable_time(),
            "base_reachable_time_ms",
            "reachable",
        );
    }
    if network.ndisc_use_retransmission_time {
        ndisc_set_neighbor_time(
            m,
            link,
            rt.get_retransmission_time(),
            "retrans_time_ms",
            "retransmission",
        );
    }
    if network.ndisc_use_hop_limit {
        ndisc_router_process_hop_limit(m, link, rt);
    }
    if network.ndisc_use_mtu {
        ndisc_router_process_mtu(m, link, rt)?;
    }
    ndisc_router_process_options(m, link, rt, /* zero_lifetime= */ true)?;
    ndisc_router_process_default(m, link, rt)?;
    ndisc_router_process_options(m, link, rt, /* zero_lifetime= */ false)?;
    ndisc_setup_expire(m, link)?;

    if rt.get_lifetime() == 0 {
        let _ = ndisc_drop_redirect(m, link, Some(router));
    }

    if link.ndisc_messages.get() == 0 {
        link.ndisc_configured.set(true);
    } else {
        log_link_debug!(link, "Setting SLAAC addresses and router.");
    }
    if !link.ndisc_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
    }
    link_check_ready(m, link);
    Ok(())
}

/// The node may have been a router, but is not anymore. What the options of its RAs said stays.
fn ndisc_neighbor_handle_non_router_message(
    m: &mut Manager,
    link: &Rc<Link>,
    na: &NDiscNeighbor,
) -> Result {
    let address = match na.get_target_address() {
        Err(Errno::ENODATA) => return Ok(()),
        r => r?,
    };
    let ret = ndisc_drop_redirect(m, link, Some(address));
    let rt = link.ndisc_routers_by_sender.borrow_mut().remove(&address);
    let r = rt.map_or(Ok(()), |rt| ndisc_router_drop_default(m, link, &rt));
    ret.and(r)
}

/// If the address of the router has changed, everything that is from it is from the new address then.
fn ndisc_neighbor_handle_router_message(m: &Manager, link: &Link, na: &NDiscNeighbor) -> Result {
    let (current, original) = match (na.get_sender_address(), na.get_target_address()) {
        (Err(Errno::ENODATA), _) | (Ok(_), Err(Errno::ENODATA)) => return Ok(()),
        (current, original) => (current?, original?),
    };
    if current == original {
        return Ok(());
    }

    ndisc_update_router_address(link, original, current);
    for rd in link.ndisc_redirects.borrow().values() {
        if rd.get_sender_address()? == original {
            rd.set_sender_address(Some(current));
        }
    }

    let (from, to) = (Some(IpAddr::V6(original)), Some(IpAddr::V6(current)));
    for route in ndisc_routes(m, link)
        .iter()
        .filter(|r| r.provider.get() == from)
    {
        route.provider.set(to);
    }
    for address in ndisc_addresses(link)
        .iter()
        .filter(|a| a.provider.get() == from)
    {
        address.provider.set(to);
    }
    change_router(&link.ndisc_rdnss, original, current);
    change_router(&link.ndisc_dnssl, original, current);
    change_router(&link.ndisc_captive_portals, original, current);
    change_router(&link.ndisc_pref64, original, current);
    change_router(&link.ndisc_dnr, original, current);
    Ok(())
}

fn ndisc_handler(m: &mut Manager, event: &NDiscEvent, link: &Rc<Link>) {
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return;
    }
    let r = match event {
        NDiscEvent::Router(rt) => ndisc_router_handler(m, link, rt),
        NDiscEvent::Neighbor(na) if na.is_router() => {
            ndisc_neighbor_handle_router_message(m, link, na)
        }
        NDiscEvent::Neighbor(na) => ndisc_neighbor_handle_non_router_message(m, link, na),
        NDiscEvent::Redirect(rd) => ndisc_redirect_handler(m, link, rd).inspect_err(|e| {
            if *e != Errno::EBADMSG {
                log_link_warning_errno!(link, e, "Failed to process Redirect message");
            }
        }),
        NDiscEvent::Timeout => {
            log_link_debug!(link, "NDisc handler get timeout event");
            if link.ndisc_messages.get() == 0 {
                link.ndisc_configured.set(true);
                link_check_ready(m, link);
            }
            Ok(())
        }
    };
    if r.is_err_and(|e| e != Errno::EBADMSG) {
        link_enter_failed(m, link);
    }
}

fn ndisc_configure(m: &Manager, link: &Rc<Link>) -> Result {
    if !link_ndisc_enabled(m, link) {
        return Ok(());
    }
    if link.ndisc.borrow().is_some() {
        return Err(Errno::EBUSY);
    }

    let nd = NDisc::new();
    nd.attach_event(0)?;
    if let Some(mac) = link.hw_addr.borrow().ether() {
        nd.set_mac(Some(mac));
    }
    nd.set_ifindex(link.ifindex)?;
    let weak = Rc::downgrade(link);
    nd.set_callback(Some(Rc::new(move |m, _, event| {
        if let Some(link) = weak.upgrade() {
            ndisc_handler(m, &event, &link);
        }
    })));
    link.ndisc.replace(Some(nd));
    Ok(())
}

fn ndisc_can_start(link: &Link) -> bool {
    link.ndisc.borrow().is_some()
        && link.dhcp6_client.borrow().is_some()
        && link_has_carrier(link)
        && !link.ipv6ll_address.get().is_unspecified()
}

/// Returns false if it is not time for that yet.
pub fn ndisc_start(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    let nd = link.ndisc.borrow().clone();
    let Some(nd) = nd.filter(|_| ndisc_can_start(link)) else {
        return Ok(false);
    };
    nd.set_link_local_address(Some(link.ipv6ll_address.get()))?;
    log_link_debug!(link, "Discovering IPv6 routers");
    nd.start(m)?;
    Ok(true)
}

pub fn ndisc_update_mac(m: &mut Manager, link: &Rc<Link>) -> Result {
    let (nd, mac) = (link.ndisc.borrow().clone(), link.hw_addr.borrow().ether());
    let (Some(nd), Some(mac)) = (nd, mac) else {
        return Ok(());
    };
    nd.set_mac(Some(mac));
    if !nd.is_running() {
        return Ok(());
    }
    // If it cannot be started now, whatever changes that will also restart it.
    if !ndisc_can_start(link) {
        log_link_debug!(
            link,
            "MAC address changed, but not restarting IPv6 Router Discovery now."
        );
        return Ok(());
    }
    // Another MAC address can mean another network, e.g. with a bond. So ask for RAs instead of waiting for the next one, but keep
    // what we know, unlike ndisc_stop().
    nd.stop(m);
    if !ndisc_start(m, link)? {
        log_link_debug!(
            link,
            "MAC address changed, but IPv6 Router Discovery was not restarted."
        );
    }
    Ok(())
}

fn ndisc_process_request(m: &mut Manager, _req: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    if !link_is_ready_to_configure(m, link, /* allow_unmanaged= */ false) {
        return Ok(false);
    }
    ndisc_configure(m, link).map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to configure IPv6 Router Discovery")
    })?;
    let started = ndisc_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start IPv6 Router Discovery"))?;
    log_link_debug!(
        link,
        "IPv6 Router Discovery is configured{}.",
        if started { " and started" } else { "" }
    );
    Ok(true)
}

pub fn link_request_ndisc(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !link_ndisc_enabled(m, link) || link.ndisc.borrow().is_some() {
        return Ok(());
    }
    link_queue_request(m, link, RequestType::NDisc, ndisc_process_request).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to request configuring of the IPv6 Router Discovery"
        )
    })?;
    log_link_debug!(link, "Requested configuring of the IPv6 Router Discovery.");
    Ok(())
}

fn ndisc_free(m: &mut Manager, link: &Link) {
    if let Some(nd) = link.ndisc.take() {
        nd.stop(m);
    }
}

/// Whether the routes have to be made anew with the settings of `a` instead of those of `b`.
fn ndisc_route_settings_differ(a: &Network, b: &Network) -> bool {
    a.ndisc_use_gateway != b.ndisc_use_gateway
        || a.ndisc_use_route_prefix != b.ndisc_use_route_prefix
        || a.ndisc_use_onlink_prefix != b.ndisc_use_onlink_prefix
        || a.ndisc_quickack != b.ndisc_quickack
        || a.ndisc_route_metric_high != b.ndisc_route_metric_high
        || a.ndisc_route_metric_medium != b.ndisc_route_metric_medium
        || a.ndisc_route_metric_low != b.ndisc_route_metric_low
        || a.ndisc_deny_listed_router != b.ndisc_deny_listed_router
        || a.ndisc_allow_listed_router != b.ndisc_allow_listed_router
        || a.ndisc_deny_listed_prefix != b.ndisc_deny_listed_prefix
        || a.ndisc_allow_listed_prefix != b.ndisc_allow_listed_prefix
        || a.ndisc_deny_listed_route_prefix != b.ndisc_deny_listed_route_prefix
        || a.ndisc_allow_listed_route_prefix != b.ndisc_allow_listed_route_prefix
}

/// `network` is the previous .network file.
pub fn link_drop_ndisc_config(
    m: &mut Manager,
    link: &Rc<Link>,
    network: Option<&Rc<Network>>,
) -> Result {
    let Some(current) = link.network() else {
        return Ok(());
    };
    if network.is_some_and(|n| Rc::ptr_eq(n, &current)) {
        return Ok(());
    }

    if !link_ndisc_enabled(m, link) {
        let ret = ndisc_stop(m, link);
        ndisc_flush(m, link);
        ndisc_free(m, link);
        return ret;
    }

    // Detailed settings may differ, so there will be a new client in any case.
    ndisc_free(m, link);

    let was_enabled = {
        link.network_cell.replace(network.cloned());
        let enabled = link_ndisc_enabled(m, link);
        link.network_cell.replace(Some(Rc::clone(&current)));
        enabled
    };
    // Without a previous file, as after a restart, assume that nothing has changed. If it has, it will go after its lifetime.
    let Some(network) = network.filter(|_| was_enabled) else {
        return Ok(());
    };

    if !network.ndisc_use_redirect {
        let _ = ndisc_drop_redirect(m, link, None);
    }

    let mut ret = Ok(());
    if ndisc_route_settings_differ(&current, network) {
        for route in ndisc_routes(m, link) {
            // Those of redirects are for ndisc_drop_redirect().
            if route.protocol == RTPROT_REDIRECT {
                continue;
            }
            let r = route_remove_and_cancel(m, &route).map_err(|e| {
                log_link_warning_errno!(link, e, "Failed to remove SLAAC route, ignoring")
            });
            ret = ret.and(r);
        }
        let r = ndisc_remove_unused_nexthops(m, link);
        ret = ret.and(r);
    }

    if !network.ndisc_use_autonomous_prefix
        || current.ndisc_tokens != network.ndisc_tokens
        || current.ndisc_deny_listed_prefix != network.ndisc_deny_listed_prefix
        || current.ndisc_allow_listed_prefix != network.ndisc_allow_listed_prefix
    {
        for address in ndisc_addresses(link) {
            let r = address_remove_and_cancel(m, &address, link).map_err(|e| {
                log_link_warning_errno!(link, e, "Failed to remove SLAAC address, ignoring")
            });
            ret = ret.and(r);
        }
    }

    if !network.ndisc_use_mtu {
        link.ndisc_mtu.set(0);
    }
    ret
}

pub fn ndisc_stop(m: &mut Manager, link: &Rc<Link>) -> Result {
    event_source_disable_unref(m.event_loop(), &link.ndisc_expire);
    let nd = link.ndisc.borrow().clone();
    if let Some(nd) = nd {
        nd.stop(m);
    }
    Ok(())
}

/// Removes everything that is from routers.
pub fn ndisc_flush(m: &mut Manager, link: &Rc<Link>) {
    let _ = link_drop_requests(m, link, Some(NetworkConfigSource::NDisc));
    let _ = ndisc_drop_outdated(m, link, USEC_INFINITY);
    let _ = ndisc_drop_redirect(m, link, None);

    link.ndisc_routers_by_sender.take();
    link.ndisc_redirects.take();
    link.ndisc_mtu.set(0);
}

fn config_parse_ndisc_start_dhcp6_client(
    c: &ParseContext<'_>,
    data: &mut Ipv6AcceptRaStartDhcp6Client,
) -> Result<bool> {
    let yes = Ipv6AcceptRaStartDhcp6Client::Yes;
    config_parse_enum(c, data, |s| {
        Ipv6AcceptRaStartDhcp6Client::from_string_with_boolean(s, yes)
    })
}

sd_basic::config_items! {
    /// [IPv6AcceptRA]
    pub fn network_items(n: &mut Network) {
        "IPv6AcceptRA.UseRedirect": config_parse_bool => n.ndisc_use_redirect;
        "IPv6AcceptRA.UseGateway": config_parse_bool => n.ndisc_use_gateway;
        "IPv6AcceptRA.UseRoutePrefix": config_parse_bool => n.ndisc_use_route_prefix;
        "IPv6AcceptRA.UseAutonomousPrefix": config_parse_bool => n.ndisc_use_autonomous_prefix;
        "IPv6AcceptRA.UseOnLinkPrefix": config_parse_bool => n.ndisc_use_onlink_prefix;
        "IPv6AcceptRA.UsePREF64": config_parse_bool => n.ndisc_use_pref64;
        "IPv6AcceptRA.UseDNS": config_parse_tristate => n.ndisc_use_dns;
        "IPv6AcceptRA.UseDNR": config_parse_tristate => n.ndisc_use_dnr;
        "IPv6AcceptRA.UseDomains": config_parse_use_domains => n.ndisc_use_domains;
        "IPv6AcceptRA.UseMTU": config_parse_bool => n.ndisc_use_mtu;
        "IPv6AcceptRA.UseHopLimit": config_parse_bool => n.ndisc_use_hop_limit;
        "IPv6AcceptRA.UseReachableTime": config_parse_bool => n.ndisc_use_reachable_time;
        "IPv6AcceptRA.UseRetransmissionTime": config_parse_bool => n.ndisc_use_retransmission_time;
        "IPv6AcceptRA.DHCPv6Client": config_parse_ndisc_start_dhcp6_client => n.ndisc_start_dhcp6_client;
        "IPv6AcceptRA.RouteTable": config_parse_dhcp_or_ra_route_table, NetworkConfigSource::NDisc as i32;
        "IPv6AcceptRA.RouteMetric": config_parse_ndisc_route_metric;
        "IPv6AcceptRA.QuickAck": config_parse_bool => n.ndisc_quickack;
        "IPv6AcceptRA.UseCaptivePortal": config_parse_bool => n.ndisc_use_captive_portal;
        "IPv6AcceptRA.RouterAllowList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_allow_listed_router;
        "IPv6AcceptRA.RouterDenyList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_deny_listed_router;
        "IPv6AcceptRA.PrefixAllowList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_allow_listed_prefix;
        "IPv6AcceptRA.PrefixDenyList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_deny_listed_prefix;
        "IPv6AcceptRA.RouteAllowList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_allow_listed_route_prefix;
        "IPv6AcceptRA.RouteDenyList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_deny_listed_route_prefix;
        "IPv6AcceptRA.Token": config_parse_address_generation_type => n.ndisc_tokens;
        "IPv6AcceptRA.NetLabel": config_parse_string, ConfigParseStringFlags::SAFE.bits() => n.ndisc_netlabel;
        "IPv6AcceptRA.NFTSet": config_parse_nft_set, NFT_SET_PARSE_NETWORK => n.ndisc_nft_set_context;
        // Deprecated.
        "IPv6AcceptRA.DenyList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_deny_listed_prefix;
        "IPv6AcceptRA.BlackList": config_parse_in_addr_prefixes, AF_INET6 => n.ndisc_deny_listed_prefix;
        "IPv6AcceptRA.UseICMP6RateLimit": config_parse_warn_compat, Disabled::Legacy as i32;
    }
}

#[cfg(test)]
#[path = "tests/networkd_ndisc.rs"]
mod tests;
