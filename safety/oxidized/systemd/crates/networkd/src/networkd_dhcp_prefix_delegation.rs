//! Assigns subnets of the prefixes that a DHCPv6 server delegates, or that the 6RD option of DHCPv4 implies, to the interfaces with
//! DHCPPrefixDelegation=.

use libsystemd_network::sd_dhcp6_lease::Dhcp6Lease;
use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{
    ConfigParseStringFlags, config_parse_bool, config_parse_string, config_parse_uint32,
};
use sd_basic::config_items;
use sd_basic::in_addr_util::{
    InAddrPrefix, in_addr_mask, in_addr_prefix_covers, in_addr_prefix_to_string,
};
use sd_basic::log::{log_enabled, log_get_max_level};
use sd_basic::parse_util::safe_atoux64;
use sd_basic::string_util::strna;
use sd_netlink::firewall_util::{
    NFT_SET_PARSE_NETWORK, NftSetSource, config_parse_nft_set, nfproto_to_string,
    nft_set_element_modify_any, nft_set_element_modify_iprange,
};
use sd_netlink::linux::*;

use crate::netdev::tunnel::dhcp4_pd_create_6rd_tunnel;
use crate::networkd_address::{
    Address, address_configure_handler_internal, address_dup, address_get, address_get_harder,
    address_is_ready, address_remove_and_cancel, format_lifetime, link_mark_addresses,
    link_request_address,
};
use crate::networkd_address_generation::{
    config_parse_address_generation_type, dhcp_pd_generate_addresses, regenerate_address,
};
use crate::networkd_dhcp_common::{
    UPLINK_INDEX_AUTO, UPLINK_INDEX_SELF, config_parse_uplink, link_get_dhcp6_route_table,
};
use crate::networkd_dhcp4::dhcp4_check_ready;
use crate::networkd_dhcp6::dhcp6_check_ready;
use crate::networkd_link::{
    link_check_ready, link_drop_requests, link_enter_failed, link_get_by_index, link_get_by_name,
    link_set_state,
};
use crate::networkd_radv::{link_radv_enabled, radv_add_prefix};
use crate::networkd_route::{
    Route, RouteNetlinkHandler, link_request_route, manager_mark_routes,
    route_configure_handler_internal, route_get, route_remove_and_cancel,
};
use crate::networkd_route_nexthop::{RouteNextHop, route_adjust_nexthops};
use crate::networkd_route_util::{route_is_reject, route_type_from_string, route_type_is_reject};
use crate::networkd_setlink::link_remove;
use crate::prelude::*;

/// Of the subnets that are assigned to interfaces.
const SUBNET_PREFIXLEN: u8 = 64;

pub fn link_dhcp_pd_is_enabled(link: &Link) -> bool {
    link.network().is_some_and(|n| n.dhcp_pd != Some(false))
}

/// Whether `link` gets its prefixes from `target`.
pub fn dhcp_pd_is_uplink(
    _: &Manager,
    link: &Rc<Link>,
    target: &Rc<Link>,
    accept_auto: bool,
) -> bool {
    let Some(network) = link.network().filter(|_| link_dhcp_pd_is_enabled(link)) else {
        return false;
    };
    if let Some(name) = &network.dhcp_pd_uplink_name {
        return *target.ifname() == **name || target.alternative_names.borrow().contains(name);
    }
    match network.dhcp_pd_uplink_index {
        UPLINK_INDEX_AUTO => accept_auto,
        UPLINK_INDEX_SELF => Rc::ptr_eq(link, target),
        index => index > 0 && target.ifindex == index,
    }
}

fn in6_addr_mask(a: Ipv6Addr, prefixlen: u8) -> Ipv6Addr {
    match in_addr_mask(a.into(), prefixlen) {
        IpAddr::V6(a) => a,
        IpAddr::V4(_) => a,
    }
}

fn prefix_to_string(prefix: Ipv6Addr, prefixlen: u8) -> String {
    in_addr_prefix_to_string(prefix.into(), prefixlen.into())
}

/// The subnet that an address or route of us belongs to.
fn subnet_of(a: IpAddr) -> Option<Ipv6Addr> {
    match a {
        IpAddr::V6(a) => Some(in6_addr_mask(a, SUBNET_PREFIXLEN)),
        IpAddr::V4(_) => None,
    }
}

fn dhcp_pd_addresses(link: &Link) -> impl Iterator<Item = Rc<Address>> + use<> {
    link.addresses()
        .into_iter()
        .filter(|a| a.source.get() == NetworkConfigSource::DhcpPd)
}

fn dhcp_pd_routes(m: &Manager, ifindex: i32) -> impl Iterator<Item = Rc<Route>> + use<> {
    m.routes().into_iter().filter(move |r| {
        r.source.get() == NetworkConfigSource::DhcpPd && r.nexthop.ifindex == ifindex
    })
}

fn link_remove_dhcp_pd_subnet_prefix(m: &mut Manager, link: &Rc<Link>, prefix: Ipv6Addr) {
    if m.links_by_dhcp_pd_subnet_prefix
        .get(&prefix)
        .is_some_and(|l| Rc::ptr_eq(l, link))
    {
        m.links_by_dhcp_pd_subnet_prefix.remove(&prefix);
    }
}

