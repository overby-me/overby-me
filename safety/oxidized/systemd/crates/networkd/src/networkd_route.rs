//! `networkd-route.c`: routes that files, protocols, or somebody else asks for, and those that the kernel has.

use std::hash::{Hash, Hasher};

use libsystemd_network::event_util::{event_reset_time, event_source_disable_unref, weak_handler};
use libsystemd_network::sd_ndisc_protocol::{
    SD_NDISC_PREFERENCE_HIGH, SD_NDISC_PREFERENCE_LOW, SD_NDISC_PREFERENCE_MEDIUM,
};
use sd_basic::conf_parser::{
    Disabled, by_section_find_unused_line, config_parse_enum, config_parse_mtu,
    config_parse_string, config_parse_tristate, config_parse_warn_compat,
};
use sd_basic::in_addr_util::{
    InAddrPrefix, in_addr_family, in_addr_from_string, in_addr_from_string_auto, in_addr_is_null,
    in_addr_mask, in_addr_prefix_from_string, in_addr_prefix_from_string_auto,
    in_addr_prefix_to_string, in_addr_to_string,
};
use sd_basic::log::log_enabled;
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::string_util::empty_to_na;
use sd_event::{HasEventLoop, SourceId};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::networkd_address::{address_is_ready, manager_get_address};
use crate::networkd_dhcp4::dhcp4_update_ipv6_connectivity;
use crate::networkd_ipv4ll::IPV4LL_ROUTE_METRIC;
use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_by_index, link_is_ready_to_configure,
    link_set_state,
};
use crate::networkd_nexthop::nexthop_get_by_id;
use crate::networkd_queue::{RequestNetlinkHandler, link_requeue_request, remove_request_add};
use crate::networkd_route_metric::*;
use crate::networkd_route_nexthop::*;
use crate::networkd_route_util::*;
use crate::networkd_util::{link_should_mark_config, network_config_state_to_string, usec_to_sec};
use crate::prelude::*;

/// Called with the kernel's reply to the request for a route, see [`route_configure_handler_internal`].
pub type RouteNetlinkHandler =
    fn(&mut Manager, &mut Message, &Rc<Request>, &Rc<Link>, &Rc<Route>) -> Result;

/// Routes are equal, as members of sets, if they are the same to the kernel. What that depends on is plain, except for
/// [`Route::metric`], which matters for IPv4 and must not change once such a route is in a set.
pub struct Route {
    pub section: Option<ConfigSection>,
    /// A setting could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,
    pub provider: Cell<Option<IpAddr>>,

    pub family: i32,
    pub dst_prefixlen: u8,
    /// Only of IPv6.
    pub src_prefixlen: u8,
    /// Only of IPv4.
    pub tos: u8,
    /// `RTPROT_*`
    pub protocol: u8,
    /// `RT_SCOPE_*`, only of IPv4.
    pub scope: u8,
    /// `RTN_*`
    pub route_type: u8,
    /// `RTNH_F_*`
    pub flags: u32,

    /// These are of `family`, or null. A null address may be of the other family until it goes through [`route_dup`].
    pub dst: IpAddr,
    pub src: IpAddr,
    pub prefsrc: IpAddr,
    /// ip(8) calls this the metric.
    pub priority: u32,
    pub table: u32,
    /// Only of IPv6.
    pub pref: u8,

    pub nexthop: RouteNextHop,
    /// If there are several.
    pub nexthops: IndexSet<RouteNextHop>,
    pub nexthop_id: u32,

    pub metric: RefCell<RouteMetric>,

    /// A point in time of CLOCK_BOOTTIME.
    pub lifetime_usec: Cell<Usec>,
    /// If the kernel does not do it.
    pub expire: Cell<Option<SourceId>>,
    pub expiration_managed_by_kernel: Cell<bool>,

    // Only while the file is parsed.
    pub prefsrc_set: bool,
    pub scope_set: bool,
    pub table_set: bool,
    pub priority_set: bool,
    pub protocol_set: bool,
    pub pref_set: bool,
    pub gateway_from_dhcp_or_ra: bool,
    pub gateway_onlink: Option<bool>,
}

crate::networkd_util::impl_config_object!(Route);

/// `None` for null addresses of either family.
fn non_null(a: IpAddr) -> Option<IpAddr> {
    Some(a).filter(|a| !in_addr_is_null(*a))
}

fn null_address(family: i32) -> IpAddr {
    if family == AF_INET6 {
        Ipv6Addr::UNSPECIFIED.into()
    } else {
        Ipv4Addr::UNSPECIFIED.into()
    }
}

impl Route {
    /// How the kernel finds IPv6 routes, see fib6_add(), and also IPv4 routes to begin with, see fib_table_insert().
    fn key(&self) -> (i32, u32, Option<IpAddr>, u8, u32) {
        (
            self.family,
            self.table,
            non_null(self.dst),
            self.dst_prefixlen,
            self.priority,
        )
    }

    /// See fib_find_alias() and fib_find_info(), which also compares the metrics.
    fn key_ipv4(&self) -> (u8, u8, u8, u8, u32, Option<IpAddr>) {
        let flags = self.flags & !RTNH_COMPARE_MASK;
        (
            self.tos,
            self.protocol,
            self.scope,
            self.route_type,
            flags,
            non_null(self.prefsrc),
        )
    }

    fn key_ipv6(&self) -> (Option<IpAddr>, u8) {
        (non_null(self.src), self.src_prefixlen)
    }
}

/// `route_compare_func()`
impl PartialEq for Route {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
            && match self.family {
                AF_INET => {
                    self.key_ipv4() == other.key_ipv4()
                        && *self.metric.borrow() == *other.metric.borrow()
                }
                _ => self.key_ipv6() == other.key_ipv6(),
            }
            && route_nexthops_equal(self, other)
    }
}

impl Eq for Route {}

impl Hash for Route {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
        if self.family == AF_INET {
            self.key_ipv4().hash(state);
            self.metric.borrow().hash(state);
        } else {
            self.key_ipv6().hash(state);
        }
        route_nexthops_hash(self, state);
    }
}

