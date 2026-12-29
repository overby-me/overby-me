//! `networkd-nexthop.c`: objects of the kernel with an ID that routes can refer to instead of having a gateway.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{
    config_parse_bool, config_parse_in_addr_data, config_parse_tristate, config_parse_uint32,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::{in_addr_family, in_addr_is_null, in_addr_to_string};
use sd_basic::log::log_enabled;
use sd_basic::parse_util::safe_atou;
use sd_basic::string_util::{empty_to_na, yes_no};
use sd_netlink::linux::{RTNH_F_ONLINK, RTPROT_KERNEL, RTPROT_STATIC, RTPROT_UNSPEC};
use sd_netlink::netlink_types_rtnl::*;

use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_by_index, link_is_ready_to_configure,
    link_set_state,
};
use crate::networkd_network::section_object;
use crate::networkd_queue::{RequestNetlinkHandler, remove_request_add};
use crate::networkd_route::{
    Route, log_route_debug, request_get_route, route_detach, route_find_request,
};
use crate::networkd_route_util::{gateway_is_ready, route_flags_to_string};
use crate::networkd_util::{link_should_mark_config, network_config_state_to_string};
use crate::prelude::*;

/// Called with the kernel's reply to the request for a nexthop, see [`nexthop_configure_handler_internal`].
pub type NextHopNetlinkHandler =
    fn(&mut Manager, &mut Message, &Rc<Request>, &Rc<Link>, &Rc<NextHop>) -> Result;

/// Equal ones have the same ID.
///
/// The one that the manager remembers is replaced if the kernel changes it while somebody else refers to it. So do not keep a
/// reference, but the ID.
#[derive(Clone)]
pub struct NextHop {
    pub section: Option<ConfigSection>,
    /// A setting could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,
    pub provider: Cell<Option<IpAddr>>,

    pub family: i32,
    pub protocol: u8,
    /// `RTNH_F_*`
    pub flags: u32,

    pub id: u32,
    /// The weights by the ID of the nexthop. They are one less than what ip(8) and files have.
    pub group: IndexMap<u32, u8>,
    pub blackhole: bool,
    pub ifindex: i32,
    pub gw: Option<IpAddr>,

    /// Only while the file is parsed.
    pub onlink: Option<bool>,

    /// The routes that depend on this one, and are gone with it.
    pub routes: RefCell<IndexSet<Rc<Route>>>,
}

crate::networkd_util::impl_config_object!(NextHop);

impl PartialEq for NextHop {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for NextHop {}

impl Hash for NextHop {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// `nexthop_new()`
impl Default for NextHop {
    fn default() -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(NetworkConfigSource::Foreign),
            state: Cell::default(),
            provider: Cell::default(),
            family: AF_UNSPEC,
            protocol: RTPROT_UNSPEC,
            flags: 0,
            id: 0,
            group: IndexMap::new(),
            blackhole: false,
            ifindex: 0,
            gw: None,
            onlink: None,
            routes: RefCell::default(),
        }
    }
}

impl NextHop {
    /// Unless it is null.
    pub fn gateway(&self) -> Option<IpAddr> {
        self.gw.filter(|gw| !in_addr_is_null(*gw))
    }
}

/// Compares detailed configs, except for ID and ifindex.
fn nexthop_equal_full(a: &NextHop, b: &NextHop) -> bool {
    a.protocol == b.protocol
        && a.flags == b.flags
        && a.group == b.group
        && a.blackhole == b.blackhole
        && a.family == b.family
        && a.gateway() == b.gateway()
}

fn nexthop_dup(src: &NextHop) -> NextHop {
    NextHop {
        section: None,
        routes: RefCell::default(),
        ..src.clone()
    }
}

fn nexthop_bound_to_link(nexthop: &NextHop) -> bool {
    !nexthop.blackhole && nexthop.group.is_empty()
}

pub fn nexthop_get_by_id(m: &Manager, id: u32) -> Option<Rc<NextHop>> {
    m.nexthops_by_id.get(&id).cloned()
}

/// Without an ID, whether it is a nexthop that `in_` asks for on this link. It may be that it has the same configuration, but another
/// [NextHop] section with an explicit ID asks for it. If so, it is not the one we are looking for.
fn nexthop_matches(m: &Manager, link: &Link, in_: &NextHop, nexthop: &NextHop) -> bool {
    let ifindex = if nexthop_bound_to_link(in_) {
        link.ifindex
    } else {
        0
    };
    nexthop.ifindex == ifindex
        && nexthop_equal_full(nexthop, in_)
        && !m.nexthop_ids.contains(&nexthop.id)
}