fn dhcp_pd_get_assigned_subnet_prefix(
    m: &Manager,
    link: &Link,
    pd_prefix: Ipv6Addr,
    pd_prefix_len: u8,
) -> Option<Ipv6Addr> {
    let network = link.network().filter(|_| link_dhcp_pd_is_enabled(link))?;
    let covers = |a: &IpAddr| in_addr_prefix_covers(pd_prefix.into(), pd_prefix_len, *a);
    let found = if network.dhcp_pd_assign {
        dhcp_pd_addresses(link).map(|a| a.in_addr).find(covers)
    } else {
        dhcp_pd_routes(m, link.ifindex).map(|r| r.dst).find(covers)
    };
    found.and_then(subnet_of)
}

fn dhcp_pd_route_modify_nft_set(m: &Manager, route: &Route, link: &Link, add: bool) {
    let (Some(nfnl), Some(network)) = (&m.nfnl, link.network()) else {
        return;
    };
    // With Assign=yes, this is up to address_modify_nft_set().
    if route.family != AF_INET6
        || route.source.get() != NetworkConfigSource::DhcpPd
        || network.dhcp_pd_assign
    {
        return;
    }

    for nft_set in &network.dhcp_pd_nft_set_context {
        let (nfproto, table, set) = (nft_set.nfproto, &*nft_set.table, &*nft_set.set);
        let r = match nft_set.source {
            NftSetSource::Prefix => nft_set_element_modify_iprange(
                nfnl,
                add,
                nfproto,
                table,
                set,
                route.dst,
                route.dst_prefixlen,
            ),
            NftSetSource::Ifindex => nft_set_element_modify_any(
                nfnl,
                add,
                nfproto,
                table,
                set,
                &link.ifindex.to_ne_bytes(),
            ),
            // network_adjust_dhcp_prefix_delegation() warned about addresses, the parser does not accept the others.
            _ => continue,
        };
        let family = strna(nfproto_to_string(nfproto));
        let prefix = in_addr_prefix_to_string(route.dst, route.dst_prefixlen.into());
        match r {
            Err(e) => {
                let what = if add { "add" } else { "delete" };
                log_warning_errno!(
                    e,
                    "Failed to {what} NFT set entry: family {family}, table {table}, set {set}, IP prefix {prefix}, \
                     ignoring"
                );
            }
            Ok(()) => {
                let what = if add { "Added" } else { "Deleted" };
                log_debug!(
                    "{what} NFT set entry: family {family}, table {table}, set {set}, IP prefix {prefix}"
                );
            }
        }
    }
}

/// Removes the subnets from the interface: all of them, or those that were not assigned again after `dhcp_pd_prepare()`.
pub fn dhcp_pd_remove(m: &mut Manager, link: &Rc<Link>, only_marked: bool) -> Result {
    let Some(network) = link.network().filter(|_| link_dhcp_pd_is_enabled(link)) else {
        return Ok(());
    };

    if !only_marked {
        link.dhcp_pd_configured.set(false);
    }

    let forget = |m: &mut Manager, prefix: Option<Ipv6Addr>| {
        let Some(prefix) = prefix else { return };
        if let Some(radv) = &*link.radv.borrow() {
            radv.remove_prefix(prefix, SUBNET_PREFIXLEN);
        }
        link_remove_dhcp_pd_subnet_prefix(m, link, prefix);
    };

    let mut ret = Ok(());
    if network.dhcp_pd_assign {
        for address in dhcp_pd_addresses(link).filter(|a| !only_marked || a.is_marked()) {
            forget(m, subnet_of(address.in_addr));
            ret = ret.and(address_remove_and_cancel(m, &address, link));
        }
    } else {
        for route in dhcp_pd_routes(m, link.ifindex).filter(|r| !only_marked || r.is_marked()) {
            forget(m, subnet_of(route.dst));
            dhcp_pd_route_modify_nft_set(m, &route, link, false);
            ret = ret.and(route_remove_and_cancel(m, &route));
        }
    }

    if !only_marked {
        // The lease is lost or the client was stopped, hence nothing that is still pending is wanted.
        ret = ret.and(link_drop_requests(
            m,
            link,
            Some(NetworkConfigSource::DhcpPd),
        ));
    }
    ret
}

fn dhcp_pd_address_ready_callback(m: &mut Manager, link: &Rc<Link>, _: &Rc<Address>) -> Result {
    dhcp_pd_addresses(link).for_each(|a| a.callback.set(None));
    dhcp_pd_check_ready(m, link)
}

fn dhcp_pd_check_ready(m: &mut Manager, link: &Rc<Link>) -> Result {
    if link.dhcp_pd_messages.get() > 0 {
        log_link_debug!(
            link,
            "dhcp_pd_check_ready(): DHCP-PD addresses and routes are not set."
        );
        return Ok(());
    }

    if link.network().is_some_and(|n| n.dhcp_pd_assign)
        && !dhcp_pd_addresses(link).any(|a| address_is_ready(link, &a))
    {
        dhcp_pd_addresses(link).for_each(|a| a.callback.set(Some(dhcp_pd_address_ready_callback)));
        log_link_debug!(link, "dhcp_pd_check_ready(): no DHCP-PD address is ready.");
        return Ok(());
    }

    link.dhcp_pd_configured.set(true);
    log_link_debug!(link, "DHCP-PD addresses and routes set.");

    dhcp_pd_remove(m, link, true)?;
    link_check_ready(m, link);
    Ok(())
}

fn dhcp_pd_route_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Rc<Route>,
) -> Result {
    if !route_configure_handler_internal(m, message, req, route)? {
        return Ok(());
    }
    dhcp_pd_route_modify_nft_set(m, route, link, true);
    if dhcp_pd_check_ready(m, link).is_err() {
        link_enter_failed(m, link);
    }
    Ok(())
}