/// `route_new()`
impl Default for Route {
    fn default() -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(NetworkConfigSource::Foreign),
            state: Cell::default(),
            provider: Cell::default(),
            family: AF_UNSPEC,
            dst_prefixlen: 0,
            src_prefixlen: 0,
            tos: 0,
            protocol: RTPROT_UNSPEC,
            scope: RT_SCOPE_UNIVERSE,
            route_type: RTN_UNICAST,
            flags: 0,
            dst: null_address(AF_UNSPEC),
            src: null_address(AF_UNSPEC),
            prefsrc: null_address(AF_UNSPEC),
            priority: 0,
            table: RT_TABLE_MAIN,
            pref: 0,
            nexthop: RouteNextHop::default(),
            nexthops: IndexSet::new(),
            nexthop_id: 0,
            metric: RefCell::default(),
            lifetime_usec: Cell::new(USEC_INFINITY),
            expire: Cell::default(),
            expiration_managed_by_kernel: Cell::default(),
            prefsrc_set: false,
            scope_set: false,
            table_set: false,
            priority_set: false,
            protocol_set: false,
            pref_set: false,
            gateway_from_dhcp_or_ra: false,
            gateway_onlink: None,
        }
    }
}

/// The object of the section. The first call makes it.
fn route_new_static<'a>(
    network: &'a mut Network,
    filename: &str,
    section_line: u32,
) -> Result<&'a mut Route> {
    let section = ConfigSection::new(filename, section_line);
    if !network.routes_by_section.contains_key(&section)
        && network.routes_by_section.len() >= routes_max()
    {
        return Err(Errno::E2BIG);
    }
    let route = network
        .routes_by_section
        .entry(section)
        .or_insert_with_key(|section| {
            Rc::new(Route {
                section: Some(section.clone()),
                source: Cell::new(NetworkConfigSource::Static),
                protocol: RTPROT_STATIC,
                ..Route::default()
            })
        });
    Rc::get_mut(route).ok_or(Errno::EBUSY)
}

/// Whether the manager remembers it, C's `route->manager`.
fn route_is_attached(m: &Manager, route: &Rc<Route>) -> bool {
    m.routes
        .get(route)
        .is_some_and(|existing| Rc::ptr_eq(existing, route))
}

/// Forgets about it.
pub fn route_detach(m: &mut Manager, route: &Rc<Route>) {
    if !route_is_attached(m, route) {
        return;
    }
    route_detach_from_nexthop(m, route);
    m.routes.swap_remove(route);
    event_source_disable_unref(m.event_loop(), &route.expire);
}

pub fn route_get(m: &Manager, route: &Route) -> Option<Rc<Route>> {
    m.routes.get(route).cloned()
}

fn route_get_link(m: &Manager, route: &Route) -> Result<Rc<Link>> {
    if route.nexthop_id == 0 {
        return route_nexthop_get_link(m, &route.nexthop);
    }
    let nh = nexthop_get_by_id(m, route.nexthop_id).ok_or(Errno::ENOENT)?;
    link_get_by_index(m, nh.ifindex)
}

pub fn route_is_bound_to_link(m: &Manager, route: &Route, link: &Link) -> bool {
    route_get_link(m, route).is_ok_and(|l| l.ifindex == link.ifindex)
}

/// Without a copy of the route.
pub fn route_find_request(m: &Manager, route: Rc<Route>) -> Option<Rc<Request>> {
    m.request_queue
        .find(None, RequestType::Route, RequestObject::Route(route))
}

pub fn route_get_request(m: &Manager, route: &Route) -> Option<Rc<Request>> {
    route_find_request(m, Rc::new(route_dup(route, None)))
}

/// The route that a request is about.
pub fn request_get_route(req: &Request) -> Option<&Rc<Route>> {
    match &req.object {
        RequestObject::Route(route) => Some(route),
        _ => None,
    }
}

/// With one of the nexthops instead of all if it is given. The timer stays with the original.
pub fn route_dup(src: &Route, nh: Option<&RouteNextHop>) -> Route {
    let of_family = |a: IpAddr| {
        if in_addr_is_null(a) {
            null_address(src.family)
        } else {
            a
        }
    };
    let mut dest = Route {
        section: None,
        invalid: false,
        source: src.source.clone(),
        state: src.state.clone(),
        provider: src.provider.clone(),
        dst: of_family(src.dst),
        src: of_family(src.src),
        prefsrc: of_family(src.prefsrc),
        nexthop: RouteNextHop::default(),
        nexthops: IndexSet::new(),
        metric: src.metric.clone(),
        lifetime_usec: src.lifetime_usec.clone(),
        expire: Cell::default(),
        expiration_managed_by_kernel: src.expiration_managed_by_kernel.clone(),
        ..*src
    };
    route_nexthops_copy(src, nh, &mut dest);
    dest
}

fn route_to_string(m: &Manager, route: &Route) -> String {
    let prefix = |a: IpAddr, prefixlen: u8| {
        if in_addr_is_null(a) && prefixlen == 0 {
            "n/a".into()
        } else {
            in_addr_prefix_to_string(a, prefixlen.into())
        }
    };
    let flags = route_flags_to_string(route.flags);
    format!(
        "dst: {}, src: {}, {}, prefsrc: {}, table: {}, priority: {}, proto: {}, scope: {}, type: {}, flags: {}",
        prefix(route.dst, route.dst_prefixlen),
        prefix(route.src, route.src_prefixlen),
        route_nexthops_to_string(route),
        non_null(route.prefsrc).map_or_else(|| "n/a".into(), in_addr_to_string),
        manager_get_route_table_to_string(m, route.table, true),
        route.priority,
        route_protocol_full_to_string(route.protocol),
        route_scope_to_string(route.scope),
        route_type_to_string(route.route_type).unwrap_or("n/a"),
        empty_to_na(Some(&flags)),
    )
}

pub fn log_route_debug(route: &Route, str: &str, m: &Manager) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(route.state.get());
    log_link_debug!(
        route_get_link(m, route).ok(),
        "{str} {} route ({}): {}",
        route.source.get(),
        empty_to_na(Some(&state)),
        route_to_string(m, route)
    );
}

fn route_forget(m: &mut Manager, route: &Rc<Route>, msg: &str) {
    if let Some(requested) = route_find_request(m, Rc::clone(route))
        .as_deref()
        .and_then(request_get_route)
    {
        requested.enter_removed();
    }
    let Some(route) = route_get(m, route) else {
        return;
    };
    route.enter_removed();
    log_route_debug(&route, msg, m);
    route_detach(m, &route);
}