fn nexthop_get(m: &Manager, link: &Link, in_: &NextHop) -> Option<Rc<NextHop>> {
    if in_.id > 0 {
        return nexthop_get_by_id(m, in_.id);
    }
    m.nexthops_by_id
        .values()
        .find(|nexthop| nexthop_matches(m, link, in_, nexthop))
        .cloned()
}

/// The nexthop that a request is about.
pub fn request_get_nexthop(req: &Request) -> Option<&Rc<NextHop>> {
    match &req.object {
        RequestObject::NextHop(nexthop) => Some(nexthop),
        _ => None,
    }
}

pub fn nexthop_get_request_by_id(m: &Manager, id: u32) -> Option<Rc<Request>> {
    if id == 0 {
        return None;
    }
    let key = NextHop {
        id,
        ..NextHop::default()
    };
    m.request_queue.find(
        None,
        RequestType::NextHop,
        RequestObject::NextHop(Rc::new(key)),
    )
}

fn nexthop_get_request(m: &Manager, link: &Link, in_: &NextHop) -> Option<Rc<Request>> {
    if in_.id > 0 {
        return nexthop_get_request_by_id(m, in_.id);
    }
    let matches = |req: &&Rc<Request>| {
        request_get_nexthop(req).is_some_and(|nexthop| nexthop_matches(m, link, in_, nexthop))
    };
    m.request_queue.iter().find(matches).cloned()
}

/// Finds the lowest unused ID if there is none.
fn nexthop_acquire_id(m: &Manager, nexthop: &mut NextHop) -> Result {
    if nexthop.id > 0 {
        return Ok(());
    }
    let is_free = |id: &u32| {
        !m.nexthops_by_id.contains_key(id)
            && nexthop_get_request_by_id(m, *id).is_none()
            && !m.nexthop_ids.contains(id)
    };
    nexthop.id = (1..u32::MAX).find(is_free).ok_or(Errno::EBUSY)?;
    Ok(())
}

fn nexthop_to_string(nexthop: &NextHop) -> String {
    let group: Vec<_> = nexthop
        .group
        .iter()
        .map(|(id, weight)| format!("{id}:{}", u32::from(*weight) + 1))
        .collect();
    // Blackholes have a family but no gateway.
    let gw = nexthop.gw.or(match nexthop.family {
        AF_INET => Some(Ipv4Addr::UNSPECIFIED.into()),
        AF_INET6 => Some(Ipv6Addr::UNSPECIFIED.into()),
        _ => None,
    });
    format!(
        "id: {}, gw: {}, blackhole: {}, group: {}, flags: {}",
        nexthop.id,
        gw.map_or_else(|| "n/a".into(), in_addr_to_string),
        yes_no(nexthop.blackhole),
        empty_to_na(Some(&group.join(","))),
        empty_to_na(Some(&route_flags_to_string(nexthop.flags))),
    )
}

pub fn log_nexthop_debug(nexthop: &NextHop, str: &str, m: &Manager) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(nexthop.state.get());
    log_link_debug!(
        link_get_by_index(m, nexthop.ifindex).ok(),
        "{str} {} nexthop ({}): {}",
        nexthop.source.get(),
        empty_to_na(Some(&state)),
        nexthop_to_string(nexthop)
    );
}

/// If a nexthop is removed, the kernel silently removes routes that depend on the removed nexthop. Let's forget them.
fn nexthop_forget_dependents(m: &mut Manager, nexthop: &NextHop) {
    while let Some(route) = { nexthop.routes.borrow_mut().pop() } {
        if let Some(requested) = route_find_request(m, Rc::clone(&route))
            .as_deref()
            .and_then(request_get_route)
        {
            requested.enter_removed();
        }
        route.enter_removed();
        log_route_debug(&route, "Forgetting silently removed", m);
        route_detach(m, &route);
    }
}

fn nexthop_forget(m: &mut Manager, id: u32, msg: &str) {
    if let Some(requested) = nexthop_get_request_by_id(m, id)
        .as_deref()
        .and_then(request_get_nexthop)
    {
        requested.enter_removed();
    }
    let Some(nexthop) = nexthop_get_by_id(m, id) else {
        return;
    };
    nexthop.enter_removed();
    log_nexthop_debug(&nexthop, msg, m);
    nexthop_forget_dependents(m, &nexthop);
    m.nexthops_by_id.swap_remove(&id);
}

