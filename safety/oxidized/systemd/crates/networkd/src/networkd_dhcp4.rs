//! The DHCPv4 client of an interface, and what is configured after its lease.

use std::rc::Weak;

use libsystemd_network::dhcp_protocol::*;
use libsystemd_network::dhcp_route::DhcpRoute;
use libsystemd_network::sd_dhcp_client::DhcpClientEvent;
use libsystemd_network::sd_dhcp_duid::{
    SD_DUID_TYPE_EN, SD_DUID_TYPE_LL, SD_DUID_TYPE_LLT, SD_DUID_TYPE_UUID,
};
use sd_basic::conf_parser::*;
use sd_basic::ether_addr_util::INFINIBAND_ALEN;
use sd_basic::hostname_setup::{gethostname_strict, shorten_overlong};
use sd_basic::in_addr_util::in_addr_prefix_covers_full;
use sd_basic::parse_util::{safe_atoi, safe_atou64};
use sd_basic::socket_util::address_label_valid;
use sd_basic::string_table;
use sd_basic::string_util::enable_disable;
use sd_basic::{conf_log_errno_field, log_struct};
use sd_netlink::firewall_util::{NFT_SET_PARSE_NETWORK, config_parse_nft_set};
use sd_netlink::linux::{
    IFA_F_NOPREFIXROUTE, RT_SCOPE_HOST, RT_SCOPE_LINK, RT_SCOPE_UNIVERSE, RT_TABLE_MAIN,
    RTPROT_DHCP,
};
use sd_netlink::netlink_types_rtnl::{RTAX_INITCWND, RTAX_INITRWND, RTAX_MTU, RTAX_QUICKACK};

use crate::conf_parser::{config_parse_hostname, config_parse_in_addr_prefixes};
use crate::forward::*;
use crate::netdev::NetDevLocalAddressType;
use crate::networkd_address::{
    Address, address_configure_handler_internal, address_get, address_is_ready,
    address_remove_and_cancel, link_address_is_dynamic, link_mark_addresses, link_request_address,
};
use crate::networkd_dhcp_common::*;
use crate::networkd_dhcp_prefix_delegation::{
    config_parse_dhcp_pd_prefix_route_type, dhcp4_pd_prefix_acquired, dhcp4_pd_prefix_lost,
};
use crate::networkd_dhcp4_bus::dhcp_client_callback_bus;
use crate::networkd_dns::{
    UseDomains, config_parse_use_domains, link_get_use_dnr, link_get_use_dns, link_get_use_domains,
};
use crate::networkd_ipv4ll::ipv4ll_start;
use crate::networkd_link::{
    link_check_ready, link_drop_requests, link_enter_failed, link_has_carrier,
    link_has_ipv6_connectivity, link_is_ready_to_configure, link_request_stacked_netdevs,
    link_set_state,
};
use crate::networkd_manager::{manager_set_hostname, manager_set_timezone};
use crate::networkd_network::KeepConfiguration;
use crate::networkd_nexthop::link_request_static_nexthops;
use crate::networkd_ntp::link_get_use_ntp;
use crate::networkd_route::{
    Route, link_request_route, link_request_static_routes, manager_mark_routes,
    route_configure_handler_internal, route_dup, route_get, route_remove_and_cancel,
};
use crate::networkd_route_metric::{config_parse_tcp_window, route_metric_set};
use crate::networkd_route_nexthop::{RouteNextHop, route_adjust_nexthops};
use crate::networkd_setlink::link_request_to_set_mtu;
use crate::networkd_state_file::link_dirty;
use crate::networkd_util::config_parse_mud_url;
use crate::networkd_wwan::link_dhcp_enabled_by_bearer;
use crate::prelude::*;

const SOURCE: NetworkConfigSource = NetworkConfigSource::Dhcp4;

/// `TC_PRIO_MAX`
const TC_PRIO_MAX: i32 = 15;
const IPTOS_CLASS_CS4: i32 = 0x80;
const IPTOS_CLASS_CS6: i32 = 0xc0;

string_table! {
    pub enum DhcpClientIdentifier {
        Mac = "mac",
        Duid = "duid",
    }
}

pub fn network_adjust_dhcp4(m: &Manager, network: &mut Network) {
    if !network.dhcp.contains(AddressFamily::IPV4) {
        return;
    }

    network
        .dhcp_use_gateway
        .get_or_insert(network.dhcp_use_routes);

    // RFC 7844, section 3.5: the client identifier must depend on nothing but the link-layer address. That tells nothing new, and
    // some servers do not answer without it.
    if network.dhcp_anonymize
        && network
            .dhcp_client_identifier
            .is_some_and(|id| id != DhcpClientIdentifier::Mac)
    {
        log_warning!(
            "{}: ClientIdentifier= is set, although Anonymize=yes. Using ClientIdentifier=mac.",
            network.filename
        );
        network.dhcp_client_identifier = Some(DhcpClientIdentifier::Mac);
    }
    if network.dhcp_client_identifier.is_none() {
        network.dhcp_client_identifier = if network.dhcp_anonymize {
            Some(DhcpClientIdentifier::Mac)
        } else {
            m.dhcp_client_identifier
        };
    }

    // With such lists the client has to choose between the servers.
    network.dhcp_use_rapid_commit.get_or_insert(
        !network.dhcp_anonymize
            && network.dhcp_allow_listed_ip.is_empty()
            && network.dhcp_deny_listed_ip.is_empty(),
    );
}

/// EHOSTDOWN if there is none.
fn link_network(link: &Link) -> Result<Rc<Network>> {
    link.network().ok_or(Errno::EHOSTDOWN)
}

fn link_client(link: &Link) -> Option<Rc<DhcpClient>> {
    link.dhcp_client.borrow().clone()
}

fn link_lease(link: &Link) -> Option<Rc<DhcpLease>> {
    link.dhcp_lease.borrow().clone()
}

fn prefix_covers(
    prefix: Ipv4Addr,
    prefixlen: u8,
    address: Ipv4Addr,
    address_prefixlen: u8,
) -> bool {
    in_addr_prefix_covers_full(prefix.into(), prefixlen, address.into(), address_prefixlen)
}

/// Whether the address or network is in the network that was assigned.
fn dhcp4_prefix_covers(
    lease: &DhcpLease,
    address: Ipv4Addr,
    address_prefixlen: u8,
) -> Result<bool> {
    let (prefix, prefixlen) = lease.get_prefix()?;
    Ok(prefix_covers(prefix, prefixlen, address, address_prefixlen))
}

fn dhcp4_get_router(lease: &DhcpLease) -> Result<Ipv4Addr> {
    lease
        .get_router()?
        .iter()
        .copied()
        .find(|router| !router.is_unspecified())
        .ok_or(Errno::ENODATA)
}

/// The routes from the server, and whether they are classless, in which case other routes have to be ignored.
fn dhcp4_get_classless_static_or_static_routes(lease: &DhcpLease) -> Result<(&[DhcpRoute], bool)> {
    match lease.get_classless_routes() {
        Err(Errno::ENODATA) => lease.get_static_routes().map(|routes| (routes, false)),
        r => r.map(|routes| (routes, true)),
    }
}