fn route_set_netlink_message(route: &Route, message: &mut Message) -> Result {
    if route.dst_prefixlen > 0 {
        message.append_in_addr(RTA_DST, route.dst)?;
        message.route_set_dst_prefixlen(route.dst_prefixlen)?;
    }
    if route.src_prefixlen > 0 {
        message.append_in_addr(RTA_SRC, route.src)?;
        message.route_set_src_prefixlen(route.src_prefixlen)?;
    }
    message.route_set_tos(route.tos)?;
    message.route_set_scope(route.scope)?;
    message.route_set_type(route.route_type)?;
    message.route_set_flags(route.flags & !RTNH_COMPARE_MASK)?;

    message.append_u32(RTA_PRIORITY, route.priority)?;
    if let Some(prefsrc) = non_null(route.prefsrc) {
        message.append_in_addr(RTA_PREFSRC, prefsrc)?;
    }
    if let Ok(table) = u8::try_from(route.table) {
        message.route_set_table(table)?;
    } else {
        message.route_set_table(RT_TABLE_UNSPEC as u8)?;
        message.append_u32(RTA_TABLE, route.table)?;
    }
    message.append_u8(RTA_PREF, route.pref)?;

    route_nexthops_set_netlink_message(route, message)?;
    route_metric_set_netlink_message(&route.metric.borrow(), message)
}

fn route_remove_handler(m: &mut Manager, message: &mut Message, route: &Rc<Route>) -> Result {
    if let Err(e) = message.errno() {
        // Is the route already removed, or the nexthop, or did we forget about the route?
        let expected = e == Errno::ESRCH
            || (e == Errno::EINVAL && route.nexthop_id != 0)
            || !route_is_attached(m, route);
        let level = if expected { LOG_DEBUG } else { LOG_WARNING };
        log_link_message_full_errno!(
            None::<&Link>,
            message,
            level,
            e,
            "Could not drop route, ignoring"
        );

        // If the route cannot be removed, then assume the route is already removed.
        route_forget(m, route, "Forgetting");
    }
    Ok(())
}

pub fn route_remove(m: &mut Manager, route: &Rc<Route>) -> Result {
    if m.state.get() == ManagerState::Stopped {
        // The remove request will not be queued anyway.
        return Ok(());
    }

    let route = route_get(m, route).unwrap_or_else(|| Rc::clone(route));
    log_route_debug(&route, "Removing", m);
    let link = route_get_link(m, &route).ok();

    let (rtnl, mut message) = m
        .rtnl()
        .and_then(|rtnl| {
            let message = Message::new_route(&rtnl, RTM_DELROUTE, route.family, route.protocol)?;
            Ok((rtnl, message))
        })
        .map_err(|e| log_link_warning_errno!(link, e, "Could not create netlink message"))?;
    route_set_netlink_message(&route, &mut message)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not fill netlink message"))?;

    let r = Rc::clone(&route);
    remove_request_add(m, None, &rtnl, message, move |m, message| {
        route_remove_handler(m, message, &r)
    });
    route.enter_removing();
    Ok(())
}

pub fn route_remove_and_cancel(m: &mut Manager, route: &Rc<Route>) -> Result {
    let route = route_get(m, route).unwrap_or_else(|| Rc::clone(route));

    // If the request is already called but we have not received the notification about the request, then explicitly remove the route.
    let mut waiting = false;
    if let Some(req) = route_find_request(m, Rc::clone(&route)) {
        waiting = req.waiting_reply();
        request_detach(m, &req);
        route.cancel_requesting();
    }

    if waiting || (route_is_attached(m, &route) && route.exists()) {
        return route_remove(m, &route);
    }
    Ok(())
}

fn route_expire_handler(route: &Rc<Route>, m: &mut Manager) -> Result {
    if !route_is_attached(m, route) {
        return Ok(());
    }
    if let Err(e) = route_remove(m, route) {
        let link = route_get_link(m, route).ok();
        log_link_warning_errno!(link, e, "Could not remove route");
        if let Some(link) = link {
            link_enter_failed(m, &link);
        }
    }
    Ok(())
}

/// `expires` tells whether the kernel has just said that the route expires.
fn route_setup_timer(m: &mut Manager, route: &Rc<Route>, expires: bool) -> Result {
    if expires {
        route.expiration_managed_by_kernel.set(true);
    }
    let usec = route.lifetime_usec.get();
    if usec == USEC_INFINITY || route.expiration_managed_by_kernel.get() {
        event_source_disable_unref(m.event_loop(), &route.expire);
        return Ok(());
    }

    let handler = weak_handler(route, route_expire_handler);
    event_reset_time(
        m.event_loop(),
        &route.expire,
        libc::CLOCK_BOOTTIME,
        usec,
        0,
        handler,
        0,
        "route-expiration",
    )
    .map_err(|e| {
        let link = route_get_link(m, route).ok();
        log_link_warning_errno!(
            link,
            e,
            "Failed to configure expiration timer for route, ignoring"
        )
    })?;
    log_route_debug(route, "Configured expiration timer for", m);
    Ok(())
}

fn route_update_by_request(route: &Route, requested: &Route) {
    route.provider.set(requested.provider.get());
    route.source.set(requested.source.get());
    route.lifetime_usec.set(requested.lifetime_usec.get());
}

fn route_update_on_existing_one(m: &mut Manager, requested: &Route) -> Result {
    let Some(existing) = route_get(m, requested) else {
        return Ok(());
    };
    route_update_by_request(&existing, requested);
    route_setup_timer(m, &existing, false)?;

    // This may be a bug in the kernel, but the MTU of an IPv6 route can be updated only when the route has an expiration timer managed
    // by the kernel (not by us). See fib6_add_rt2node() in net/ipv6/ip6_fib.c of the kernel.
    if existing.family == AF_INET6 && existing.expiration_managed_by_kernel.get() {
        let mtu = route_metric_get(&requested.metric.borrow(), RTAX_MTU);
        route_metric_set(&mut existing.metric.borrow_mut(), RTAX_MTU, mtu);
    }

    existing.enter_configured();
    Ok(())
}

fn route_update_on_existing(m: &mut Manager, route: &Route) -> Result {
    if route.family == AF_INET || route.nexthops.is_empty() {
        return route_update_on_existing_one(m, route);
    }
    route
        .nexthops
        .iter()
        .try_for_each(|nh| route_update_on_existing_one(m, &route_dup(route, Some(nh))))
}