fn nexthop_remove_handler(m: &mut Manager, message: &mut Message, id: u32) -> Result {
    if let Err(e) = message.errno() {
        let expected = e == Errno::ENOENT || !m.nexthops_by_id.contains_key(&id);
        let level = if expected { LOG_DEBUG } else { LOG_WARNING };
        log_link_message_full_errno!(
            None::<&Link>,
            message,
            level,
            e,
            "Could not drop nexthop, ignoring"
        );

        // If the nexthop cannot be removed, then assume the nexthop is already removed.
        nexthop_forget(m, id, "Forgetting");
    }
    Ok(())
}

pub fn nexthop_remove(m: &mut Manager, nexthop: &Rc<NextHop>) -> Result {
    let id = nexthop.id;
    let nexthop = nexthop_get_by_id(m, id).unwrap_or_else(|| Rc::clone(nexthop));
    let link = link_get_by_index(m, nexthop.ifindex).ok();
    log_nexthop_debug(&nexthop, "Removing", m);

    let (rtnl, mut message) = m
        .rtnl()
        .and_then(|rtnl| {
            let message = Message::new_nexthop(&rtnl, RTM_DELNEXTHOP, AF_UNSPEC, RTPROT_UNSPEC)?;
            Ok((rtnl, message))
        })
        .map_err(|e| log_link_error_errno!(link, e, "Could not create RTM_DELNEXTHOP message"))?;
    message
        .append_u32(NHA_ID, id)
        .map_err(|e| log_link_error_errno!(link, e, "Could not append NHA_ID attribute"))?;

    remove_request_add(m, None, &rtnl, message, move |m, message| {
        nexthop_remove_handler(m, message, id)
    });
    nexthop.enter_removing();
    Ok(())
}

pub fn nexthop_remove_and_cancel(m: &mut Manager, nexthop: &Rc<NextHop>) -> Result {
    let remembered = nexthop_get_by_id(m, nexthop.id);
    let nexthop = remembered.as_ref().unwrap_or(nexthop);

    // If the request is already called but we have not received the notification about the request, then explicitly remove the
    // nexthop.
    let mut waiting = false;
    if let Some(req) = nexthop_get_request_by_id(m, nexthop.id) {
        waiting = req.waiting_reply();
        request_detach(m, &req);
        nexthop.cancel_requesting();
    }

    if waiting || (remembered.is_some() && nexthop.exists()) {
        return nexthop_remove(m, nexthop);
    }
    Ok(())
}