/// Finds the best gateway for an address or a network, null if it is reachable without one. EHOSTUNREACH if there is none.
///
/// If the server says that the router is 192.168.0.1 and that there is a route to 8.0.0.0/8 by 192.168.0.2, this is the latter for
/// 8.8.8.8 and the former for 9.9.9.9.
fn dhcp4_find_gateway_for_destination(
    lease: &DhcpLease,
    destination: Ipv4Addr,
    prefixlen: u8,
) -> Result<Ipv4Addr> {
    let mut best = None;
    if dhcp4_prefix_covers(lease, destination, prefixlen)? {
        best = Some((lease.get_prefix()?.1, Ipv4Addr::UNSPECIFIED));
    }

    let (routes, is_classless) = match dhcp4_get_classless_static_or_static_routes(lease) {
        Err(Errno::ENODATA) => (&[][..], false),
        r => r?,
    };
    for route in routes {
        let len = route.dst_prefixlen;
        if prefix_covers(route.dst_addr, len, destination, prefixlen)
            && best.is_none_or(|(max, _)| max <= len)
        {
            best = Some((len, route.gw_addr));
        }
    }
    if let Some((_, gw)) = best {
        return Ok(gw);
    }

    // RFC 3442: with classless static routes, the router has to be ignored.
    if is_classless {
        return Err(Errno::EHOSTUNREACH);
    }
    match dhcp4_get_router(lease) {
        Err(Errno::ENODATA) => Err(Errno::EHOSTUNREACH),
        r => r,
    }
}

fn dhcp4_remove_address_and_routes(m: &mut Manager, link: &Rc<Link>, only_marked: bool) -> Result {
    let mut ret = Ok(());
    for route in m.routes() {
        if route.source.get() == SOURCE
            && route.nexthop.ifindex == link.ifindex
            && (!only_marked || route.is_marked())
        {
            ret = ret.and(route_remove_and_cancel(m, &route));
        }
    }
    for address in link.addresses() {
        if address.source.get() == SOURCE && (!only_marked || address.is_marked()) {
            ret = ret.and(address_remove_and_cancel(m, &address, link));
        }
    }
    if !only_marked {
        // The lease is lost, or the client was stopped.
        ret = ret.and(link_drop_requests(m, link, Some(SOURCE)));
    }
    ret
}

fn dhcp4_address_get(link: &Link) -> Option<Rc<Address>> {
    link.addresses()
        .into_iter()
        .find(|a| a.source.get() == SOURCE && !a.is_marked())
}

fn dhcp4_address_ready_callback(m: &mut Manager, link: &Rc<Link>, address: &Rc<Address>) -> Result {
    // Only once.
    address.callback.set(None);
    dhcp4_check_ready(m, link)
}

pub fn dhcp4_check_ready(m: &mut Manager, link: &Rc<Link>) -> Result {
    if link.dhcp4_messages.get() > 0 {
        log_link_debug!(
            link,
            "dhcp4_check_ready(): DHCPv4 address and routes are not set."
        );
        return Ok(());
    }
    let Some(address) = dhcp4_address_get(link) else {
        log_link_debug!(link, "dhcp4_check_ready(): DHCPv4 address is not set.");
        return Ok(());
    };
    if !address_is_ready(link, &address) {
        log_link_debug!(link, "dhcp4_check_ready(): DHCPv4 address is not ready.");
        address.callback.set(Some(dhcp4_address_ready_callback));
        return Ok(());
    }

    link.dhcp4_configured.set(true);
    log_link_debug!(link, "DHCPv4 address and routes set.");

    // Those of the lease before.
    dhcp4_remove_address_and_routes(m, link, true)?;
    link_request_stacked_netdevs(m, link, Some(NetDevLocalAddressType::Dhcp4))?;

    let ipv4ll = link.ipv4ll.borrow().clone();
    if let Some(ipv4ll) = ipv4ll {
        ipv4ll.stop(m);
    }
    link_check_ready(m, link);
    Ok(())
}