/// Requests the route. `configured` is cleared if it is a new one.
fn request_route(
    m: &mut Manager,
    link: &Rc<Link>,
    mut route: Route,
    counter: &Counter,
    configured: &Cell<bool>,
    handler: RouteNetlinkHandler,
) -> Result {
    route_adjust_nexthops(m, &mut route, link);
    match route_get(m, &route) {
        None => configured.set(false),
        Some(existing) => existing.unmark(),
    }
    link_request_route(m, link, &route, Some(counter), Some(handler)).map(drop)
}

fn dhcp_pd_request_route(
    m: &mut Manager,
    link: &Rc<Link>,
    prefix: Ipv6Addr,
    lifetime_usec: Usec,
) -> Result {
    let Some(network) = link.network().filter(|n| !n.dhcp_pd_assign) else {
        return Ok(());
    };
    let route = Route {
        source: Cell::new(NetworkConfigSource::DhcpPd),
        family: AF_INET6,
        dst: prefix.into(),
        dst_prefixlen: SUBNET_PREFIXLEN,
        protocol: RTPROT_DHCP,
        priority: network.dhcp_pd_route_metric,
        lifetime_usec: Cell::new(lifetime_usec),
        ..Route::default()
    };
    request_route(
        m,
        link,
        route,
        &link.dhcp_pd_messages,
        &link.dhcp_pd_configured,
        dhcp_pd_route_handler,
    )
    .map_err(|e| log_link_error_errno!(link, e, "Failed to request DHCP-PD prefix route"))
}

fn dhcp_pd_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)?
        && dhcp_pd_check_ready(m, link).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

fn log_dhcp_pd_address(m: &Manager, link: &Rc<Link>, address: &Address) {
    let log_level = if address_get_harder(m, link, address).is_some() {
        LOG_DEBUG
    } else {
        LOG_INFO
    };
    // Upstream's condition, which leaves out new addresses if debug messages are enabled.
    if log_level < log_get_max_level() {
        return;
    }
    log_link_full!(
        link,
        log_level,
        "DHCP-PD address {} (valid {}, preferred {})",
        in_addr_prefix_to_string(address.in_addr, address.prefixlen.get().into()),
        format_lifetime(address.lifetime_valid_usec.get()),
        format_lifetime(address.lifetime_preferred_usec.get())
    );
}

fn dhcp_pd_request_address_one(m: &mut Manager, address: &Address, link: &Rc<Link>) -> Result {
    log_dhcp_pd_address(m, link, address);

    match address_get(link, address) {
        None => link.dhcp_pd_configured.set(false),
        Some(existing) => existing.unmark(),
    }
    link_request_address(
        m,
        link,
        address,
        Some(&link.dhcp_pd_messages),
        Some(dhcp_pd_address_handler),
    )
    .map(drop)
}

/// Chooses another address if possible, after a duplicate of this one was found.
pub fn dhcp_pd_reconfigure_address(
    m: &mut Manager,
    address: &Rc<Address>,
    link: &Rc<Link>,
) -> Result {
    let mut address = address_dup(address);
    if !regenerate_address(&mut address, link)? {
        return Ok(());
    }
    dhcp_pd_request_address_one(m, &address, link)?;

    if !link.dhcp_pd_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
    }
    link_check_ready(m, link);
    Ok(())
}

fn dhcp_pd_request_address(
    m: &mut Manager,
    link: &Rc<Link>,
    prefix: Ipv6Addr,
    lifetime_preferred_usec: Usec,
    lifetime_valid_usec: Usec,
) -> Result {
    let Some(network) = link.network().filter(|n| n.dhcp_pd_assign) else {
        return Ok(());
    };

    let tokens_by_address = dhcp_pd_generate_addresses(link, prefix).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to generate addresses for acquired DHCP delegated prefix"
        )
    })?;
    for (a, token) in tokens_by_address {
        let address = Address {
            source: Cell::new(NetworkConfigSource::DhcpPd),
            lifetime_preferred_usec: Cell::new(lifetime_preferred_usec),
            lifetime_valid_usec: Cell::new(lifetime_valid_usec),
            flags: Cell::new(if network.dhcp_pd_manage_temporary_address {
                IFA_F_MANAGETEMPADDR
            } else {
                0
            }),
            route_metric: Cell::new(network.dhcp_pd_route_metric),
            token: RefCell::new(Some(token)),
            netlabel: RefCell::new(network.dhcp_pd_netlabel.clone()),
            ..Address::new(a.into(), SUBNET_PREFIXLEN)
        };
        dhcp_pd_request_address_one(m, &address, link).map_err(|e| {
            log_link_error_errno!(link, e, "Failed to request DHCP delegated prefix address")
        })?;
    }
    Ok(())
}

/// How many subnets there are in a delegated prefix.
fn n_subnets(pd_prefix_len: u8) -> u128 {
    1 << SUBNET_PREFIXLEN.saturating_sub(pd_prefix_len)
}

/// The prefix of the subnet with that number. `ERANGE` if there are not as many.
fn dhcp_pd_calculate_subnet_prefix(
    pd_prefix: Ipv6Addr,
    pd_prefix_len: u8,
    subnet_id: u64,
) -> Result<Ipv6Addr> {
    let subnet_id = u128::from(subnet_id);
    if subnet_id >= n_subnets(pd_prefix_len) {
        return Err(Errno::ERANGE);
    }
    Ok(Ipv6Addr::from_bits(pd_prefix.to_bits() | subnet_id << 64))
}