fn nexthop_configure(m: &mut Manager, nexthop: &NextHop, link: &Link, req: &Rc<Request>) -> Result {
    log_nexthop_debug(nexthop, "Configuring", m);
    let rtnl = m.rtnl()?;
    let mut message =
        Message::new_nexthop(&rtnl, RTM_NEWNEXTHOP, nexthop.family, nexthop.protocol)?;
    message.append_u32(NHA_ID, nexthop.id)?;
    nexthop_fill_message(nexthop, link.ifindex, &mut message)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn nexthop_fill_message(nexthop: &NextHop, ifindex: i32, message: &mut Message) -> Result {
    if !nexthop.group.is_empty() {
        return message.append_data(NHA_GROUP, &nexthop_group_to_bytes(&nexthop.group));
    }
    if nexthop.blackhole {
        return message.append_flag(NHA_BLACKHOLE);
    }
    message.append_u32(NHA_OIF, ifindex as u32)?;
    if let Some(gw) = nexthop.gateway() {
        message.append_in_addr(NHA_GATEWAY, gw)?;
        message.nexthop_set_flags(nexthop.flags & RTNH_F_ONLINK)?;
    }
    Ok(())
}

/// What a [`NextHopNetlinkHandler`] does first. Returns false if the nexthop could not be configured, and the link failed.
pub fn nexthop_configure_handler_internal(
    m: &mut Manager,
    message: &mut Message,
    link: &Rc<Link>,
    nexthop: &Rc<NextHop>,
) -> Result<bool> {
    match message.errno() {
        Ok(()) | Err(Errno::EEXIST) => Ok(true),
        Err(e) => {
            log_link_message_warning_errno!(
                link,
                message,
                e,
                "Failed to set {} nexthop ({})",
                nexthop.source.get(),
                nexthop_to_string(nexthop)
            );
            link_enter_failed(m, link);
            Ok(false)
        }
    }
}

fn static_nexthop_handler(
    m: &mut Manager,
    message: &mut Message,
    _req: &Rc<Request>,
    link: &Rc<Link>,
    nexthop: &Rc<NextHop>,
) -> Result {
    if nexthop_configure_handler_internal(m, message, link, nexthop)?
        && link.static_nexthop_messages.get() == 0
    {
        log_link_debug!(link, "Nexthops set");
        link.static_nexthops_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

/// `None` if it is not there, or under (re-)configuring, so that what is remembered of it cannot be used.
pub fn nexthop_is_ready(m: &Manager, id: u32) -> Option<Rc<NextHop>> {
    if nexthop_get_request_by_id(m, id).is_some() {
        return None;
    }
    nexthop_get_by_id(m, id).filter(|nexthop| nexthop.exists())
}

fn nexthop_is_ready_to_configure(m: &Manager, link: &Rc<Link>, nexthop: &NextHop) -> bool {
    if !link_is_ready_to_configure(m, link, false) {
        return false;
    }
    if nexthop_bound_to_link(nexthop) {
        return gateway_is_ready(m, link, nexthop.flags & RTNH_F_ONLINK != 0, nexthop.gw);
    }
    nexthop.blackhole
        || nexthop
            .group
            .keys()
            .all(|id| nexthop_is_ready(m, *id).is_some())
}

fn nexthop_process_request(m: &mut Manager, req: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    let nexthop = request_get_nexthop(req).ok_or(Errno::EINVAL)?;
    if !nexthop_is_ready_to_configure(m, link, nexthop) {
        return Ok(false);
    }
    nexthop_configure(m, nexthop, link, req).inspect_err(|e| {
        log_link_warning_errno_field!(link, e, "Failed to configure nexthop");
    })?;

    nexthop.enter_configuring();
    if let Some(existing) = nexthop_get_by_id(m, nexthop.id) {
        existing.enter_configuring();
    }
    Ok(true)
}

/// Returns whether there is a new request.
pub fn link_request_nexthop(
    m: &mut Manager,
    link: &Rc<Link>,
    nexthop: &NextHop,
    message_counter: Option<&Counter>,
    netlink_handler: Option<NextHopNetlinkHandler>,
) -> Result<bool> {
    if nexthop_get_request(m, link, nexthop).is_some() {
        return Ok(false);
    }

    let mut tmp = nexthop_dup(nexthop);
    let existing = nexthop_get(m, link, nexthop);
    match &existing {
        None => nexthop_acquire_id(m, &mut tmp)?,
        Some(existing) => {
            tmp.id = existing.id;
            // For logging below.
            tmp.state.set(existing.state.get());
        }
    }
    if nexthop_bound_to_link(&tmp) {
        tmp.ifindex = link.ifindex;
    }
    log_nexthop_debug(&tmp, "Requesting", m);

    let tmp = Rc::new(tmp);
    let handler = netlink_handler.map(|f| -> RequestNetlinkHandler {
        Rc::new(
            move |m, message, req| match (req.link(), request_get_nexthop(req)) {
                (Some(link), Some(nexthop)) => f(m, message, req, link, nexthop),
                _ => Err(Errno::EINVAL),
            },
        )
    });
    let object = RequestObject::NextHop(Rc::clone(&tmp));
    let (is_new, _) = link_queue_request_full(
        m,
        link,
        RequestType::NextHop,
        object,
        nexthop_process_request,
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

pub fn link_request_static_nexthops(m: &mut Manager, link: &Rc<Link>, only_ipv4: bool) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    link.static_nexthops_configured.set(false);

    for nh in network.nexthops_by_section.values() {
        if only_ipv4 && nh.family != AF_INET {
            continue;
        }
        link_request_nexthop(
            m,
            link,
            nh,
            Some(&link.static_nexthop_messages),
            Some(static_nexthop_handler),
        )
        .map_err(|e| log_link_warning_errno!(link, e, "Could not request nexthop"))?;
    }

    if link.static_nexthop_messages.get() == 0 {
        link.static_nexthops_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Requesting nexthops");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

fn nexthop_can_update(assigned: &NextHop, requested: &NextHop) -> bool {
    // A group nexthop cannot be replaced with a non-group nexthop, and vice versa. See replace_nexthop_grp() and
    // replace_nexthop_single() in net/ipv4/nexthop.c of the kernel.
    //
    // When a nexthop is replaced with a blackhole nexthop, and a group nexthop has multiple nexthops including this nexthop, then the
    // kernel refuses to replace the existing nexthop. So, here, for simplicity, let's unconditionally refuse to replace a
    // non-blackhole nexthop with a blackhole nexthop. See replace_nexthop().
    assigned.group.is_empty() == requested.group.is_empty()
        && (assigned.blackhole || !requested.blackhole)
}

/// Removes nexthops that no interface asks for anymore. With `only_static` those of `link`, too.
pub fn link_drop_nexthops(m: &mut Manager, link: &Rc<Link>, only_static: bool) -> Result {
    // First, mark all nexthops.
    for nexthop in m.nexthops_by_id.values() {
        if nexthop.protocol != RTPROT_KERNEL
            && nexthop.exists()
            && link_should_mark_config(link, only_static, nexthop.source.get(), nexthop.protocol)
            && (nexthop.ifindex <= 0 || nexthop.ifindex == link.ifindex)
        {
            nexthop.mark();
        }
    }

    // Then, unmark all nexthops requested by active links.
    for other in m.links_by_index.values() {
        if (only_static && Rc::ptr_eq(other, link))
            || !matches!(
                other.state.get(),
                LinkState::Configuring | LinkState::Configured
            )
        {
            continue;
        }
        for nexthop in other
            .network()
            .iter()
            .flat_map(|n| n.nexthops_by_section.values())
        {
            if let Some(existing) =
                nexthop_get(m, other, nexthop).filter(|e| nexthop_can_update(e, nexthop))
            {
                existing.unmark();
            }
        }
    }

    // Finally, remove all marked nexthops.
    let marked: Vec<_> = m
        .nexthops_by_id
        .values()
        .filter(|nexthop| nexthop.is_marked())
        .cloned()
        .collect();
    let mut r = Ok(());
    for nexthop in &marked {
        r = r.and(nexthop_remove(m, nexthop));
    }
    r
}

pub fn link_drop_unmanaged_nexthops(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_drop_nexthops(m, link, false)
}

pub fn link_drop_static_nexthops(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_drop_nexthops(m, link, true)
}

/// When the interface went down, see link_forget_routes().
pub fn link_forget_nexthops(m: &mut Manager, link: &Link) {
    // Remove all IPv4 nexthops.
    for nexthop in m.nexthops() {
        if nexthop.ifindex == link.ifindex && nexthop.family == AF_INET {
            nexthop_forget(m, nexthop.id, "Forgetting silently removed");
        }
    }

    // Remove all group nexthops their all members are removed in the above.
    let groups: Vec<_> = m
        .nexthops_by_id
        .values()
        .filter(|nexthop| !nexthop.group.is_empty())
        .map(|nexthop| nexthop.id)
        .collect();
    for id in groups {
        let Some(nexthop) = nexthop_get_by_id(m, id) else {
            continue;
        };
        let mut group = nexthop.group.clone();
        group.retain(|id, _| m.nexthops_by_id.contains_key(id));
        drop(nexthop);

        let forget = group.is_empty();
        if let Some(nexthop) = nexthop_get_mut(m, id) {
            nexthop.group = group;
        }
        if forget {
            nexthop_forget(m, id, "Forgetting silently removed");
        }
    }
}

/// To change what the manager remembers.
fn nexthop_get_mut(m: &mut Manager, id: u32) -> Option<&mut NextHop> {
    m.nexthops_by_id.get_mut(&id).map(Rc::make_mut)
}

/// `struct nexthop_grp`
const NEXTHOP_GRP_SIZE: usize = 8;

fn nexthop_group_to_bytes(group: &IndexMap<u32, u8>) -> Vec<u8> {
    group
        .iter()
        .flat_map(|(id, weight)| id.to_ne_bytes().into_iter().chain([*weight, 0, 0, 0]))
        .collect()
}

fn nexthop_read_group(message: &Message) -> Result<IndexMap<u32, u8>> {
    let data = match message.read_data(NHA_GROUP) {
        Ok(data) => data,
        Err(Errno::ENODATA) => &[],
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "rtnl: could not get NHA_GROUP attribute, ignoring"
            ));
        }
    };
    let (entries, rest) = data.as_chunks::<NEXTHOP_GRP_SIZE>();
    if !rest.is_empty() {
        log_debug!("rtnl: received nexthop message with invalid nexthop group size, ignoring.");
        return Err(Errno::EINVAL);
    }

    let mut group = IndexMap::new();
    for &[i0, i1, i2, i3, weight, ..] in entries {
        let id = u32::from_ne_bytes([i0, i1, i2, i3]);
        if id == 0 {
            log_debug!("rtnl: received nexthop message with invalid ID in group, ignoring.");
        } else if weight > 254 {
            log_debug!("rtnl: received nexthop message with invalid weight in group, ignoring.");
        } else if group.contains_key(&id) {
            log_debug_errno!(Errno::EEXIST, "Failed to store nexthop group, ignoring");
        } else {
            group.insert(id, weight);
        }
    }
    Ok(group)
}

/// Returns whether the message was one about a nexthop that is there now.
pub fn manager_rtnl_process_nexthop(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive rule message, ignoring"
            );
        }
        return Ok(false);
    }
    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWNEXTHOP | RTM_DELNEXTHOP) {
        log_warning!(
            "rtnl: received unexpected message type {message_type} when processing nexthop, ignoring."
        );
        return Ok(false);
    }

    let id = match message.read_u32(NHA_ID) {
        Ok(0) => {
            log_warning!("rtnl: received nexthop message with invalid nexthop ID, ignoring.");
            return Ok(false);
        }
        Ok(id) => id,
        Err(Errno::ENODATA) => {
            log_warning_errno!(
                Errno::ENODATA,
                "rtnl: received nexthop message without NHA_ID attribute, ignoring"
            );
            return Ok(false);
        }
        Err(e) => {
            log_warning_errno!(e, "rtnl: could not get NHA_ID attribute, ignoring");
            return Ok(false);
        }
    };
    let is_new = !m.nexthops_by_id.contains_key(&id);

    if message_type == RTM_DELNEXTHOP {
        if is_new {
            log_nexthop_debug(
                &NextHop {
                    id,
                    ..NextHop::default()
                },
                "Kernel removed unknown",
                m,
            );
        } else {
            nexthop_forget(m, id, "Forgetting removed");
        }
        return Ok(false);
    }

    // If we did not know the nexthop, then save it.
    let req = nexthop_get_request_by_id(m, id);
    if is_new {
        let nexthop = NextHop {
            id,
            ..NextHop::default()
        };
        if req.is_none() && !m.manage_foreign_nexthops {
            log_nexthop_debug(&nexthop, "Ignoring received", m);
            return Ok(false);
        }
        m.nexthops_by_id.insert(id, Rc::new(nexthop));
    }
    let Some(nexthop) = nexthop_get_mut(m, id) else {
        return Ok(false);
    };

    // Also update information that cannot be obtained through netlink notification.
    let requested = req.as_deref().and_then(request_get_nexthop);
    if let Some(requested) =
        requested.filter(|_| req.as_ref().is_some_and(|req| req.waiting_reply()))
    {
        nexthop.source.set(requested.source.get());
        nexthop.provider.set(requested.provider.get());
    }

    nexthop_read_netlink_message(nexthop, message);
    nexthop.enter_configured();
    if let Some(requested) = requested {
        requested.enter_configured();
    }

    if let Some(nexthop) = m.nexthops_by_id.get(&id) {
        for member in nexthop
            .group
            .keys()
            .filter(|id| !m.nexthops_by_id.contains_key(*id))
        {
            if m.manage_foreign_nexthops {
                log_debug!("Nexthop (id={id}) has unknown group member ({member}), ignoring.");
            }
        }
        log_nexthop_debug(
            nexthop,
            if is_new {
                "Remembering"
            } else {
                "Received remembered"
            },
            m,
        );
    }
    Ok(true)
}