fn dhcp4_route_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Rc<Route>,
) -> Result {
    if route_configure_handler_internal(m, message, req, route)?
        && dhcp4_check_ready(m, link).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

fn dhcp4_request_route(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    mut route: Route,
) -> Result {
    let network = link_network(link)?;
    let server = lease
        .get_server_identifier()
        .map_err(|e| log_link_debug_errno!(link, e, "Failed to get DHCP server IP address"))?;

    route.source.set(SOURCE);
    route.provider.set(Some(server.into()));
    route.family = AF_INET;
    if !route.protocol_set {
        route.protocol = RTPROT_DHCP;
    }
    if !route.priority_set {
        route.priority = network.dhcp_route_metric;
    }
    if !route.table_set {
        route.table = link_get_dhcp4_route_table(link);
    }
    let metric = route.metric.get_mut();
    route_metric_set(metric, RTAX_MTU, network.dhcp_route_mtu);
    route_metric_set(
        metric,
        RTAX_INITCWND,
        network.dhcp_initial_congestion_window,
    );
    route_metric_set(
        metric,
        RTAX_INITRWND,
        network.dhcp_advertised_receive_window,
    );
    route_metric_set(metric, RTAX_QUICKACK, network.dhcp_quickack.into());
    route_adjust_nexthops(m, &mut route, link);

    match route_get(m, &route) {
        Some(existing) => existing.unmark(),
        None => link.dhcp4_configured.set(false),
    }
    link_request_route(
        m,
        link,
        &route,
        Some(&link.dhcp4_messages),
        Some(dhcp4_route_handler),
    )
    .map(drop)
}

/// The kernel only does it in the main table.
fn prefixroute_by_kernel(network: &Network) -> bool {
    !network.dhcp_route_table_set || network.dhcp_route_table == RT_TABLE_MAIN
}

/// Requests the route to the assigned network in the table of `rt`, unless the kernel adds it with the address.
fn dhcp4_request_prefix_route(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    rt: Option<&Route>,
) -> Result {
    if prefixroute_by_kernel(&*link_network(link)?)
        && rt.is_none_or(|rt| !rt.table_set || rt.table == RT_TABLE_MAIN)
    {
        return Ok(());
    }
    let (dst, dst_prefixlen) = lease.get_prefix()?;
    let mut route = Route {
        scope: RT_SCOPE_LINK,
        dst: dst.into(),
        dst_prefixlen,
        prefsrc: lease.get_address()?.into(),
        ..Route::default()
    };
    if let Some(rt) = rt {
        route.table_set = rt.table_set;
        route.table = rt.table;
    }
    dhcp4_request_route(m, link, lease, route)
}

/// The gateway may not be in the assigned network.
fn dhcp4_request_route_to_gateway(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    rt: &Route,
) -> Result {
    let Some(gw) = rt.nexthop.gateway() else {
        return Ok(());
    };
    let route = Route {
        dst: gw,
        dst_prefixlen: 32,
        prefsrc: lease.get_address()?.into(),
        scope: RT_SCOPE_LINK,
        table: rt.table,
        table_set: rt.table_set,
        ..Route::default()
    };
    dhcp4_request_route(m, link, lease, route)
}

/// Requests a route by a gateway, which may be null, or directly if that makes more sense.
fn dhcp4_request_route_auto(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    dst: Ipv4Addr,
    dst_prefixlen: u8,
    gw: Ipv4Addr,
) -> Result {
    let address = lease.get_address()?;
    let mut route = Route {
        dst: dst.into(),
        dst_prefixlen,
        prefsrc: address.into(),
        ..Route::default()
    };

    if dst.is_loopback() {
        if !gw.is_unspecified() {
            log_link_debug!(
                link,
                "DHCP: requested route destination {dst}/{dst_prefixlen} is localhost, ignoring gateway address {gw}"
            );
        }
        route.scope = RT_SCOPE_HOST;
        route.prefsrc = Ipv4Addr::UNSPECIFIED.into();
    } else if dst_prefixlen == 32 && dst == address {
        // The length matters: with that of a /31, the address of the network can be ours, RFC 3021.
        if !gw.is_unspecified() {
            log_link_debug!(
                link,
                "DHCP: requested route destination {dst}/{dst_prefixlen} is equivalent to the acquired address, \
                 ignoring gateway address {gw}"
            );
        }
        route.scope = RT_SCOPE_HOST;
    } else if gw.is_unspecified() {
        let (prefix, prefixlen) = lease.get_prefix()?;
        if !prefix_covers(prefix, prefixlen, dst, dst_prefixlen) {
            log_link_debug!(
                link,
                "DHCP: requested route destination {dst}/{dst_prefixlen} is not in the assigned network \
                 {prefix}/{prefixlen}, but no gateway is specified, using 'link' scope."
            );
        }
        route.scope = RT_SCOPE_LINK;
    } else {
        route.scope = RT_SCOPE_UNIVERSE;
        route.nexthop = gateway(gw);
        dhcp4_request_route_to_gateway(m, link, lease, &route)?;
    }
    dhcp4_request_route(m, link, lease, route)
}

fn gateway(gw: Ipv4Addr) -> RouteNextHop {
    RouteNextHop {
        family: AF_INET,
        gw: Some(gw.into()),
        ..RouteNextHop::default()
    }
}

fn dhcp4_request_classless_static_or_static_routes(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
) -> Result {
    if !link_network(link)?.dhcp_use_routes {
        return Ok(());
    }
    let routes = match dhcp4_get_classless_static_or_static_routes(lease) {
        Err(Errno::ENODATA) => return Ok(()),
        r => r?.0,
    };
    routes.iter().try_for_each(|r| {
        dhcp4_request_route_auto(m, link, lease, r.dst_addr, r.dst_prefixlen, r.gw_addr)
    })
}

fn dhcp4_request_default_gateway(m: &mut Manager, link: &Rc<Link>, lease: &DhcpLease) -> Result {
    let network = link_network(link)?;
    if network.dhcp_use_gateway == Some(false) {
        return Ok(());
    }
    // RFC 3442: with classless static routes, the router has to be ignored.
    if network.dhcp_use_routes && lease.get_classless_routes().is_ok() {
        return Ok(());
    }

    let address = lease.get_address()?;
    let router = match dhcp4_get_router(lease) {
        Err(Errno::ENODATA) => {
            log_link_debug!(
                link,
                "DHCP: No valid router address received from DHCP server."
            );
            return Ok(());
        }
        r => r?,
    };
    let route = Route {
        nexthop: gateway(router),
        prefsrc: address.into(),
        ..Route::default()
    };
    // Whatever the netmask and the routes that exist already say about it.
    dhcp4_request_route_to_gateway(m, link, lease, &route)?;
    dhcp4_request_route(m, link, lease, route)
}

/// The routes of the .network file with `Gateway=_dhcp4`.
fn dhcp4_request_semi_static_routes(m: &mut Manager, link: &Rc<Link>, lease: &DhcpLease) -> Result {
    for rt in link_network(link)?.routes_by_section.values() {
        let IpAddr::V4(dst) = rt.dst else { continue };
        if rt.source.get() != SOURCE {
            continue;
        }
        let prefixlen = rt.dst_prefixlen;
        let gw = match dhcp4_find_gateway_for_destination(lease, dst, prefixlen) {
            Err(Errno::EHOSTUNREACH) => {
                log_link_debug_errno!(
                    link,
                    Errno::EHOSTUNREACH,
                    "DHCP: Cannot find suitable gateway for destination {dst}/{prefixlen} of semi-static route, ignoring"
                );
                continue;
            }
            r => r?,
        };
        if gw.is_unspecified() {
            log_link_debug!(
                link,
                "DHCP: Destination {dst}/{prefixlen} of semi-static route is in the acquired network, skipping \
                 configuration."
            );
            continue;
        }

        let mut route = route_dup(rt, None);
        route.nexthop.gw = Some(gw.into());
        if !route.prefsrc_set {
            route.prefsrc = lease.get_address()?.into();
        }
        dhcp4_request_prefix_route(m, link, lease, Some(&route))?;
        dhcp4_request_route_to_gateway(m, link, lease, &route)?;
        dhcp4_request_route(m, link, lease, route)?;
    }
    Ok(())
}

fn dhcp4_request_routes_to_servers(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    servers: Result<&[Ipv4Addr]>,
) -> Result {
    for dst in servers
        .unwrap_or_default()
        .iter()
        .filter(|a| !a.is_unspecified())
    {
        match dhcp4_find_gateway_for_destination(lease, *dst, 32) {
            Err(e @ Errno::EHOSTUNREACH) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "DHCP: Cannot find suitable gateway for destination {dst}/32, ignoring"
                );
            }
            gw => dhcp4_request_route_auto(m, link, lease, *dst, 32, gw?)?,
        }
    }
    Ok(())
}

fn dhcp4_request_routes(m: &mut Manager, link: &Rc<Link>, lease: &DhcpLease) -> Result {
    let failed = |what: &'static str| {
        move |e: Errno| log_link_error_errno!(link, e, "DHCP error: Could not request {what}")
    };
    dhcp4_request_prefix_route(m, link, lease, None).map_err(failed("prefix route"))?;
    dhcp4_request_default_gateway(m, link, lease).map_err(failed("default gateway"))?;
    dhcp4_request_classless_static_or_static_routes(m, link, lease)
        .map_err(failed("static routes"))?;
    dhcp4_request_semi_static_routes(m, link, lease)
        .map_err(failed("routes with Gateway=_dhcp4 setting"))?;

    let network = link_network(link)?;
    if link_get_use_dns(link, SOURCE) && network.dhcp_routes_to_dns {
        dhcp4_request_routes_to_servers(m, link, lease, lease.get_dns())
            .map_err(failed("routes to DNS servers"))?;
    }
    if link_get_use_ntp(link, SOURCE) && network.dhcp_routes_to_ntp {
        dhcp4_request_routes_to_servers(m, link, lease, lease.get_ntp())
            .map_err(failed("routes to NTP servers"))?;
    }
    Ok(())
}

fn dhcp_reset_mtu(m: &mut Manager, link: &Rc<Link>, network: &Network) -> Result {
    if !network.dhcp_use_mtu {
        return Ok(());
    }
    link_request_to_set_mtu(m, link, link.original_mtu.get()).map_err(|e| {
        log_link_error_errno!(link, e, "DHCP error: Could not queue request to reset MTU")
    })
}

/// Only if the lease has set it.
fn dhcp_reset_hostname(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    lease: &DhcpLease,
) -> Result {
    if !network.dhcp_use_hostname
        || (network.dhcp_hostname.is_none() && lease.get_hostname().is_err())
    {
        return Ok(());
    }
    manager_set_hostname(m, None).map_err(|e| {
        log_link_error_errno!(link, e, "DHCP error: Failed to reset transient hostname")
    })
}

/// Does nothing if there is no lease.
pub fn dhcp4_lease_lost(m: &mut Manager, link: &Rc<Link>) -> Result {
    let (Some(lease), Some(network)) = (link_lease(link), link.network()) else {
        return Ok(());
    };
    log_link_info!(link, "DHCP lease lost");
    link.dhcp4_configured.set(false);

    if network.dhcp_use_6rd && lease.has_6rd() {
        dhcp4_pd_prefix_lost(m, link);
    }

    let mut r = dhcp4_remove_address_and_routes(m, link, false);
    r = r.and(dhcp_reset_mtu(m, link, &network));
    r = r.and(dhcp_reset_hostname(m, link, &network, &lease));

    link.dhcp_lease.take();
    link_dirty(m, link);
    r?;

    link_request_static_nexthops(m, link, true)?;
    link_request_static_routes(m, link, true)
}

fn dhcp4_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _req: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)?
        && dhcp4_check_ready(m, link).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