/// What a [`RouteNetlinkHandler`] does first. Returns false if the route could not be configured, and the link failed.
pub fn route_configure_handler_internal(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    route: &Rc<Route>,
) -> Result<bool> {
    let link = req.link().ok_or(Errno::EINVAL)?;
    let failed = match message.errno() {
        Ok(()) => false,
        // When re-configuring an existing route, kernel does not send RTM_NEWROUTE notification, so here we need to update the state,
        // provider, source, timer, and so on.
        Err(Errno::EEXIST) => route_update_on_existing(m, route)
            .inspect_err(|e| {
                log_link_warning_errno!(link, e, "Failed to update existing route");
            })
            .is_err(),
        Err(e) => {
            log_link_message_warning_errno!(
                link,
                message,
                e,
                "Failed to configure {} route ({})",
                route.source.get(),
                route_to_string(m, route)
            );
            true
        }
    };
    if failed {
        link_enter_failed(m, link);
    }
    Ok(!failed)
}

fn route_configure(m: &mut Manager, route: &Route, lifetime_sec: u32, req: &Rc<Request>) -> Result {
    log_route_debug(route, "Configuring", m);
    let rtnl = m.rtnl()?;
    let mut message = Message::new_route(&rtnl, RTM_NEWROUTE, route.family, route.protocol)?;
    route_set_netlink_message(route, &mut message)?;
    if lifetime_sec != u32::MAX {
        message.append_u32(RTA_EXPIRES, lifetime_sec)?;
    }
    request_call_netlink_async(&rtnl, &mut message, req)
}

/// The route of a request is its key and must not change. If the nexthops have to be adjusted now, there is a new request with the
/// adjusted route in place of this one, and this returns true.
fn route_requeue_request(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Route,
) -> Result<bool> {
    if !route_nexthops_needs_adjust(route) {
        return Ok(false);
    }
    let mut tmp = route_dup(route, None);
    if !route_adjust_nexthops(m, &mut tmp, link) {
        return Ok(false);
    }
    if *route == tmp && route.route_type == tmp.route_type {
        return Ok(false);
    }

    // Why is this necessary? IPv6 routes with different type may be handled as the same. As commented in route_adjust_nexthops(), we
    // need to configure the adjusted type, otherwise we cannot remove the route on reconfigure or so. If we request the new route
    // without detaching the current request, the new request is dropped as a duplicate.
    request_detach(m, req);
    link_requeue_request(m, link, req, RequestObject::Route(Rc::new(tmp)))?;
    Ok(true)
}

fn route_is_ready_to_configure(m: &Manager, route: &Route, link: &Rc<Link>) -> bool {
    if !link_is_ready_to_configure(m, link, false) {
        return false;
    }
    if let Some(prefsrc) = non_null(route.prefsrc)
        && !manager_get_address(m, prefsrc).is_some_and(|(link, a)| address_is_ready(&link, &a))
    {
        return false;
    }
    route_nexthops_is_ready_to_configure(m, route)
}