/// `ERANGE` if there is no subnet for the interface.
fn dhcp_pd_get_preferred_subnet_prefix(
    m: &mut Manager,
    link: &Rc<Link>,
    pd_prefix: Ipv6Addr,
    pd_prefix_len: u8,
) -> Result<Ipv6Addr> {
    if let Some(subnet_id) = link.network().and_then(|n| n.dhcp_pd_subnet_id) {
        return dhcp_pd_calculate_subnet_prefix(pd_prefix, pd_prefix_len, subnet_id).inspect_err(
            |_| {
                log_link_warning!(
                    link,
                    "subnet id {subnet_id} is out of range. Only have {} subnets.",
                    n_subnets(pd_prefix_len)
                );
            },
        );
    }

    if let Some(prefix) = dhcp_pd_get_assigned_subnet_prefix(m, link, pd_prefix, pd_prefix_len) {
        return Ok(prefix);
    }

    // Without a preference, take the first one that is free. The numbers that are configured somewhere are not, even if there is no
    // such interface yet.
    for n in 0..=u64::MAX {
        let prefix =
            dhcp_pd_calculate_subnet_prefix(pd_prefix, pd_prefix_len, n).inspect_err(|e| {
                log_link_warning_errno_field!(
                    link,
                    e,
                    "Couldn't find a suitable prefix. Ran out of address space."
                );
            })?;
        if m.dhcp_pd_subnet_ids.contains(&n) {
            continue;
        }
        if m.links_by_dhcp_pd_subnet_prefix
            .get(&prefix)
            .is_none_or(|l| Rc::ptr_eq(l, link))
        {
            m.links_by_dhcp_pd_subnet_prefix
                .insert(prefix, Rc::clone(link));
            return Ok(prefix);
        }
    }
    Err(Errno::ERANGE)
}

fn dhcp_pd_assign_subnet_prefix(
    m: &mut Manager,
    link: &Rc<Link>,
    pd_prefix: Ipv6Addr,
    pd_prefix_len: u8,
    lifetime_preferred_usec: Usec,
    lifetime_valid_usec: Usec,
    is_uplink: bool,
) -> Result {
    let prefix = match dhcp_pd_get_preferred_subnet_prefix(m, link, pd_prefix, pd_prefix_len) {
        Err(Errno::ERANGE) => return Ok(()),
        r => r?,
    };
    let pretty = prefix_to_string(prefix, SUBNET_PREFIXLEN);

    if link_radv_enabled(link) && link.network().is_some_and(|n| n.dhcp_pd_announce) {
        if is_uplink {
            log_link_debug!(link, "Ignoring Announce= setting on upstream interface.");
        } else {
            radv_add_prefix(
                m,
                link,
                prefix,
                SUBNET_PREFIXLEN,
                lifetime_preferred_usec,
                lifetime_valid_usec,
            )
            .map_err(|e| {
                log_link_warning_errno!(
                    link,
                    e,
                    "Failed to assign/update prefix {pretty} to IPv6 Router Advertisement"
                )
            })?;
        }
    }

    dhcp_pd_request_route(m, link, prefix, lifetime_valid_usec).map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to assign/update route for prefix {pretty}")
    })?;
    dhcp_pd_request_address(
        m,
        link,
        prefix,
        lifetime_preferred_usec,
        lifetime_valid_usec,
    )
    .map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to assign/update address for prefix {pretty}"
        )
    })?;

    log_link_debug!(link, "Assigned prefix {pretty}");
    Ok(())
}

/// Returns false if the interface is not to get any subnets now.
fn dhcp_pd_prepare(m: &Manager, link: &Rc<Link>) -> bool {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) || !link_dhcp_pd_is_enabled(link)
    {
        return false;
    }
    if link_radv_enabled(link)
        && link.network().is_some_and(|n| n.dhcp_pd_announce)
        && link.radv.borrow().is_none()
    {
        return false;
    }

    link_mark_addresses(link, NetworkConfigSource::DhcpPd);
    manager_mark_routes(m, Some(link), NetworkConfigSource::DhcpPd);
    true
}

fn dhcp_pd_finalize(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }

    if link.dhcp_pd_messages.get() == 0 {
        link.dhcp_pd_configured.set(false);
        dhcp_pd_remove(m, link, true)?;
    }
    if !link.dhcp_pd_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
    }
    link_check_ready(m, link);
    Ok(())
}

/// Those that keep packets for unassigned subnets from going back to the uplink. In IPv6 they do not have an interface.
fn unreachable_routes(
    m: &Manager,
    source: NetworkConfigSource,
) -> impl Iterator<Item = Rc<Route>> + use<> {
    m.routes().into_iter().filter(move |route| {
        route.source.get() == source
            && route.family == AF_INET6
            && route.nexthop.ifindex == 0
            && route_is_reject(route)
    })
}

fn dhcp_pd_mark_unreachable_route(m: &Manager, source: NetworkConfigSource) {
    unreachable_routes(m, source).for_each(|route| route.mark());
}

/// Failures are logged.
fn dhcp_pd_remove_unreachable_route(
    m: &mut Manager,
    source: NetworkConfigSource,
    only_marked: bool,
) {
    for route in unreachable_routes(m, source).filter(|route| !only_marked || route.is_marked()) {
        let _ = route_remove_and_cancel(m, &route);
    }
}

fn dhcp_pd_prefix_lost(m: &mut Manager, uplink: &Rc<Link>, source: NetworkConfigSource) {
    for link in m.links() {
        if dhcp_pd_is_uplink(m, &link, uplink, true) && dhcp_pd_remove(m, &link, false).is_err() {
            link_enter_failed(m, &link);
        }
    }
    dhcp_pd_remove_unreachable_route(m, source, false);
    uplink.dhcp_pd_prefixes.borrow_mut().clear();
}