/// Tells everybody about a new lease.
fn dhcp4_announce(
    link: &Link,
    address: Ipv4Addr,
    prefixlen: u8,
    server: Ipv4Addr,
    router: Option<Ipv4Addr>,
) {
    let ifname = link.ifname();
    match router {
        Some(router) => log_struct!(
            LOG_INFO,
            ["INTERFACE" => ifname, "ADDRESS" => address, "PREFIXLEN" => prefixlen, "GATEWAY" => router],
            "{ifname}: DHCPv4 address {address}/{prefixlen}, gateway {router} acquired from {server}"
        ),
        None => log_struct!(
            LOG_INFO,
            ["INTERFACE" => ifname, "ADDRESS" => address, "PREFIXLEN" => prefixlen],
            "{ifname}: DHCPv4 address {address}/{prefixlen} acquired from {server}"
        ),
    }
}

fn dhcp4_request_address(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    announce: bool,
) -> Result {
    let network = link_network(link)?;
    let address = lease
        .get_address()
        .map_err(|e| log_link_warning_errno!(link, e, "DHCP error: no address"))?;
    let (_, prefixlen) = lease
        .get_prefix()
        .map_err(|e| log_link_warning_errno!(link, e, "DHCP error: no netmask"))?;
    let server = lease.get_server_identifier().map_err(|e| {
        log_link_debug_errno!(link, e, "DHCP error: failed to get DHCP server IP address")
    })?;
    let lifetime_usec = if network
        .keep_configuration
        .contains(KeepConfiguration::DYNAMIC)
    {
        USEC_INFINITY
    } else {
        lease
            .get_lifetime_timestamp(libc::CLOCK_BOOTTIME)
            .map_err(|e| log_link_warning_errno!(link, e, "DHCP error: failed to get lifetime"))?
    };

    if announce {
        let router = lease
            .get_router()
            .ok()
            .and_then(|r| r.first())
            .copied()
            .filter(|r| !r.is_unspecified());
        dhcp4_announce(link, address, prefixlen, server, router);
    }

    let use_dad = network.dhcp_send_decline;
    let addr = Address {
        source: Cell::new(SOURCE),
        provider: Cell::new(Some(server.into())),
        lifetime_preferred_usec: Cell::new(lifetime_usec),
        lifetime_valid_usec: Cell::new(lifetime_usec),
        broadcast: Cell::new(lease.get_broadcast().unwrap_or(Ipv4Addr::UNSPECIFIED)),
        route_metric: Cell::new(network.dhcp_route_metric),
        duplicate_address_detection: if use_dad {
            AddressFamily::IPV4
        } else {
            AddressFamily::NO
        },
        label: RefCell::new(network.dhcp_label.clone()),
        netlabel: RefCell::new(network.dhcp_netlabel.clone()),
        ..Address::new(address.into(), prefixlen)
    };
    if !prefixroute_by_kernel(&network) {
        addr.flags.set(addr.flags.get() | IFA_F_NOPREFIXROUTE);
    }

    match address_get(link, &addr) {
        Some(existing) => existing.unmark(),
        None => link.dhcp4_configured.set(false),
    }
    link_request_address(
        m,
        link,
        &addr,
        Some(&link.dhcp4_messages),
        Some(dhcp4_address_handler),
    )
    .map_err(|e| log_link_error_errno!(link, e, "Failed to request DHCPv4 address"))
    .map(drop)
}

fn dhcp4_request_address_and_routes(
    m: &mut Manager,
    link: &Rc<Link>,
    lease: &DhcpLease,
    announce: bool,
) -> Result {
    link_mark_addresses(link, SOURCE);
    manager_mark_routes(m, Some(link), SOURCE);

    dhcp4_request_address(m, link, lease, announce)?;
    dhcp4_request_routes(m, link, lease)?;

    if !link.dhcp4_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
        link_check_ready(m, link);
    }
    Ok(())
}

fn dhcp_lease_renew(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    client: &DhcpClient,
) -> Result {
    let lease = client
        .get_lease()
        .map_err(|e| log_link_warning_errno!(link, e, "DHCP error: no lease"))?;
    let old_lease = link.dhcp_lease.replace(Some(Rc::clone(&lease)));
    link_dirty(m, link);

    if network.dhcp_use_6rd {
        if lease.has_6rd() {
            dhcp4_pd_prefix_acquired(m, link)
                .map_err(|e| log_link_warning_errno!(link, e, "Failed to process 6rd option"))?;
        } else if old_lease.is_some_and(|old| old.has_6rd()) {
            dhcp4_pd_prefix_lost(m, link);
        }
    }
    dhcp4_request_address_and_routes(m, link, &lease, false)
}

fn dhcp_use_hostname(m: &mut Manager, link: &Rc<Link>, network: &Network, lease: &DhcpLease) {
    let Some(dhcpname) = network
        .dhcp_hostname
        .as_deref()
        .or(lease.get_hostname().ok())
    else {
        return;
    };
    let (hostname, shortened) = match shorten_overlong(dhcpname) {
        Ok(r) => r,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "Unable to shorten overlong DHCP hostname '{dhcpname}', ignoring"
            );
            return;
        }
    };
    if shortened {
        log_link_notice!(
            link,
            "Overlong DHCP hostname received, shortened from '{dhcpname}' to '{hostname}'"
        );
    }
    if let Err(e) = manager_set_hostname(m, Some(&hostname)) {
        log_link_error_errno!(link, e, "Failed to set transient hostname to '{hostname}'");
    }
}

fn dhcp_lease_acquired(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    client: &DhcpClient,
) -> Result {
    let lease = client
        .get_lease()
        .map_err(|e| log_link_error_errno!(link, e, "DHCP error: No lease"))?;
    link.dhcp_lease.replace(Some(Rc::clone(&lease)));
    link_dirty(m, link);

    if network.dhcp_use_mtu
        && let Ok(mtu) = lease.get_mtu()
        && let Err(e) = link_request_to_set_mtu(m, link, mtu.into())
    {
        log_link_error_errno!(link, e, "Failed to set MTU to {mtu}");
    }
    if network.dhcp_use_hostname {
        dhcp_use_hostname(m, link, network, &lease);
    }
    if network.dhcp_use_timezone
        && let Ok(tz) = lease.get_timezone()
        && let Err(e) = manager_set_timezone(m, tz)
    {
        log_link_error_errno!(link, e, "Failed to set timezone to '{tz}'");
    }
    if network.dhcp_use_6rd && lease.has_6rd() {
        dhcp4_pd_prefix_acquired(m, link)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to process 6rd option"))?;
    }
    dhcp4_request_address_and_routes(m, link, &lease, true)
}

fn dhcp_lease_ip_change(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    client: &DhcpClient,
) -> Result {
    let r = dhcp_lease_acquired(m, link, network, client);
    if r.is_err() {
        let _ = dhcp4_lease_lost(m, link);
    }
    r
}

fn dhcp_server_is_filtered(link: &Link, network: &Network, client: &DhcpClient) -> Result<bool> {
    let lease = client
        .get_lease()
        .map_err(|e| log_link_error_errno!(link, e, "Failed to get DHCP lease"))?;
    let addr = lease
        .get_server_identifier()
        .map_err(|e| log_link_debug_errno!(link, e, "Failed to get DHCP server IP address"))?;

    let (allow_list, deny_list) = (&network.dhcp_allow_listed_ip, &network.dhcp_deny_listed_ip);
    if !address_is_filtered(addr.into(), 32, allow_list, deny_list) {
        return Ok(false);
    }
    let why = if allow_list.is_empty() {
        "found in deny-list"
    } else {
        "not found in allow-list"
    };
    log_link_debug!(
        link,
        "DHCPv4 server IP address {addr} {why}, ignoring offer."
    );
    Ok(true)
}