fn route_process_request(m: &mut Manager, req: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    let route = request_get_route(req).ok_or(Errno::EINVAL)?;
    if !route_is_ready_to_configure(m, route, link) {
        return Ok(false);
    }

    let now_usec = m.event_loop().now(libc::CLOCK_BOOTTIME);
    let sec = usec_to_sec(route.lifetime_usec.get(), now_usec);
    if sec == 0 {
        log_link_debug!(
            link,
            "Refuse to configure {} route with zero lifetime.",
            route.source.get()
        );
        route.cancel_requesting();
        if let Some(existing) = route_get(m, route) {
            existing.cancel_requesting();
        }
        return Ok(true);
    }

    if route_requeue_request(m, req, link, route)? {
        return Ok(true);
    }
    route_configure(m, route, sec, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure route"))?;

    route.enter_configuring();
    if let Some(existing) = route_get(m, route) {
        existing.enter_configuring();
    }
    Ok(true)
}

fn link_request_route_one(
    m: &mut Manager,
    link: &Rc<Link>,
    route: &Route,
    nh: Option<&RouteNextHop>,
    message_counter: Option<&Counter>,
    netlink_handler: Option<RouteNetlinkHandler>,
) -> Result<bool> {
    let mut tmp = route_dup(route, nh);
    route_adjust_nexthops(m, &mut tmp, link);

    let existing = route_get(m, &tmp);
    if let Some(existing) = &existing {
        // For logging below.
        tmp.state.set(existing.state.get());
    }
    log_route_debug(&tmp, "Requesting", m);

    let tmp = Rc::new(tmp);
    let handler = netlink_handler.map(|f| -> RequestNetlinkHandler {
        Rc::new(
            move |m, message, req| match (req.link(), request_get_route(req)) {
                (Some(link), Some(route)) => f(m, message, req, link, route),
                _ => Err(Errno::EINVAL),
            },
        )
    });
    let object = RequestObject::Route(Rc::clone(&tmp));
    let (is_new, _) = link_queue_request_full(
        m,
        link,
        RequestType::Route,
        object,
        route_process_request,
        message_counter,
        handler,
    )?;
    if !is_new {
        return Ok(false);
    }

    tmp.enter_requesting();
    if let Some(existing) = existing {
        existing.enter_requesting();
    }
    Ok(true)
}

/// Queues a request for the route, or one for each nexthop of an IPv6 route. Returns whether there is a new one, for a route that is
/// not split.
pub fn link_request_route(
    m: &mut Manager,
    link: &Rc<Link>,
    route: &Route,
    message_counter: Option<&Counter>,
    netlink_handler: Option<RouteNetlinkHandler>,
) -> Result<bool> {
    if route.family == AF_INET || route_is_reject(route) || route.nexthops.is_empty() {
        return link_request_route_one(m, link, route, None, message_counter, netlink_handler);
    }
    for nh in &route.nexthops {
        link_request_route_one(m, link, route, Some(nh), message_counter, netlink_handler)?;
    }
    Ok(false)
}

fn static_route_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Rc<Route>,
) -> Result {
    if route_configure_handler_internal(m, message, req, route)?
        && link.static_route_messages.get() == 0
    {
        log_link_debug!(link, "Routes set");
        link.static_routes_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

pub fn link_request_static_routes(m: &mut Manager, link: &Rc<Link>, only_ipv4: bool) -> Result {
    let Some(network) = link.network() else {
        return Err(Errno::EINVAL);
    };
    link.static_routes_configured.set(false);

    let wireguard_routes = link
        .netdev()
        .map(|netdev| netdev.wireguard_routes())
        .unwrap_or_default();
    let static_routes = network
        .routes_by_section
        .values()
        .filter(|route| route.source.get() == NetworkConfigSource::Static);
    for route in static_routes.chain(&wireguard_routes) {
        if only_ipv4 && route.family != AF_INET {
            continue;
        }
        link_request_route(
            m,
            link,
            route,
            Some(&link.static_route_messages),
            Some(static_route_handler),
        )?;
    }

    if link.static_route_messages.get() == 0 {
        link.static_routes_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Requesting routes");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

fn process_route_one(m: &mut Manager, is_del: bool, tmp: Route, expires: bool) {
    let tmp = Rc::new(tmp);
    let existing = route_get(m, &tmp);
    let link = route_get_link(m, &tmp).ok();
    let update_dhcp4 = tmp.family == AF_INET6 && tmp.dst_prefixlen == 0;

    if is_del {
        match existing {
            Some(route) => route_forget(m, &route, "Forgetting removed"),
            None => {
                let msg = if m.manage_foreign_routes {
                    "Kernel removed unknown"
                } else {
                    "Ignoring removed"
                };
                log_route_debug(&tmp, msg, m);
            }
        }
    } else {
        let req = route_find_request(m, Rc::clone(&tmp)).filter(|req| req.waiting_reply());
        let is_new = existing.is_none();
        let route = match existing {
            Some(route) => {
                // The kernel does not provide the weight of a single-path route. In such case, it is zero, hence we should not
                // overwrite the known weight of the route.
                let weight = tmp.nexthop.weight.get();
                if weight != 0 {
                    route.nexthop.weight.set(weight);
                }
                route
            }
            None if !m.manage_foreign_routes && req.is_none() => {
                tmp.enter_configured();
                log_route_debug(&tmp, "Ignoring received", m);
                return;
            }
            None => {
                m.routes.insert(Rc::clone(&tmp));
                tmp
            }
        };

        // Also update information that cannot be obtained through netlink notification.
        if let Some(requested) = req.as_deref().and_then(request_get_route) {
            route_update_by_request(&route, requested);

            // We configure IPv6 multipath route separately. When the first path is configured, the kernel does not provide the weight of
            // the path. So, we need to adjust it here.
            if route.nexthop.weight.get() == 0 {
                route.nexthop.weight.set(requested.nexthop.weight.get());
            }
        }

        route_attach_to_nexthop(m, &route);
        route.enter_configured();
        log_route_debug(
            &route,
            if is_new {
                "Received new"
            } else {
                "Received remembered"
            },
            m,
        );
        let _ = route_setup_timer(m, &route, expires);
    }

    if let Some(link) = link.filter(|_| update_dhcp4)
        && let Err(e) = dhcp4_update_ipv6_connectivity(m, &link)
    {
        log_link_warning_errno!(
            link,
            e,
            "Failed to notify IPv6 connectivity to DHCPv4 client"
        );
        link_enter_failed(m, &link);
    }
}

/// An attribute that may be missing.
fn optional<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::ENODATA) => Ok(None),
        r => r.map(Some),
    }
}

/// Logs what is wrong with the message. `None` if its family is none of ours.
fn route_from_netlink_message(message: &Message) -> Result<Option<Route>> {
    macro_rules! get {
        ($value:expr, $($arg:tt)+) => {
            $value.map_err(|e| log_warning_errno!(e, "rtnl: received route message {}, ignoring", format_args!($($arg)+)))?
        };
    }

    let family = get!(message.route_get_family(), "without family");
    if !matches!(family, AF_INET | AF_INET6) {
        log_debug!("rtnl: received route message with invalid family '{family}', ignoring.");
        return Ok(None);
    }
    let address = |attr_type| {
        optional(message.read_in_addr(attr_type, family))
            .map(|a| a.unwrap_or_else(|| null_address(family)))
    };
    let mut route = Route {
        family,
        dst_prefixlen: get!(
            message.route_get_dst_prefixlen(),
            "with invalid destination prefixlen"
        ),
        src_prefixlen: get!(
            message.route_get_src_prefixlen(),
            "with invalid source prefixlen"
        ),
        tos: get!(message.route_get_tos(), "with invalid tos"),
        protocol: get!(message.route_get_protocol(), "without route protocol"),
        scope: get!(message.route_get_scope(), "with invalid scope"),
        route_type: get!(message.route_get_type(), "with invalid type"),
        flags: get!(message.route_get_flags(), "without route flags"),
        dst: get!(address(RTA_DST), "without valid destination"),
        src: get!(address(RTA_SRC), "without valid source"),
        priority: get!(
            optional(message.read_u32(RTA_PRIORITY)),
            "with invalid priority"
        )
        .unwrap_or(0),
        prefsrc: get!(address(RTA_PREFSRC), "without valid preferred source"),
        table: match get!(optional(message.read_u32(RTA_TABLE)), "with invalid table") {
            Some(table) => table,
            None => get!(message.route_get_table(), "with invalid table").into(),
        },
        pref: get!(
            optional(message.read_u8(RTA_PREF)),
            "with invalid preference"
        )
        .unwrap_or(0),
        ..Route::default()
    };
    route_nexthops_read_netlink_message(&mut route, message)?;
    route_metric_read_netlink_message(route.metric.get_mut(), message)?;
    Ok(Some(route))
}

/// `struct rta_cacheinfo`, of which only `rta_expires` is of interest.
const RTA_CACHEINFO_SIZE: usize = 32;

fn message_route_expires(message: &Message) -> Result<bool> {
    let cacheinfo = optional(message.read::<RTA_CACHEINFO_SIZE>(RTA_CACHEINFO)).map_err(|e| {
        log_warning_errno!(e, "rtnl: failed to read RTA_CACHEINFO attribute, ignoring")
    })?;
    Ok(cacheinfo.is_some_and(|c| c[8..12] != [0; 4]))
}

/// Returns whether the message was one about routes.
pub fn manager_rtnl_process_route(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive route message, ignoring"
            );
        }
        return Ok(false);
    }
    let is_del = match message.message_type() {
        RTM_NEWROUTE => false,
        RTM_DELROUTE => true,
        t => {
            log_warning!(
                "rtnl: received unexpected message type {t} when processing route, ignoring."
            );
            return Ok(false);
        }
    };
    let Ok(Some(route)) = route_from_netlink_message(message) else {
        return Ok(false);
    };
    let Ok(expires) = message_route_expires(message) else {
        return Ok(false);
    };

    if route.family == AF_INET || route.nexthops.is_empty() {
        process_route_one(m, is_del, route, expires);
    } else {
        for nh in &route.nexthops {
            process_route_one(m, is_del, route_dup(&route, Some(nh)), expires);
        }
    }
    Ok(true)
}