/// What cannot be read stays as it was.
fn nexthop_read_netlink_message(nexthop: &mut NextHop, message: &Message) {
    let ignore = |e: Errno, what: &str| {
        log_debug_errno!(e, "rtnl: could not get {what}, ignoring");
    };

    match message.rtnl_get_family() {
        Ok(family) => nexthop.family = family,
        Err(e) => ignore(e, "nexthop family"),
    }
    match message.nexthop_get_protocol() {
        Ok(protocol) => nexthop.protocol = protocol,
        Err(e) => ignore(e, "nexthop protocol"),
    }
    match message.nexthop_get_flags() {
        Ok(flags) => nexthop.flags = flags,
        Err(e) => ignore(e, "nexthop flags"),
    }
    if let Ok(group) = nexthop_read_group(message) {
        nexthop.group = group;
    }

    if nexthop.family != AF_UNSPEC {
        match message.read_in_addr(NHA_GATEWAY, nexthop.family) {
            Ok(gw) => nexthop.gw = Some(gw),
            Err(Errno::ENODATA) => nexthop.gw = None,
            Err(e) => ignore(e, "NHA_GATEWAY attribute"),
        }
    }
    match message.has_flag(NHA_BLACKHOLE) {
        Ok(blackhole) => nexthop.blackhole = blackhole,
        Err(e) => ignore(e, "NHA_BLACKHOLE attribute"),
    }
    match message.read_u32(NHA_OIF) {
        Ok(ifindex) => match i32::try_from(ifindex) {
            Ok(ifindex) => nexthop.ifindex = ifindex,
            Err(_) => log_debug!("rtnl: received invalid NHA_OIF attribute, ignoring."),
        },
        Err(Errno::ENODATA) => nexthop.ifindex = 0,
        Err(e) => ignore(e, "NHA_OIF attribute"),
    }
    // The kernel does not set NHA_OIF attribute when NHA_BLACKHOLE or NHA_GROUP is set. But let's check that for safety.
    if !nexthop_bound_to_link(nexthop) && nexthop.ifindex != 0 {
        log_debug!(
            "rtnl: received blackhole or group nexthop with NHA_OIF attribute, ignoring the attribute."
        );
        nexthop.ifindex = 0;
    }
}