fn acquire_link_local(m: &mut Manager, link: &Rc<Link>, message: &str) -> Result {
    let started = ipv4ll_start(m, link).map_err(|e| {
        log_link_warning_errno!(link, e, "Could not acquire IPv4 link-local address")
    })?;
    if started {
        log_link_debug!(link, "{message}");
    }
    Ok(())
}

fn dhcp4_handler(
    m: &mut Manager,
    link: &Rc<Link>,
    client: &DhcpClient,
    event: DhcpClientEvent,
) -> Result {
    let Some(network) = link.network() else {
        return Ok(());
    };
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return Ok(());
    }

    let changes = matches!(
        event,
        DhcpClientEvent::Stop | DhcpClientEvent::Expired | DhcpClientEvent::IpChange
    );
    if changes
        && network
            .keep_configuration
            .contains(KeepConfiguration::DYNAMIC)
    {
        log_link_notice!(
            link,
            "DHCPv4 connection considered critical, ignoring request to reconfigure it."
        );
        return Ok(());
    }

    let r = match event {
        DhcpClientEvent::Stop => {
            acquire_link_local(
                m,
                link,
                "DHCP client is stopped. Acquiring IPv4 link-local address.",
            )?;
            dhcp4_lease_lost(m, link)
        }
        DhcpClientEvent::Expired => dhcp4_lease_lost(m, link),
        DhcpClientEvent::IpChange => dhcp_lease_ip_change(m, link, &network, client),
        DhcpClientEvent::Renew => dhcp_lease_renew(m, link, &network, client),
        DhcpClientEvent::IpAcquire => dhcp_lease_acquired(m, link, &network, client),
        DhcpClientEvent::Selecting => match dhcp_server_is_filtered(link, &network, client) {
            Ok(true) => return Err(Errno::ENOMSG),
            r => r.map(drop),
        },
        DhcpClientEvent::TransientFailure => {
            let message = "Problems acquiring DHCP lease, acquiring IPv4 link-local address";
            return acquire_link_local(m, link, message);
        }
        DhcpClientEvent::Error(e) => {
            log_link_warning_errno!(link, e, "DHCP error: Client failed");
            Ok(())
        }
    };
    if r.is_err() {
        link_enter_failed(m, link);
    }
    r
}

fn dhcp4_set_hostname(link: &Link, network: &Network, client: &DhcpClient) -> Result {
    let mut from_kernel = false;
    let hostname = if !network.dhcp_send_hostname {
        None
    } else if let Some(hostname) = &network.dhcp_hostname {
        Some(hostname.clone())
    } else {
        match gethostname_strict() {
            Ok(hostname) => {
                from_kernel = true;
                Some(hostname)
            }
            // There is none, or it is "localhost".
            Err(Errno::ENXIO) => None,
            Err(e) => {
                return Err(log_link_debug_errno!(
                    link,
                    e,
                    "DHCPv4 CLIENT: Failed to get hostname"
                ));
            }
        }
    };
    match client.set_hostname(hostname.as_deref()) {
        Err(e @ Errno::EINVAL) if from_kernel => {
            log_link_debug_errno!(
                link,
                e,
                "DHCPv4 CLIENT: Failed to set hostname from kernel hostname, ignoring"
            );
            Ok(())
        }
        r => r.map_err(|e| log_link_debug_errno!(link, e, "DHCPv4 CLIENT: Failed to set hostname")),
    }
}

fn dhcp4_set_client_identifier(
    m: &Manager,
    link: &Link,
    network: &Network,
    client: &DhcpClient,
) -> Result {
    if network.dhcp_client_identifier != Some(DhcpClientIdentifier::Mac) {
        let duid = link_get_duid(m, link, AF_INET);
        let iaid = network.dhcp_iaid_set.then_some(network.dhcp_iaid);
        let duid_type = duid.duid_type.ok_or(Errno::EINVAL)?;
        return match duid_type {
            _ if !duid.raw_data.is_empty() => {
                client.set_iaid_duid_raw(iaid, duid_type, &duid.raw_data)
            }
            SD_DUID_TYPE_LLT => client.set_iaid_duid_llt(iaid, duid.llt_time),
            SD_DUID_TYPE_LL => client.set_iaid_duid_ll(iaid),
            SD_DUID_TYPE_EN => client.set_iaid_duid_en(iaid),
            SD_DUID_TYPE_UUID => client.set_iaid_duid_uuid(iaid),
            _ => client.set_iaid_duid_raw(iaid, duid_type, &[]),
        };
    }

    let hw_addr = link.hw_addr.borrow();
    let mut data = hw_addr.bytes();
    if link.iftype == libc::ARPHRD_INFINIBAND && data.len() == INFINIBAND_ALEN {
        // The rest of it can change.
        data = &data[INFINIBAND_ALEN - 8..];
    }
    // The type has only one byte in the identifier.
    client
        .set_client_id(link.iftype as u8, data)
        .map_err(|e| log_link_debug_errno!(link, e, "DHCPv4 CLIENT: Failed to set client ID"))
}

fn dhcp4_set_request_address(
    m: &Manager,
    link: &Link,
    network: &Network,
    client: &DhcpClient,
) -> Result {
    let of_source = |source| {
        link.addresses()
            .into_iter()
            .filter(move |a| a.source.get() == source)
            .filter_map(|a| {
                if let IpAddr::V4(address) = a.in_addr {
                    Some((a, address))
                } else {
                    None
                }
            })
    };

    if let Some((_, address)) = of_source(SOURCE).next() {
        log_link_debug!(
            link,
            "DHCPv4 CLIENT: requesting previously acquired address {address}."
        );
        return client.set_request_address(Some(address));
    }
    if let Some(IpAddr::V4(address)) = network.dhcp_request_address {
        log_link_debug!(
            link,
            "DHCPv4 CLIENT: requesting address {address} specified by RequestAddress=."
        );
        return client.set_request_address(Some(address));
    }
    if !network
        .keep_configuration
        .contains(KeepConfiguration::DYNAMIC)
    {
        return Ok(());
    }
    // Probably from us, before we were restarted, or from the initrd.
    let foreign =
        of_source(NetworkConfigSource::Foreign).find(|(a, _)| link_address_is_dynamic(m, link, a));
    if let Some((_, address)) = foreign {
        log_link_debug!(
            link,
            "DHCPv4 CLIENT: requesting foreign dynamic address {address}."
        );
        return client.set_request_address(Some(address));
    }
    Ok(())
}

/// By the setting, or by a property of the device, for those that cannot receive anything else before they have an address.
fn link_needs_dhcp_broadcast(link: &Link, network: &Network) -> bool {
    if let Some(b) = network.dhcp_broadcast {
        return b;
    }
    let dev = link.dev.borrow();
    let Some(dev) = &*dev else { return false };
    match dev.property_bool("ID_NET_DHCP_BROADCAST") {
        Ok(b) => {
            log_link_debug!(
                link,
                "DHCPv4 CLIENT: Detected ID_NET_DHCP_BROADCAST='{}'.",
                u8::from(b)
            );
            b
        }
        Err(Errno::ENOENT) => false,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "DHCPv4 CLIENT: Failed to get or parse ID_NET_DHCP_BROADCAST, ignoring"
            );
            false
        }
    }
}

fn dhcp4_set_mac(link: &Link, client: &DhcpClient) -> Result {
    let bcast_addr = link.bcast_addr.borrow();
    let bcast_addr = Some(bcast_addr.bytes()).filter(|a| !a.is_empty());
    client.set_mac(link.hw_addr.borrow().bytes(), bcast_addr, link.iftype)
}