pub fn manager_mark_routes(m: &Manager, link: Option<&Rc<Link>>, source: NetworkConfigSource) {
    for route in &m.routes {
        if route.source.get() == source
            && link.is_none_or(|link| route_is_bound_to_link(m, route, link))
        {
            route.mark();
        }
    }
}

fn route_by_kernel(route: &Route) -> bool {
    const MULTICAST: IpAddr = IpAddr::V6(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0));
    // Kernels older than v5.11 create the IPv6 multicast with RTPROT_BOOT. Do not touch it.
    route.protocol == RTPROT_KERNEL
        || (route.protocol == RTPROT_BOOT
            && route.family == AF_INET6
            && route.dst_prefixlen == 8
            && route.dst == MULTICAST)
}

pub fn route_can_update(m: &Manager, existing: &Route, requesting: &Route) -> bool {
    if existing != requesting {
        log_route_debug(
            existing,
            "Cannot update route, as the existing route is different",
            m,
        );
        return false;
    }
    let differs = |what: &str, existing: &str, requesting: &str| {
        log_debug!(
            "Cannot update route: existing {what}: {existing}, requesting {what}: {requesting}"
        );
        false
    };

    if existing.family == AF_INET6 {
        if existing.protocol != requesting.protocol {
            let [ex, req] = [existing, requesting].map(|r| route_protocol_to_string(r.protocol));
            return differs("protocol", &ex, &req);
        }
        if existing.route_type != requesting.route_type {
            let [ex, req] =
                [existing, requesting].map(|r| route_type_to_string(r.route_type).unwrap_or("n/a"));
            return differs("type", ex, req);
        }
        if (existing.flags ^ requesting.flags) & !RTNH_COMPARE_MASK != 0 {
            let [ex, req] = [existing, requesting].map(|r| route_flags_to_string(r.flags));
            return differs("flags", &ex, &req);
        }
        if non_null(existing.prefsrc) != non_null(requesting.prefsrc) {
            let [ex, req] = [existing, requesting].map(|r| in_addr_to_string(r.prefsrc));
            return differs("preferred source", &ex, &req);
        }
        if existing.pref != requesting.pref {
            return differs(
                "preference",
                &existing.pref.to_string(),
                &requesting.pref.to_string(),
            );
        }
        let by_kernel = existing.expiration_managed_by_kernel.get();
        if by_kernel && requesting.lifetime_usec.get() == USEC_INFINITY {
            // We cannot disable expiration timer in the kernel.
            let msg = "Cannot update route: the expiration is managed by the kernel and requested lifetime is infinite";
            log_route_debug(existing, msg, m);
            return false;
        }
        if !route_metric_can_update(
            &existing.metric.borrow(),
            &requesting.metric.borrow(),
            by_kernel,
        ) {
            let msg = "Cannot update route: expiration is managed by the kernel or metrics differ";
            log_route_debug(existing, msg, m);
            return false;
        }
    }

    let [ex, req] = [existing, requesting].map(|r| r.nexthop.weight.get());
    if ex != req {
        return differs("weight", &ex.to_string(), &req.to_string());
    }
    true
}

fn link_unmark_route(m: &Manager, link: &Link, route: &Route, nh: Option<&RouteNextHop>) {
    let mut tmp = route_dup(route, nh);
    route_adjust_nexthops(m, &mut tmp, link);
    if let Some(existing) = m.routes.get(&tmp)
        && route_can_update(m, existing, &tmp)
    {
        existing.unmark();
    }
}

/// Removes routes that no interface asks for anymore. With `only_static` those of `link`, too.
pub fn link_drop_routes(m: &mut Manager, link: &Rc<Link>, only_static: bool) -> Result {
    // First, mark all routes.
    for route in &m.routes {
        if route_by_kernel(route)
            || !route.exists()
            || !link_should_mark_config(link, only_static, route.source.get(), route.protocol)
        {
            continue;
        }
        if let Ok(route_link) = route_get_link(m, route)
            && !Rc::ptr_eq(&route_link, link)
        {
            // When we also mark foreign routes, do not mark routes assigned to other interfaces. Otherwise, routes assigned to unmanaged
            // interfaces will be dropped. Note, there is no link for routes with an unreachable type or IPv4 multipath routes. So, the
            // current implementation does not support managing such routes by other daemon or so, unless ManageForeignRoutes=no.
            if !only_static {
                continue;
            }
            // When we mark only static routes, do not mark routes assigned to links that we do not know the assignment of .network files
            // to the interfaces. Otherwise, if an interface is in the pending state, even if the .network file to be assigned to the
            // interface has KeepConfiguration=yes, routes on the interface will be removed. This is especially important when networkd is
            // restarted.
            if !matches!(
                route_link.state.get(),
                LinkState::Unmanaged | LinkState::Configuring | LinkState::Configured
            ) {
                continue;
            }
        }
        route.mark();
    }

    // Then, unmark all routes requested by active links.
    for other in m.links_by_index.values() {
        if (only_static && Rc::ptr_eq(other, link))
            || !matches!(
                other.state.get(),
                LinkState::Configuring | LinkState::Configured
            )
        {
            continue;
        }
        let network = other.network();
        for route in network.iter().flat_map(|n| n.routes_by_section.values()) {
            if route.source.get() != NetworkConfigSource::Static {
                continue;
            }
            if route.family == AF_INET || route.nexthops.is_empty() {
                link_unmark_route(m, other, route, None);
            } else {
                route
                    .nexthops
                    .iter()
                    .for_each(|nh| link_unmark_route(m, other, route, Some(nh)));
            }
        }
        // Also unmark routes requested in .netdev file.
        for route in other
            .netdev()
            .iter()
            .flat_map(|netdev| netdev.wireguard_routes())
        {
            link_unmark_route(m, other, &route, None);
        }
    }

    // Finally, remove all marked routes.
    let marked: Vec<_> = m
        .routes
        .iter()
        .filter(|route| route.is_marked())
        .cloned()
        .collect();
    let mut r = Ok(());
    for route in &marked {
        r = r.and(route_remove(m, route));
    }
    r
}