fn nexthop_section_verify(m: &Manager, nh: &mut NextHop, network: &Network) -> Result {
    let section = nh
        .section
        .clone()
        .filter(|_| !nh.invalid)
        .ok_or(Errno::EINVAL)?;
    let refuse = |reason: &str| {
        conf_log!(
            &section,
            LOG_WARNING,
            "{reason} Ignoring [NextHop] section."
        );
        Err(Errno::EINVAL)
    };

    if !m.manage_foreign_nexthops && nh.id == 0 {
        return refuse(
            "Nexthop without specifying Id= is not supported if ManageForeignNextHops=no is set in networkd.conf.",
        );
    }

    let gw_family = nh.gw.map_or(AF_UNSPEC, in_addr_family);
    if nh.family == AF_UNSPEC {
        nh.family = gw_family;
    } else if gw_family != AF_UNSPEC && gw_family != nh.family {
        return refuse("Family= and Gateway= settings for nexthop contradict each other.");
    }

    let has_gateway = nh.gateway().is_some();
    if !nh.group.is_empty() {
        if has_gateway {
            return refuse("Nexthop group cannot have gateway address.");
        }
        if nh.family != AF_UNSPEC {
            return refuse("Nexthop group cannot have Family= setting.");
        }
        if nh.blackhole {
            return refuse("Nexthop group cannot be a blackhole.");
        }
        if nh.onlink == Some(true) {
            return refuse("Nexthop group cannot have on-link flag.");
        }
    } else if nh.family == AF_UNSPEC {
        // When neither Family=, Gateway=, nor Group= is specified, assume IPv4.
        nh.family = AF_INET;
    }

    if nh.blackhole {
        if has_gateway {
            return refuse("Blackhole nexthop cannot have gateway address.");
        }
        if nh.onlink == Some(true) {
            return refuse("Blackhole nexthop cannot have on-link flag.");
        }
    }

    if nh.onlink.is_none() && has_gateway && network.addresses_by_section.is_empty() {
        // If no address is configured, in most cases the gateway cannot be reachable.
        conf_log!(
            &section,
            LOG_WARNING,
            "Nexthop with Gateway= specified, but no static address configured. Enabling OnLink= option."
        );
        nh.onlink = Some(true);
    }
    match nh.onlink {
        Some(true) => nh.flags |= RTNH_F_ONLINK,
        Some(false) => nh.flags &= !RTNH_F_ONLINK,
        None => {}
    }
    Ok(())
}