/// What a client that does not have to be anonymous sends.
fn dhcp4_configure_details(
    m: &Manager,
    link: &Link,
    network: &Network,
    client: &DhcpClient,
) -> Result {
    let failed = |what: &'static str| {
        move |e: Errno| log_link_debug_errno!(link, e, "DHCPv4 CLIENT: Failed to set {what}")
    };
    dhcp4_set_request_address(m, link, network, client)
        .map_err(failed("initial DHCPv4 address"))?;

    for (wanted, option, what) in [
        (network.dhcp_use_mtu, SD_DHCP_OPTION_MTU_INTERFACE, "MTU"),
        (
            network.dhcp_use_routes,
            SD_DHCP_OPTION_STATIC_ROUTE,
            "static route",
        ),
        (
            network.dhcp_use_routes,
            SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE,
            "classless static route",
        ),
        (
            link_get_use_domains(m, link, SOURCE) != UseDomains::No,
            SD_DHCP_OPTION_DOMAIN_SEARCH,
            "domain search list",
        ),
        (
            link_get_use_ntp(link, SOURCE),
            SD_DHCP_OPTION_NTP_SERVER,
            "NTP server",
        ),
        (
            network.dhcp_use_sip,
            SD_DHCP_OPTION_SIP_SERVER,
            "SIP server",
        ),
        (link_get_use_dnr(link, SOURCE), SD_DHCP_OPTION_V4_DNR, "DNR"),
        (
            network.dhcp_use_captive_portal,
            SD_DHCP_OPTION_DHCP_CAPTIVE_PORTAL,
            "captive portal",
        ),
        (
            network.dhcp_use_timezone,
            SD_DHCP_OPTION_TZDB_TIMEZONE,
            "timezone",
        ),
        (network.dhcp_use_6rd, SD_DHCP_OPTION_6RD, "6rd"),
        // Off by default as long as we do not support 464XLAT, https://github.com/systemd/systemd/issues/30891.
        (
            network.dhcp_ipv6_only_mode == Some(true),
            SD_DHCP_OPTION_IPV6_ONLY_PREFERRED,
            "IPv6-only preferred option",
        ),
    ] {
        if wanted {
            client.set_request_option(option).map_err(|e| {
                log_link_debug_errno!(
                    link,
                    e,
                    "DHCPv4 CLIENT: Failed to set request flag for {what}"
                )
            })?;
        }
    }
    for option in &network.dhcp_request_options {
        let set = u8::try_from(*option)
            .ok()
            .ok_or(Errno::EINVAL)
            .and_then(|o| client.set_request_option(o));
        set.map_err(|e| {
            log_link_debug_errno!(
                link,
                e,
                "DHCPv4 CLIENT: Failed to set request flag for '{option}'"
            )
        })?;
    }

    client
        .set_extra_options(Some(Rc::new(network.dhcp_extra_options.clone())))
        .map_err(failed("extra options"))?;
    client
        .set_vendor_options(Some(Rc::new(network.dhcp_vendor_options.clone())))
        .map_err(failed("vendor options"))?;
    dhcp4_set_hostname(link, network, client)?;
    if let Some(identifier) = &network.dhcp_vendor_class_identifier {
        client
            .set_vendor_class_identifier(Some(identifier))
            .map_err(failed("vendor class identifier"))?;
    }
    if let Some(mudurl) = &network.dhcp_mudurl {
        client.set_mud_url(mudurl).map_err(failed("MUD URL"))?;
    }
    client
        .set_user_class(&network.dhcp_user_class)
        .map_err(failed("user class"))
}

fn dhcp4_configure(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = &*link_network(link)?;
    if link.dhcp_client.borrow().is_some() {
        log_link_debug!(link, "DHCPv4 client is already configured.");
        return Err(Errno::EBUSY);
    }
    let client = DhcpClient::new();
    link.dhcp_client.replace(Some(Rc::clone(&client)));

    let failed = |what: &'static str| {
        move |e: Errno| log_link_debug_errno!(link, e, "DHCPv4 CLIENT: Failed to {what}")
    };
    client
        .set_anonymize(network.dhcp_anonymize)
        .map_err(failed("anonymize requests"))?;
    client.set_bootp(network.dhcp_use_bootp).map_err(|e| {
        let what = enable_disable(network.dhcp_use_bootp);
        log_link_debug_errno!(link, e, "DHCPv4 CLIENT: Failed to {what} BOOTP")
    })?;
    client.set_send_release(network.dhcp_send_release);
    client
        .attach_event(0)
        .map_err(failed("attach event to DHCPv4 client"))?;
    client.attach_device(link.dev.borrow().clone());
    client.set_rapid_commit(network.dhcp_use_rapid_commit == Some(true));
    dhcp4_set_mac(link, &client).map_err(failed("set MAC address"))?;
    client
        .set_ifindex(link.ifindex)
        .map_err(failed("set ifindex"))?;

    let weak = Rc::downgrade(link);
    client.set_callback(Some(Rc::new(move |m, client, event| {
        match weak.upgrade() {
            Some(link) => dhcp4_handler(m, &link, client, event),
            None => Ok(()),
        }
    })));
    client
        .set_request_broadcast(link_needs_dhcp_broadcast(link, network))
        .map_err(failed("set request flag for broadcast"))?;
    let weak: Weak<Link> = Rc::downgrade(link);
    client.set_state_callback(Some(Rc::new(move |m, _, _| {
        if let Some(link) = weak.upgrade() {
            let _ = dhcp_client_callback_bus(m, &link);
        }
    })));
    if link.mtu.get() > 0 {
        client.set_mtu(link.mtu.get()).map_err(failed("set MTU"))?;
    }

    if !network.dhcp_anonymize {
        dhcp4_configure_details(m, link, network, &client)?;
    }

    if network.dhcp_client_port > 0 {
        client
            .set_client_port(network.dhcp_client_port)
            .map_err(failed("set listen port"))?;
    }
    if network.dhcp_port > 0 {
        client
            .set_port(network.dhcp_port)
            .map_err(failed("set server port"))?;
    }
    if network.dhcp_max_attempts > 0 {
        client
            .set_max_attempts(network.dhcp_max_attempts)
            .map_err(failed("set max attempts"))?;
    }
    if let Some(service_type) = network
        .dhcp_ip_service_type
        .and_then(|t| u8::try_from(t).ok())
    {
        client
            .set_ip_service_type(service_type)
            .map_err(failed("set IP service type"))?;
    }
    if let Some(priority) = network.dhcp_socket_priority {
        client
            .set_socket_priority(priority)
            .map_err(failed("set socket priority"))?;
    }
    if network.dhcp_fallback_lease_lifetime_usec > 0 {
        client
            .set_fallback_lease_lifetime(network.dhcp_fallback_lease_lifetime_usec)
            .map_err(failed("set fallback lease lifetime"))?;
    }
    dhcp4_set_client_identifier(m, link, network, &client)
}

pub fn dhcp4_update_mac(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(client) = link_client(link) else {
        return Ok(());
    };
    let restart = client.is_running();
    client.stop(m);
    dhcp4_set_mac(link, &client)?;
    dhcp4_set_client_identifier(m, link, &*link_network(link)?, &client)?;
    if restart {
        dhcp4_start(m, link)?;
    }
    Ok(())
}