pub fn dhcp4_pd_prefix_lost(m: &mut Manager, uplink: &Rc<Link>) {
    dhcp_pd_prefix_lost(m, uplink, NetworkConfigSource::Dhcp4);

    let name = uplink.dhcp4_6rd_tunnel_name.borrow().clone();
    if let Some(tunnel) = name.and_then(|name| link_get_by_name(m, &name).ok()) {
        let _ = link_remove(m, &tunnel);
    }
}

pub fn dhcp6_pd_prefix_lost(m: &mut Manager, uplink: &Rc<Link>) {
    dhcp_pd_prefix_lost(m, uplink, NetworkConfigSource::Dhcp6);
}

fn dhcp4_unreachable_route_handler(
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

fn dhcp6_unreachable_route_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Rc<Route>,
) -> Result {
    if route_configure_handler_internal(m, message, req, route)?
        && dhcp6_check_ready(m, link).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

/// `source` is that of the prefix, either `Dhcp4` or `Dhcp6`.
fn dhcp_request_unreachable_route(
    m: &mut Manager,
    link: &Rc<Link>,
    source: NetworkConfigSource,
    prefix: Ipv6Addr,
    prefixlen: u8,
    lifetime_usec: Usec,
    server_address: IpAddr,
) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let is_dhcp6 = source == NetworkConfigSource::Dhcp6;
    let route_type = if is_dhcp6 {
        network.dhcp6_pd_prefix_route_type
    } else {
        network.dhcp_6rd_prefix_route_type
    };
    if route_type == RTN_UNSPEC {
        return Ok(());
    }

    let pretty = prefix_to_string(prefix, prefixlen);
    if prefixlen >= SUBNET_PREFIXLEN {
        log_link_debug!(
            link,
            "Not adding a blocking route for DHCP delegated prefix {pretty} since the prefix has length >= 64."
        );
        return Ok(());
    }

    let route = Route {
        source: Cell::new(source),
        provider: Cell::new(Some(server_address)),
        family: AF_INET6,
        dst: prefix.into(),
        dst_prefixlen: prefixlen,
        route_type,
        protocol: RTPROT_DHCP,
        priority: IP6_RT_PRIO_USER,
        lifetime_usec: Cell::new(lifetime_usec),
        table: if is_dhcp6 {
            link_get_dhcp6_route_table(link)
        } else {
            RT_TABLE_MAIN
        },
        ..Route::default()
    };
    if is_dhcp6 {
        request_route(
            m,
            link,
            route,
            &link.dhcp6_messages,
            &link.dhcp6_configured,
            dhcp6_unreachable_route_handler,
        )
    } else {
        request_route(
            m,
            link,
            route,
            &link.dhcp4_messages,
            &link.dhcp4_configured,
            dhcp4_unreachable_route_handler,
        )
    }
    .map_err(|e| {
        log_link_error_errno!(
            link,
            e,
            "Failed to request unreachable route for DHCP delegated prefix {pretty}"
        )
    })
}

fn dhcp_pd_prefix_add(link: &Link, prefix: Ipv6Addr, prefixlen: u8) {
    // Prefixes that are too long are remembered as well, so that the warning is not repeated.
    let is_new = link
        .dhcp_pd_prefixes
        .borrow_mut()
        .insert(InAddrPrefix::new(prefix.into(), prefixlen));
    let (log_level, remark) = match prefixlen {
        65.. => (LOG_WARNING, " with prefix length > 64, ignoring."),
        ..48 => (LOG_WARNING, " with prefix length < 48, looks unusual."),
        _ => (LOG_INFO, ""),
    };
    log_link_full!(
        link,
        if is_new { log_level } else { LOG_DEBUG },
        "DHCP: received delegated prefix {}{remark}",
        prefix_to_string(prefix, prefixlen)
    );
}

fn dhcp4_pd_request_default_gateway_on_6rd_tunnel(
    m: &mut Manager,
    link: &Rc<Link>,
    br_address: Ipv4Addr,
    lifetime_usec: Usec,
) -> Result {
    // The address of the border relay, in the last bytes of an IPv6 address.
    let gw = Ipv6Addr::from_bits(br_address.to_bits().into());
    let route = Route {
        source: Cell::new(NetworkConfigSource::DhcpPd),
        family: AF_INET6,
        nexthop: RouteNextHop {
            family: AF_INET6,
            gw: Some(gw.into()),
            ..RouteNextHop::default()
        },
        scope: RT_SCOPE_UNIVERSE,
        protocol: RTPROT_DHCP,
        priority: IP6_RT_PRIO_USER,
        lifetime_usec: Cell::new(lifetime_usec),
        ..Route::default()
    };
    request_route(
        m,
        link,
        route,
        &link.dhcp_pd_messages,
        &link.dhcp_pd_configured,
        dhcp_pd_route_handler,
    )
    .map_err(|e| {
        log_link_debug_errno!(
            link,
            e,
            "Failed to request default gateway for DHCP delegated prefix"
        )
    })
}