pub fn link_drop_static_routes(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_drop_routes(m, link, true)
}

pub fn link_drop_unmanaged_routes(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_drop_routes(m, link, false)
}

/// When an interface went down, IPv4 non-local routes bound to the interface are silently removed by the kernel, without any
/// notifications. Let's forget them in that case. Otherwise, when the link goes up later, the configuration order of routes may be
/// confused by the nonexistent routes. See issue #35047.
pub fn link_forget_routes(m: &mut Manager, link: &Link) {
    for route in m.routes() {
        if route.nexthop.ifindex == link.ifindex
            && route.family == AF_INET
            && matches!(
                route.route_type,
                RTN_UNICAST | RTN_BROADCAST | RTN_ANYCAST | RTN_MULTICAST
            )
        {
            route_forget(m, &route, "Forgetting silently removed");
        }
    }
}

fn route_new_for_network(network: &mut Network) -> Result<&mut Route> {
    let filename = network.filename.clone();
    let line = by_section_find_unused_line(network.routes_by_section.keys(), Some(&filename))?;
    route_new_static(network, &filename, line)
}

/// `IPv4LLRoute=`
pub fn network_add_ipv4ll_route(network: &mut Network) -> Result {
    if !network.ipv4ll_route {
        return Ok(());
    }
    let route = route_new_for_network(network)?;
    route.family = AF_INET;
    route.dst = Ipv4Addr::new(169, 254, 0, 0).into();
    route.dst_prefixlen = 16;
    route.scope = RT_SCOPE_LINK;
    route.scope_set = true;
    route.table_set = true;
    route.priority = IPV4LL_ROUTE_METRIC;
    route.protocol = RTPROT_STATIC;
    Ok(())
}

/// `DefaultRouteOnDevice=`
pub fn network_add_default_route_on_device(network: &mut Network) -> Result {
    if !network.default_route_on_device {
        return Ok(());
    }
    let route = route_new_for_network(network)?;
    route.family = AF_INET;
    route.scope = RT_SCOPE_LINK;
    route.scope_set = true;
    route.protocol = RTPROT_STATIC;
    Ok(())
}

/// Completes the settings, and says whether they can be used. `network` is `None` for the routes of WireGuard peers.
pub fn route_section_verify(route: &mut Route, network: Option<&Network>) -> Result {
    if route.invalid {
        return Err(Errno::EINVAL);
    }
    route_section_verify_nexthops(route, network)?;

    if !route.table_set
        && let Some(table) = network
            .and_then(|n| n.vrf.as_ref())
            .and_then(|vrf| vrf.vrf_table())
    {
        route.table = table;
        route.table_set = true;
    }
    if !route.table_set
        && matches!(
            route.route_type,
            RTN_LOCAL | RTN_BROADCAST | RTN_ANYCAST | RTN_NAT
        )
    {
        route.table = RT_TABLE_LOCAL;
    }

    if !route.scope_set && route.family == AF_INET {
        let has_gateway = route.gateway_from_dhcp_or_ra
            || route.nexthop.gateway().is_some()
            || !route.nexthops.is_empty()
            || route.nexthop_id != 0;
        match route.route_type {
            RTN_LOCAL | RTN_NAT => route.scope = RT_SCOPE_HOST,
            RTN_BROADCAST | RTN_ANYCAST | RTN_MULTICAST => route.scope = RT_SCOPE_LINK,
            RTN_UNICAST | RTN_UNSPEC if !has_gateway => route.scope = RT_SCOPE_LINK,
            _ => {}
        }
    }

    if route.family == AF_INET6 {
        if route.scope != RT_SCOPE_UNIVERSE {
            if let Some(section) = &route.section {
                conf_log!(
                    section,
                    LOG_WARNING,
                    "Scope= is specified for IPv6 route. It will be ignored."
                );
            }
            route.scope = RT_SCOPE_UNIVERSE;
        }
        if route.priority == 0 {
            route.priority = IP6_RT_PRIO_USER;
        }
    }
    Ok(())
}

pub fn network_drop_invalid_routes(network: &mut Network) {
    let mut routes = std::mem::take(&mut network.routes_by_section);
    routes.retain(|_, route| {
        Rc::get_mut(route).is_some_and(|route| route_section_verify(route, Some(network)).is_ok())
    });
    network.routes_by_section = routes;
}

fn config_parse_preferred_src(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    // Of booleans, accepts only no. That prohibits prefsrc set by DHCP lease.
    if c.rvalue.is_empty() || parse_boolean(c.rvalue) == Ok(false) {
        route.prefsrc_set = !c.rvalue.is_empty();
        route.prefsrc = null_address(route.family);
        return Ok(true);
    }
    let address = match route.family {
        AF_UNSPEC => in_addr_from_string_auto(c.rvalue),
        family => in_addr_from_string(family, c.rvalue),
    };
    match address {
        Ok(a) => {
            route.family = in_addr_family(a);
            route.prefsrc = a;
            route.prefsrc_set = true;
            Ok(true)
        }
        Err(e) => c.parse_error(e),
    }
}

fn parse_prefix(c: &ParseContext<'_>, route: &mut Route) -> Result<Option<InAddrPrefix>> {
    let prefix = match route.family {
        AF_UNSPEC => in_addr_prefix_from_string_auto(c.rvalue),
        family => in_addr_prefix_from_string(c.rvalue, family),
    };
    match prefix {
        Ok(p) => {
            route.family = p.family();
            Ok(Some(InAddrPrefix::new(
                in_addr_mask(p.address, p.prefixlen),
                p.prefixlen,
            )))
        }
        Err(e) => c.parse_error(e).map(|_| None),
    }
}

fn config_parse_route_destination(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    let Some(p) = parse_prefix(c, route)? else {
        return Ok(false);
    };
    (route.dst, route.dst_prefixlen) = (p.address, p.prefixlen);
    Ok(true)
}