pub fn dhcp4_update_ipv6_connectivity(m: &mut Manager, link: &Rc<Link>) -> Result {
    // Upstream goes on if the setting was not made, which does no harm: without it the client never waits.
    if link
        .network()
        .is_none_or(|n| n.dhcp_ipv6_only_mode == Some(false))
    {
        return Ok(());
    }
    let Some(client) = link_client(link) else {
        return Ok(());
    };

    let have = link_has_ipv6_connectivity(m, link);
    client.set_ipv6_connectivity(m, have);

    // It may have been stopped because there was IPv6.
    if !have && !client.is_running() {
        dhcp4_start_full(m, link, false)?;
    }
    Ok(())
}

/// Whether the client was started. It is not if it runs already, or if it could not do anything.
pub fn dhcp4_start_full(
    m: &mut Manager,
    link: &Rc<Link>,
    set_ipv6_connectivity: bool,
) -> Result<bool> {
    // While we stop, IPv6 may go away, which is no reason to get an address, https://github.com/systemd/systemd/issues/39299.
    if m.state.get() != ManagerState::Running {
        return Ok(false);
    }
    let Some(client) = link_client(link) else {
        return Ok(false);
    };
    if !link_dhcp_enabled_by_bearer(m, link, AF_INET)
        || !link_has_carrier(link)
        || client.is_running()
    {
        return Ok(false);
    }
    client.start(m)?;
    if set_ipv6_connectivity {
        dhcp4_update_ipv6_connectivity(m, link)?;
    }
    Ok(true)
}

pub fn dhcp4_start(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    dhcp4_start_full(m, link, true)
}

pub fn dhcp4_renew(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(client) = link_client(link) else {
        return Ok(());
    };
    // Because of IPv6, it may have been stopped, or be waiting.
    if client.is_waiting_for_ipv6_connectivity() {
        client.stop(m);
    }
    if !client.is_running() {
        return dhcp4_start(m, link).map(drop);
    }
    client.send_renew(m)
}

fn dhcp4_configure_duid(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    if link_network(link)?.dhcp_client_identifier != Some(DhcpClientIdentifier::Duid) {
        return Ok(true);
    }
    let duid = link_get_duid(m, link, AF_INET);
    dhcp_configure_duid(m, link, &duid)
}

fn dhcp4_process_request(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    if !link_is_ready_to_configure(m, link, false) || !dhcp4_configure_duid(m, link)? {
        return Ok(false);
    }
    dhcp4_configure(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure DHCPv4 client"))?;
    let started = dhcp4_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCPv4 client"))?;
    let acquiring = if started {
        ", acquiring DHCPv4 lease"
    } else {
        ""
    };
    log_link_debug!(link, "DHCPv4 client is configured{acquiring}.");
    Ok(true)
}

pub fn link_request_dhcp4_client(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !link_dhcp4_enabled(m, link) || link.dhcp_client.borrow().is_some() {
        return Ok(());
    }
    link_queue_request(m, link, RequestType::Dhcp4Client, |m, _, link| {
        dhcp4_process_request(m, link)
    })
    .map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to request configuring of the DHCPv4 client"
        )
    })?;
    log_link_debug!(link, "Requested configuring of the DHCPv4 client.");
    Ok(())
}

fn link_should_drop_dhcp4_config(m: &Manager, link: &Rc<Link>, old: Option<&Network>) -> bool {
    if !link_dhcp4_enabled(m, link) {
        return true;
    }
    // BOOTP knows no DHCPRELEASE, so the lease that is there has to be released with everything that depends on it.
    link.dhcp_client.borrow().is_some()
        && link.network().is_some_and(|n| n.dhcp_use_bootp)
        && old.is_some_and(|old| !old.dhcp_use_bootp && old.dhcp_send_release)
}

/// `network` is the one that the interface had before.
pub fn link_drop_dhcp4_config(
    m: &mut Manager,
    link: &Rc<Link>,
    network: Option<&Rc<Network>>,
) -> Result {
    if link.network().as_ref().map(Rc::as_ptr) == network.map(Rc::as_ptr) {
        return Ok(());
    }

    let mut ret = Ok(());
    if link_should_drop_dhcp4_config(m, link, network.map(|n| &**n)) {
        if let Some(client) = link_client(link) {
            client.stop(m);
        }
        // Not only what the client has just lost: it may have been enabled before we were restarted, but not since.
        ret = dhcp4_remove_address_and_routes(m, link, false);
    }

    // The settings may have changed, so there will be a new one. The lease stays until that has another.
    let client = link.dhcp_client.take();
    if let Some(client) = client {
        client.free(m);
    }
    ret
}

pub fn config_parse_dhcp_client_identifier(
    c: &ParseContext<'_>,
    identifier: &mut Option<DhcpClientIdentifier>,
) -> Result<bool> {
    config_parse_enum(c, identifier, |s| {
        DhcpClientIdentifier::from_string(s).map(Some)
    })
}

/// 0 is the default.
fn config_parse_dhcp_max_attempts(c: &ParseContext<'_>, attempts: &mut u64) -> Result<bool> {
    *attempts = match c.rvalue {
        "" => 0,
        "infinity" => u64::MAX,
        s => match safe_atou64(s) {
            Ok(0) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "{}= must be positive integer or 'infinity', ignoring: {s}",
                    c.lvalue
                );
                return Ok(false);
            }
            Ok(a) => a,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse DHCP maximum attempts, ignoring: {s}"
                );
                return Ok(false);
            }
        },
    };
    Ok(true)
}

fn config_parse_dhcp_ip_service_type(c: &ParseContext<'_>, tos: &mut Option<i32>) -> Result<bool> {
    *tos = match c.rvalue {
        "" => None,
        "none" => Some(0),
        "CS4" => Some(IPTOS_CLASS_CS4),
        "CS6" => Some(IPTOS_CLASS_CS6),
        s => {
            conf_log!(
                c,
                LOG_WARNING,
                "Failed to parse {}=, ignoring assignment: {s}",
                c.lvalue
            );
            return Ok(false);
        }
    };
    Ok(true)
}

fn config_parse_dhcp_socket_priority(
    c: &ParseContext<'_>,
    priority: &mut Option<i32>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *priority = None;
        return Ok(true);
    }
    match safe_atoi(c.rvalue) {
        Ok(a @ 0..=TC_PRIO_MAX) => {
            *priority = Some(a);
            Ok(true)
        }
        Ok(a) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid socket priority, must be in 0…{TC_PRIO_MAX}, ignoring: {a}"
            );
            Ok(false)
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse socket priority, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
    }
}

fn config_parse_dhcp_fallback_lease_lifetime(
    c: &ParseContext<'_>,
    lifetime: &mut Usec,
) -> Result<bool> {
    *lifetime = match c.rvalue {
        "" => 0,
        "forever" | "infinity" => USEC_INFINITY,
        s => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid LeaseLifetime= value, ignoring: {s}"
            );
            return Ok(false);
        }
    };
    Ok(true)
}

fn config_parse_dhcp_label(c: &ParseContext<'_>, label: &mut Option<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        *label = None;
        return Ok(true);
    }
    if !address_label_valid(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Address label is too long or invalid, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *label = Some(c.rvalue.into());
    Ok(true)
}

const SAFE: i32 = ConfigParseStringFlags::SAFE.bits();
const DHCP4: i32 = SOURCE as i32;