/// Appends those bits of the IPv4 address that not all addresses of the domain have in common to its prefix. RFC 5969, section 4.
fn dhcp4_calculate_pd_prefix(
    ipv4address: Ipv4Addr,
    ipv4masklen: u8,
    sixrd_prefix: Ipv6Addr,
    sixrd_prefixlen: u8,
) -> Result<(Ipv6Addr, u8)> {
    let n_bits = 32u8.checked_sub(ipv4masklen).ok_or(Errno::EINVAL)?;
    let pd_prefixlen = n_bits
        .checked_add(sixrd_prefixlen)
        .filter(|l| *l <= 128)
        .ok_or(Errno::EINVAL)?;

    let host = u128::from(ipv4address.to_bits()) & ((1 << n_bits) - 1);
    let host = host.checked_shl(128 - u32::from(pd_prefixlen)).unwrap_or(0);
    Ok((
        Ipv6Addr::from_bits(sixrd_prefix.to_bits() | host),
        pd_prefixlen,
    ))
}

fn dhcp4_pd_assign_subnet_prefix(m: &mut Manager, link: &Rc<Link>, uplink: &Rc<Link>) -> Result {
    let lease = uplink.dhcp_lease.borrow().clone().ok_or(Errno::ENODATA)?;
    let ipv4address = lease
        .get_address()
        .map_err(|e| log_link_warning_errno!(uplink, e, "Failed to get DHCPv4 address"))?;
    let lifetime_usec = lease
        .get_lifetime_timestamp(libc::CLOCK_BOOTTIME)
        .map_err(|e| {
            log_link_warning_errno!(uplink, e, "Failed to get lifetime of DHCPv4 lease")
        })?;
    let sixrd = lease
        .get_6rd()
        .map_err(|e| log_link_warning_errno!(uplink, e, "Failed to get DHCPv4 6rd option"))?;

    let (pd_prefix, pd_prefixlen) = dhcp4_calculate_pd_prefix(
        ipv4address,
        sixrd.ipv4masklen,
        sixrd.prefix,
        sixrd.prefixlen,
    )?;
    if pd_prefixlen > SUBNET_PREFIXLEN || !dhcp_pd_prepare(m, link) {
        return Ok(());
    }

    let is_tunnel = uplink.dhcp4_6rd_tunnel_name.borrow().as_deref() == Some(&*link.ifname());
    if is_tunnel && let Some(br_address) = sixrd.br_addresses.first() {
        dhcp4_pd_request_default_gateway_on_6rd_tunnel(m, link, *br_address, lifetime_usec)?;
    }

    dhcp_pd_assign_subnet_prefix(
        m,
        link,
        pd_prefix,
        pd_prefixlen,
        lifetime_usec,
        lifetime_usec,
        false,
    )?;
    dhcp_pd_finalize(m, link)
}

fn dhcp4_pd_6rd_tunnel_create_handler(
    m: &mut Manager,
    message: &mut Message,
    link: &Rc<Link>,
) -> Result {
    if !matches!(link.state.get(), LinkState::Failed | LinkState::Linger)
        && let Err(e) = message.errno()
    {
        log_link_message_warning_errno!(
            link,
            message,
            e,
            "Failed to create tunnel device for DHCPv4 6rd"
        );
        link_enter_failed(m, link);
    }
    Ok(())
}

/// Calls `assign` for every interface that gets its subnets from the uplink. If that fails for the uplink itself, it is given up:
/// the uplink will enter the failed state, which drops all subnets again.
fn assign_to_downlinks(
    m: &mut Manager,
    uplink: &Rc<Link>,
    assign: fn(&mut Manager, &Rc<Link>, &Rc<Link>) -> Result,
) -> Result {
    for link in m.links() {
        if !dhcp_pd_is_uplink(m, &link, uplink, true) {
            continue;
        }
        if let Err(e) = assign(m, &link, uplink) {
            if Rc::ptr_eq(&link, uplink) {
                return Err(e);
            }
            link_enter_failed(m, &link);
        }
    }
    Ok(())
}

pub fn dhcp4_pd_prefix_acquired(m: &mut Manager, uplink: &Rc<Link>) -> Result {
    let lease = uplink.dhcp_lease.borrow().clone().ok_or(Errno::ENODATA)?;
    let ipv4address = lease
        .get_address()
        .map_err(|e| log_link_warning_errno!(uplink, e, "Failed to get DHCPv4 address"))?;
    let lifetime_usec = lease
        .get_lifetime_timestamp(libc::CLOCK_BOOTTIME)
        .map_err(|e| {
            log_link_warning_errno!(uplink, e, "Failed to get lifetime of DHCPv4 lease")
        })?;
    let server_address = lease.get_server_identifier().map_err(|e| {
        log_link_warning_errno!(uplink, e, "Failed to get server address of DHCPv4 lease")
    })?;
    let sixrd = lease
        .get_6rd()
        .map_err(|e| log_link_warning_errno!(uplink, e, "Failed to get DHCPv4 6rd option"))?;

    if log_enabled(LOG_DEBUG) {
        log_link_debug!(
            uplink,
            "DHCPv4: 6rd option is acquired: IPv4_masklen={}, 6rd_prefix={}, br_address={}",
            sixrd.ipv4masklen,
            prefix_to_string(sixrd.prefix, sixrd.prefixlen),
            sixrd.br_addresses.first().unwrap_or(&Ipv4Addr::UNSPECIFIED)
        );
    }

    let (pd_prefix, pd_prefixlen) = dhcp4_calculate_pd_prefix(
        ipv4address,
        sixrd.ipv4masklen,
        sixrd.prefix,
        sixrd.prefixlen,
    )?;
    dhcp_pd_prefix_add(uplink, pd_prefix, pd_prefixlen);

    let source = NetworkConfigSource::Dhcp4;
    dhcp_pd_mark_unreachable_route(m, source);
    dhcp_request_unreachable_route(
        m,
        uplink,
        source,
        pd_prefix,
        pd_prefixlen,
        lifetime_usec,
        server_address.into(),
    )?;
    dhcp_pd_remove_unreachable_route(m, source, true);

    dhcp4_pd_create_6rd_tunnel(m, uplink, dhcp4_pd_6rd_tunnel_create_handler).map_err(|e| {
        log_link_warning_errno!(uplink, e, "Failed to create or update 6rd SIT tunnel")
    })?;

    assign_to_downlinks(m, uplink, dhcp4_pd_assign_subnet_prefix)
}