pub fn network_drop_invalid_nexthops(m: &Manager, network: &mut Network) {
    let mut nexthops = std::mem::take(&mut network.nexthops_by_section);
    nexthops.retain(|_, nh| {
        Rc::get_mut(nh).is_some_and(|nh| nexthop_section_verify(m, nh, network).is_ok())
    });

    // Always use the setting specified later. So, remove the previously assigned setting.
    let mut by_id: HashMap<u32, &ConfigSection> = HashMap::new();
    let mut duplicated: HashSet<ConfigSection> = HashSet::new();
    for (section, nh) in nexthops.iter().filter(|(_, nh)| nh.id != 0) {
        if let Some(dup) = by_id.insert(nh.id, section) {
            log_warning!(
                "{}: Duplicated nexthop settings for ID {} is specified at line {} and {}, dropping the nexthop setting \
                 specified at line {}.",
                dup.filename,
                nh.id,
                section.line,
                dup.line,
                dup.line
            );
            duplicated.insert(dup.clone());
        }
    }
    nexthops.retain(|section, _| !duplicated.contains(section));
    network.nexthops_by_section = nexthops;
}

pub fn manager_build_nexthop_ids(m: &mut Manager) -> Result {
    if m.manage_foreign_nexthops {
        let nexthops = m
            .networks
            .values()
            .flat_map(|network| network.nexthops_by_section.values());
        m.nexthop_ids = nexthops.map(|nh| nh.id).filter(|id| *id != 0).collect();
    }
    Ok(())
}