sd_basic::config_items! {
    /// [DHCPv4], and [DHCP] from before there was one section for each protocol.
    pub fn network_items(n: &mut Network) {
        "DHCPv4.RequestAddress": config_parse_in_addr_non_null, AF_INET => n.dhcp_request_address;
        "DHCPv4.ClientIdentifier": config_parse_dhcp_client_identifier => n.dhcp_client_identifier;
        "DHCPv4.UseDNS": config_parse_tristate => n.dhcp_use_dns;
        "DHCPv4.UseDNR": config_parse_tristate => n.dhcp_use_dnr;
        "DHCPv4.RoutesToDNS": config_parse_bool => n.dhcp_routes_to_dns;
        "DHCPv4.UseNTP": config_parse_tristate => n.dhcp_use_ntp;
        "DHCPv4.RoutesToNTP": config_parse_bool => n.dhcp_routes_to_ntp;
        "DHCPv4.UseSIP": config_parse_bool => n.dhcp_use_sip;
        "DHCPv4.UseCaptivePortal": config_parse_bool => n.dhcp_use_captive_portal;
        "DHCPv4.UseMTU": config_parse_bool => n.dhcp_use_mtu;
        "DHCPv4.UseHostname": config_parse_bool => n.dhcp_use_hostname;
        "DHCPv4.UseDomains": config_parse_use_domains => n.dhcp_use_domains;
        "DHCPv4.UseRoutes": config_parse_bool => n.dhcp_use_routes;
        "DHCPv4.UseGateway": config_parse_tristate => n.dhcp_use_gateway;
        "DHCPv4.QuickAck": config_parse_bool => n.dhcp_quickack;
        "DHCPv4.RequestOptions": config_parse_dhcp_request_options, AF_INET;
        "DHCPv4.Anonymize": config_parse_bool => n.dhcp_anonymize;
        "DHCPv4.SendHostname": config_parse_dhcp_send_hostname, AF_INET;
        "DHCPv4.BOOTP": config_parse_bool => n.dhcp_use_bootp;
        "DHCPv4.Hostname": config_parse_hostname => n.dhcp_hostname;
        "DHCPv4.Label": config_parse_dhcp_label => n.dhcp_label;
        "DHCPv4.RequestBroadcast": config_parse_tristate => n.dhcp_broadcast;
        "DHCPv4.VendorClassIdentifier": config_parse_string, SAFE => n.dhcp_vendor_class_identifier;
        "DHCPv4.MUDURL": config_parse_mud_url => n.dhcp_mudurl;
        "DHCPv4.MaxAttempts": config_parse_dhcp_max_attempts => n.dhcp_max_attempts;
        "DHCPv4.UserClass": config_parse_dhcp4_user_class => n.dhcp_user_class;
        "DHCPv4.IAID": config_parse_iaid, AF_INET;
        "DHCPv4.DUIDType": config_parse_network_duid_type;
        "DHCPv4.DUIDRawData": config_parse_network_duid_rawdata;
        "DHCPv4.RouteMetric": config_parse_dhcp_route_metric, AF_INET;
        "DHCPv4.RouteTable": config_parse_dhcp_or_ra_route_table, DHCP4;
        "DHCPv4.UseTimezone": config_parse_bool => n.dhcp_use_timezone;
        "DHCPv4.ListenPort": config_parse_uint16 => n.dhcp_client_port;
        "DHCPv4.ServerPort": config_parse_uint16 => n.dhcp_port;
        "DHCPv4.SendRelease": config_parse_bool => n.dhcp_send_release;
        "DHCPv4.SendDecline": config_parse_bool => n.dhcp_send_decline;
        "DHCPv4.DenyList": config_parse_in_addr_prefixes, AF_INET => n.dhcp_deny_listed_ip;
        "DHCPv4.AllowList": config_parse_in_addr_prefixes, AF_INET => n.dhcp_allow_listed_ip;
        "DHCPv4.IPServiceType": config_parse_dhcp_ip_service_type => n.dhcp_ip_service_type;
        "DHCPv4.SocketPriority": config_parse_dhcp_socket_priority => n.dhcp_socket_priority;
        "DHCPv4.SendOption": config_parse_dhcp_option_tlv => n.dhcp_extra_options;
        "DHCPv4.SendVendorOption": config_parse_dhcp_option_tlv => n.dhcp_vendor_options;
        "DHCPv4.RouteMTUBytes": config_parse_mtu, AF_INET => n.dhcp_route_mtu;
        "DHCPv4.InitialCongestionWindow": config_parse_tcp_window => n.dhcp_initial_congestion_window;
        "DHCPv4.InitialAdvertisedReceiveWindow": config_parse_tcp_window => n.dhcp_advertised_receive_window;
        "DHCPv4.FallbackLeaseLifetimeSec":
            config_parse_dhcp_fallback_lease_lifetime => n.dhcp_fallback_lease_lifetime_usec;
        "DHCPv4.Use6RD": config_parse_bool => n.dhcp_use_6rd;
        "DHCPv4.UnassignedSubnetPolicy": config_parse_dhcp_pd_prefix_route_type => n.dhcp_6rd_prefix_route_type;
        "DHCPv4.IPv6OnlyMode": config_parse_tristate => n.dhcp_ipv6_only_mode;
        "DHCPv4.NetLabel": config_parse_string, SAFE => n.dhcp_netlabel;
        "DHCPv4.NFTSet": config_parse_nft_set, NFT_SET_PARSE_NETWORK => n.dhcp_nft_set_context;
        "DHCPv4.RapidCommit": config_parse_tristate => n.dhcp_use_rapid_commit;
        "DHCPv4.BlackList": config_parse_in_addr_prefixes, AF_INET => n.dhcp_deny_listed_ip;
        "DHCPv4.UseDomainName": config_parse_use_domains => n.dhcp_use_domains;
        "DHCPv4.CriticalConnection": config_parse_tristate => n.dhcp_critical;
        "DHCP.ClientIdentifier": config_parse_dhcp_client_identifier => n.dhcp_client_identifier;
        "DHCP.UseDNS": config_parse_tristate => n.compat_dhcp_use_dns;
        "DHCP.UseNTP": config_parse_tristate => n.compat_dhcp_use_ntp;
        "DHCP.UseMTU": config_parse_bool => n.dhcp_use_mtu;
        "DHCP.UseHostname": config_parse_bool => n.dhcp_use_hostname;
        "DHCP.UseDomains": config_parse_use_domains => n.compat_dhcp_use_domains;
        "DHCP.UseDomainName": config_parse_use_domains => n.compat_dhcp_use_domains;
        "DHCP.UseRoutes": config_parse_bool => n.dhcp_use_routes;
        "DHCP.Anonymize": config_parse_bool => n.dhcp_anonymize;
        "DHCP.SendHostname": config_parse_dhcp_send_hostname, AF_UNSPEC;
        "DHCP.Hostname": config_parse_hostname => n.dhcp_hostname;
        "DHCP.RequestBroadcast": config_parse_tristate => n.dhcp_broadcast;
        "DHCP.CriticalConnection": config_parse_tristate => n.dhcp_critical;
        "DHCP.VendorClassIdentifier": config_parse_string, SAFE => n.dhcp_vendor_class_identifier;
        "DHCP.UserClass": config_parse_dhcp4_user_class => n.dhcp_user_class;
        "DHCP.IAID": config_parse_iaid, AF_INET;
        "DHCP.DUIDType": config_parse_network_duid_type;
        "DHCP.DUIDRawData": config_parse_network_duid_rawdata;
        "DHCP.RouteMetric": config_parse_dhcp_route_metric, AF_UNSPEC;
        "DHCP.RouteTable": config_parse_dhcp_or_ra_route_table, DHCP4;
        "DHCP.UseTimezone": config_parse_bool => n.dhcp_use_timezone;
        "DHCP.ListenPort": config_parse_uint16 => n.dhcp_client_port;
        "DHCP.RapidCommit": config_parse_bool => n.dhcp6_use_rapid_commit;
        "DHCP.ForceDHCPv6PDOtherInformation": config_parse_warn_compat, Disabled::Legacy as i32;
    }
}

#[cfg(test)]
#[path = "tests/networkd_dhcp4.rs"]
mod tests;