/// The prefixes with their lifetimes, the preferred one first, as points in time of CLOCK_BOOTTIME.
fn dhcp6_pd_prefixes(
    lease: &Dhcp6Lease,
) -> impl Iterator<Item = Result<(Ipv6Addr, u8, Usec, Usec)>> {
    lease.pd_prefixes().map(|p| {
        let (preferred, valid) = lease.get_lifetime_timestamp(p, libc::CLOCK_BOOTTIME)?;
        // The server may have sent more than the prefix.
        Ok((
            in6_addr_mask(p.address, p.prefixlen),
            p.prefixlen,
            preferred,
            valid,
        ))
    })
}

fn dhcp6_pd_assign_subnet_prefixes(m: &mut Manager, link: &Rc<Link>, uplink: &Rc<Link>) -> Result {
    let lease = uplink.dhcp6_lease.borrow().clone().ok_or(Errno::ENODATA)?;
    if !dhcp_pd_prepare(m, link) {
        return Ok(());
    }

    let is_uplink = Rc::ptr_eq(link, uplink);
    for prefix in dhcp6_pd_prefixes(&lease) {
        let (pd_prefix, pd_prefix_len, preferred, valid) = prefix?;
        if pd_prefix_len <= SUBNET_PREFIXLEN {
            dhcp_pd_assign_subnet_prefix(
                m,
                link,
                pd_prefix,
                pd_prefix_len,
                preferred,
                valid,
                is_uplink,
            )?;
        }
    }
    dhcp_pd_finalize(m, link)
}

pub fn dhcp6_pd_prefix_acquired(m: &mut Manager, uplink: &Rc<Link>) -> Result {
    let lease = uplink.dhcp6_lease.borrow().clone().ok_or(Errno::ENODATA)?;
    let server_address = lease.get_server_address().into();

    let source = NetworkConfigSource::Dhcp6;
    dhcp_pd_mark_unreachable_route(m, source);
    for prefix in dhcp6_pd_prefixes(&lease) {
        let (pd_prefix, pd_prefix_len, _, valid) = prefix?;
        dhcp_pd_prefix_add(uplink, pd_prefix, pd_prefix_len);
        dhcp_request_unreachable_route(
            m,
            uplink,
            source,
            pd_prefix,
            pd_prefix_len,
            valid,
            server_address,
        )?;
    }
    dhcp_pd_remove_unreachable_route(m, source, true);

    assign_to_downlinks(m, uplink, dhcp6_pd_assign_subnet_prefixes)
}

fn dhcp4_pd_uplink_is_ready(link: &Link) -> bool {
    link.network().is_some_and(|n| n.dhcp_use_6rd)
        && matches!(
            link.state.get(),
            LinkState::Configuring | LinkState::Configured
        )
        && link
            .dhcp_client
            .borrow()
            .as_ref()
            .is_some_and(|c| c.is_running())
        && link
            .dhcp_lease
            .borrow()
            .as_ref()
            .is_some_and(|l| l.has_6rd())
}

fn dhcp6_pd_uplink_is_ready(link: &Link) -> bool {
    link.network().is_some_and(|n| n.dhcp6_use_pd_prefix)
        && matches!(
            link.state.get(),
            LinkState::Configuring | LinkState::Configured
        )
        && link
            .dhcp6_client
            .borrow()
            .as_ref()
            .is_some_and(|c| c.is_running())
        && link
            .dhcp6_lease
            .borrow()
            .as_ref()
            .is_some_and(|l| l.has_pd_prefix())
}

/// The interface that prefixes were delegated to, and whether that was done by DHCPv4 (`AF_INET`) or DHCPv6 (`AF_INET6`). `None` if
/// there is none that is ready.
pub fn dhcp_pd_find_uplink(m: &Manager, link: &Rc<Link>) -> Option<(i32, Rc<Link>)> {
    let ready = |uplink: Rc<Link>| {
        if dhcp4_pd_uplink_is_ready(&uplink) {
            Some((AF_INET, uplink))
        } else if dhcp6_pd_uplink_is_ready(&uplink) {
            Some((AF_INET6, uplink))
        } else {
            None
        }
    };

    let network = link.network()?;
    if let Some(name) = &network.dhcp_pd_uplink_name {
        return ready(link_get_by_name(m, name).ok()?);
    }
    match network.dhcp_pd_uplink_index {
        UPLINK_INDEX_SELF => ready(Rc::clone(link)),
        index if index > 0 => ready(link_get_by_index(m, index).ok()?),
        // This assumes that there is at most one.
        _ => m.links().into_iter().find_map(ready),
    }
}

pub fn dhcp_request_prefix_delegation(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !link_dhcp_pd_is_enabled(link) {
        return Ok(());
    }
    let Some((family, uplink)) = dhcp_pd_find_uplink(m, link) else {
        return Ok(());
    };

    log_link_debug!(
        link,
        "Requesting subnets of delegated prefixes acquired by DHCPv{} client on {}",
        if family == AF_INET { '4' } else { '6' },
        uplink.ifname()
    );
    if family == AF_INET {
        dhcp4_pd_assign_subnet_prefix(m, link, &uplink)
    } else {
        dhcp6_pd_assign_subnet_prefixes(m, link, &uplink)
    }
}