fn config_parse_nexthop_family(c: &ParseContext<'_>, family: &mut i32) -> Result<bool> {
    *family = match c.rvalue {
        "" => AF_UNSPEC,
        "ipv4" => AF_INET,
        "ipv6" => AF_INET6,
        _ => return c.parse_error_full(None, false),
    };
    Ok(true)
}

/// `ID[:WEIGHT] ...`
fn config_parse_nexthop_group(c: &ParseContext<'_>, group: &mut IndexMap<u32, u8>) -> Result<bool> {
    if c.rvalue.is_empty() {
        group.clear();
        return Ok(true);
    }

    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(true),
            Err(e) => return c.parse_error(e),
        };
        let (id, weight) = match word.split_once(':') {
            None => (word.as_str(), 0),
            Some((id, w)) => match safe_atou(w) {
                // The range of ip(8), while the kernel takes 0 to 255.
                Ok(w @ 1..=256) => (id, (w - 1) as u8),
                Ok(_) => {
                    conf_log!(
                        c,
                        LOG_WARNING,
                        "Invalid weight for nexthop group, ignoring assignment: {word}"
                    );
                    continue;
                }
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse weight for nexthop group, ignoring assignment: {word}"
                    );
                    continue;
                }
            },
        };
        let lvalue = c.lvalue;
        match safe_atou(id) {
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse nexthop ID in {lvalue}=, ignoring assignment: {word}"
                );
            }
            Ok(0) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Nexthop ID in {lvalue}= must be positive, ignoring assignment: {word}"
                );
            }
            Ok(id) if group.contains_key(&id) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Nexthop ID {id} is specified multiple times in {lvalue}=, ignoring assignment: {word}"
                );
            }
            Ok(id) => {
                group.insert(id, weight);
            }
        }
    }
}

fn config_parse_nexthop_section(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut NextHop) -> Result<bool>,
) -> Result<bool> {
    let nexthop = section_object(&mut network.nexthops_by_section, c, |section| NextHop {
        section: Some(section),
        source: Cell::new(NetworkConfigSource::Static),
        protocol: RTPROT_STATIC,
        ..NextHop::default()
    })?;
    let r = parse(c, nexthop)?;
    nexthop.invalid |= !r;
    Ok(false)
}

sd_basic::config_items! {
    /// [NextHop]
    pub fn network_items(n: &mut Network) {
        "NextHop.Id": |c, n| config_parse_nexthop_section(c, n, |c, nh| config_parse_uint32(c, &mut nh.id));
        "NextHop.Gateway": |c, n| config_parse_nexthop_section(c, n, |c, nh| config_parse_in_addr_data(c, &mut nh.gw));
        "NextHop.Family": |c, n| {
            config_parse_nexthop_section(c, n, |c, nh| config_parse_nexthop_family(c, &mut nh.family))
        };
        "NextHop.OnLink": |c, n| config_parse_nexthop_section(c, n, |c, nh| config_parse_tristate(c, &mut nh.onlink));
        "NextHop.Blackhole": |c, n| {
            config_parse_nexthop_section(c, n, |c, nh| config_parse_bool(c, &mut nh.blackhole))
        };
        "NextHop.Group": |c, n| {
            config_parse_nexthop_section(c, n, |c, nh| config_parse_nexthop_group(c, &mut nh.group))
        };
    }
}

#[cfg(test)]
#[path = "tests/networkd_nexthop.rs"]
mod tests;