fn config_parse_route_source(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    let Some(p) = parse_prefix(c, route)? else {
        return Ok(false);
    };
    (route.src, route.src_prefixlen) = (p.address, p.prefixlen);
    Ok(true)
}

fn config_parse_route_priority(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    match safe_atou(c.rvalue) {
        Ok(priority) => route.priority = priority,
        Err(e) => return c.parse_error(e),
    }
    route.priority_set = true;
    Ok(true)
}

fn config_parse_route_scope(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    let parsed = config_parse_enum(c, &mut route.scope, route_scope_from_string)?;
    route.scope_set |= parsed;
    Ok(parsed)
}

fn config_parse_route_preference(c: &ParseContext<'_>, route: &mut Route) -> Result<bool> {
    route.pref = match c.rvalue {
        "low" => SD_NDISC_PREFERENCE_LOW,
        "medium" => SD_NDISC_PREFERENCE_MEDIUM,
        "high" => SD_NDISC_PREFERENCE_HIGH,
        _ => return c.parse_error_full(None, false),
    };
    route.pref_set = true;
    Ok(true)
}

/// Has the setting parsed into the route of the section. If that fails, the section is invalid.
fn parse_into(
    c: &ParseContext<'_>,
    network: &mut Network,
    section_line: u32,
    parse: impl FnOnce(&ParseContext<'_>, &mut Route) -> Result<bool>,
) -> Result<bool> {
    let route = match route_new_static(network, c.filename, section_line) {
        Ok(route) => route,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to allocate route, ignoring assignment"
            );
            return Ok(false);
        }
    };
    let r = parse(c, route)?;
    route.invalid |= !r;
    Ok(false)
}

fn config_parse_route_section(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut Route) -> Result<bool>,
) -> Result<bool> {
    parse_into(c, network, c.section_line, parse)
}

fn config_parse_route_table(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let table = manager_get_route_table_from_string(&network.route_table_numbers_by_name, c.rvalue);
    config_parse_route_section(c, network, |c, route| {
        match table {
            Ok(table) => route.table = table,
            Err(e) => return c.parse_error(e),
        }
        route.table_set = true;
        Ok(true)
    })
}

/// `Gateway=` of [Network]: a section for each line. The empty string clears all routes, also those of other sections.
pub fn config_parse_network_gateway(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    if c.rvalue.is_empty() {
        network.routes_by_section.clear();
        return Ok(false);
    }
    parse_into(c, network, c.line, config_parse_gateway_network)
}

fn config_parse_metric(
    c: &ParseContext<'_>,
    network: &mut Network,
    attr: u16,
    parse: fn(&ParseContext<'_>, &mut u32) -> Result<bool>,
) -> Result<bool> {
    config_parse_route_section(c, network, |c, route| {
        config_parse_route_metric(c, route, attr, parse)
    })
}

sd_basic::config_items! {
    /// [Route]
    pub fn network_items(n: &mut Network) {
        "Route.Gateway": |c, n| config_parse_route_section(c, n, config_parse_gateway);
        "Route.Destination": |c, n| config_parse_route_section(c, n, config_parse_route_destination);
        "Route.Source": |c, n| config_parse_route_section(c, n, config_parse_route_source);
        "Route.Metric": |c, n| config_parse_route_section(c, n, config_parse_route_priority);
        "Route.Scope": |c, n| config_parse_route_section(c, n, config_parse_route_scope);
        "Route.PreferredSource": |c, n| config_parse_route_section(c, n, config_parse_preferred_src);
        "Route.Table": config_parse_route_table;
        "Route.GatewayOnLink": |c, n| config_parse_route_section(c, n, |c, r| config_parse_tristate(c, &mut r.gateway_onlink));
        "Route.GatewayOnlink": |c, n| config_parse_route_section(c, n, |c, r| config_parse_tristate(c, &mut r.gateway_onlink));
        "Route.IPv6Preference": |c, n| config_parse_route_section(c, n, config_parse_route_preference);
        "Route.Protocol": |c, n| config_parse_route_section(c, n, |c, r| {
            config_parse_enum(c, &mut r.protocol, route_protocol_from_string)
        });
        "Route.Type": |c, n| config_parse_route_section(c, n, |c, r| {
            config_parse_enum(c, &mut r.route_type, route_type_from_string)
        });
        "Route.MultiPathRoute": |c, n| config_parse_route_section(c, n, |c, r| {
            config_parse_multipath_route(c, &mut r.nexthops)
        });
        "Route.NextHop": |c, n| config_parse_route_section(c, n, |c, r| config_parse_route_nexthop(c, &mut r.nexthop_id));
        "Route.MTUBytes": |c, n| config_parse_metric(c, n, RTAX_MTU, config_parse_mtu);
        "Route.TCPAdvertisedMaximumSegmentSize": |c, n| {
            config_parse_metric(c, n, RTAX_ADVMSS, config_parse_route_metric_advmss)
        };
        "Route.HopLimit": |c, n| config_parse_metric(c, n, RTAX_HOPLIMIT, config_parse_route_metric_hop_limit);
        "Route.InitialCongestionWindow": |c, n| config_parse_metric(c, n, RTAX_INITCWND, config_parse_tcp_window);
        "Route.TCPRetransmissionTimeoutSec": |c, n| {
            config_parse_metric(c, n, RTAX_RTO_MIN, config_parse_route_metric_tcp_rto)
        };
        "Route.InitialAdvertisedReceiveWindow": |c, n| config_parse_metric(c, n, RTAX_INITRWND, config_parse_tcp_window);
        "Route.QuickAck": |c, n| config_parse_metric(c, n, RTAX_QUICKACK, config_parse_route_metric_boolean);
        "Route.TCPCongestionControlAlgorithm": |c, n| config_parse_route_section(c, n, |c, r| {
            config_parse_string(c, &mut r.metric.get_mut().tcp_congestion_control_algo)
        });
        "Route.FastOpenNoCookie": |c, n| {
            config_parse_metric(c, n, RTAX_FASTOPEN_NO_COOKIE, config_parse_route_metric_boolean)
        };
        "Route.TTLPropagate": config_parse_warn_compat, Disabled::Legacy as i32;
    }
}

#[cfg(test)]
#[path = "tests/networkd_route.rs"]
pub(crate) mod tests;