/// `network` is the previous one. `None` on startup, when it is not known what was there before.
pub fn link_drop_dhcp_pd_config(
    m: &mut Manager,
    link: &Rc<Link>,
    network: Option<&Rc<Network>>,
) -> Result {
    let current = link.network().ok_or(Errno::EINVAL)?;
    if network.is_some_and(|n| Rc::ptr_eq(n, &current)) {
        return Ok(());
    }

    if !link_dhcp_pd_is_enabled(link) {
        return dhcp_pd_remove(m, link, false);
    }

    let Some(previous) = network.filter(|n| n.dhcp_pd != Some(false)) else {
        return Ok(());
    };

    if current.dhcp_pd_assign != previous.dhcp_pd_assign
        || (current.dhcp_pd_assign
            && (current.dhcp_pd_manage_temporary_address
                != previous.dhcp_pd_manage_temporary_address
                || current.dhcp_pd_tokens != previous.dhcp_pd_tokens))
        || current.dhcp_pd_subnet_id != previous.dhcp_pd_subnet_id
        || current.dhcp_pd_route_metric != previous.dhcp_pd_route_metric
        || current.dhcp_pd_uplink_index != previous.dhcp_pd_uplink_index
        || current.dhcp_pd_uplink_name != previous.dhcp_pd_uplink_name
    {
        return dhcp_pd_remove(m, link, false);
    }
    Ok(())
}

pub fn network_adjust_dhcp_prefix_delegation(_: &Manager, network: &mut Network) {
    if network.dhcp_pd == Some(false) || network.dhcp_pd_assign {
        return;
    }
    // There are only routes then.
    if network
        .dhcp_pd_nft_set_context
        .iter()
        .any(|nft_set| nft_set.source == NftSetSource::Address)
    {
        log_warning!(
            "{}: In [DHCPPrefixDelegation] section, when Assign= is disabled, NFTSet=address:... is not supported and \
             will be ignored.",
            network.filename
        );
    }
}

fn config_parse_dhcp_pd_subnet_id(c: &ParseContext<'_>, p: &mut Option<u64>) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    if rvalue.is_empty() || rvalue == "auto" {
        *p = None;
        return Ok(true);
    }
    match safe_atoux64(rvalue) {
        Ok(t) if i64::try_from(t).is_ok() => {
            *p = Some(t);
            return Ok(true);
        }
        Ok(_) => conf_log!(
            c,
            LOG_WARNING,
            "Invalid subnet id '{rvalue}', ignoring assignment."
        ),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {lvalue}=, ignoring assignment: {rvalue}"
            );
        }
    }
    Ok(false)
}

/// For what is delegated by DHCPv6, and by DHCPv4 with 6RD. `RTN_UNSPEC` stands for no route.
pub fn config_parse_dhcp_pd_prefix_route_type(c: &ParseContext<'_>, p: &mut u8) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    *p = match rvalue {
        "" => RTN_UNREACHABLE,
        "none" => RTN_UNSPEC,
        _ => match route_type_from_string(rvalue) {
            Some(t) if route_type_is_reject(t) => t,
            Some(_) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid route type is specified to {lvalue}=, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
            None => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse {lvalue}=, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
        },
    };
    Ok(true)
}

config_items! {
    /// [DHCPPrefixDelegation], also with its old name.
    pub fn network_items(n: &mut Network) {
        "DHCPPrefixDelegation.UplinkInterface": config_parse_uplink;
        "DHCPPrefixDelegation.SubnetId": config_parse_dhcp_pd_subnet_id => n.dhcp_pd_subnet_id;
        "DHCPPrefixDelegation.Announce": config_parse_bool => n.dhcp_pd_announce;
        "DHCPPrefixDelegation.Assign": config_parse_bool => n.dhcp_pd_assign;
        "DHCPPrefixDelegation.ManageTemporaryAddress": config_parse_bool => n.dhcp_pd_manage_temporary_address;
        "DHCPPrefixDelegation.Token": config_parse_address_generation_type => n.dhcp_pd_tokens;
        "DHCPPrefixDelegation.RouteMetric": config_parse_uint32 => n.dhcp_pd_route_metric;
        "DHCPPrefixDelegation.NetLabel": config_parse_string, ConfigParseStringFlags::SAFE.bits() => n.dhcp_pd_netlabel;
        "DHCPPrefixDelegation.NFTSet": config_parse_nft_set, NFT_SET_PARSE_NETWORK => n.dhcp_pd_nft_set_context;
        "DHCPv6PrefixDelegation.SubnetId": config_parse_dhcp_pd_subnet_id => n.dhcp_pd_subnet_id;
        "DHCPv6PrefixDelegation.Announce": config_parse_bool => n.dhcp_pd_announce;
        "DHCPv6PrefixDelegation.Assign": config_parse_bool => n.dhcp_pd_assign;
        "DHCPv6PrefixDelegation.ManageTemporaryAddress": config_parse_bool => n.dhcp_pd_manage_temporary_address;
        "DHCPv6PrefixDelegation.Token": config_parse_address_generation_type => n.dhcp_pd_tokens;
        "DHCPv6PrefixDelegation.RouteMetric": config_parse_uint32 => n.dhcp_pd_route_metric;
    }
}

#[cfg(test)]
#[path = "tests/networkd_dhcp_prefix_delegation.rs"]
mod tests;
