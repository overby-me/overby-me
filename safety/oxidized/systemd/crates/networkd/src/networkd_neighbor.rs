//! Static entries of the neighbor table, ARP and NDP: [Neighbor] sections.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use sd_basic::conf_parser::{config_parse_hw_addr, config_parse_in_addr_data};
use sd_basic::ether_addr_util::hw_addr_to_string;
use sd_basic::in_addr_util::{in_addr_family, in_addr_to_string};
use sd_basic::log::log_enabled;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::string_util::empty_to_na;
use sd_netlink::linux::{NUD_PERMANENT, RTPROT_STATIC};
use sd_netlink::netlink_types_rtnl::{NDA_DST, NDA_LLADDR, RTM_DELNEIGH, RTM_NEWNEIGH};

use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_by_index, link_is_ready_to_configure,
    link_set_state,
};
use crate::networkd_network::section_object;
use crate::networkd_queue::remove_request_add;
use crate::networkd_util::{link_should_mark_config, network_config_state_to_string};
use crate::prelude::*;

/// Neighbors are equal, as members of sets, if their address is, like in neigh_lookup() of the kernel.
#[derive(Clone)]
pub struct Neighbor {
    /// Only of those that belong to a .network file.
    pub section: Option<ConfigSection>,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,
    /// `None` while it is not known.
    pub dst_addr: Option<IpAddr>,
    pub ll_addr: RefCell<HwAddrData>,
}

crate::networkd_util::impl_config_object!(Neighbor);

/// `neighbor_new()`
impl Default for Neighbor {
    fn default() -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(NetworkConfigSource::Foreign),
            state: Cell::default(),
            dst_addr: None,
            ll_addr: RefCell::default(),
        }
    }
}

/// `neighbor_compare_func()`
impl PartialEq for Neighbor {
    fn eq(&self, other: &Self) -> bool {
        self.dst_addr == other.dst_addr
    }
}

impl Eq for Neighbor {}

impl Hash for Neighbor {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.dst_addr.hash(state);
    }
}

impl Neighbor {
    fn new_static(section: ConfigSection) -> Self {
        Self {
            section: Some(section),
            source: Cell::new(NetworkConfigSource::Static),
            ..Self::default()
        }
    }

    fn dst_addr_to_string(&self) -> String {
        self.dst_addr.map(in_addr_to_string).unwrap_or_default()
    }
}

/// The request for this neighbor, and the neighbor that is in there.
fn neighbor_get_request(
    m: &Manager,
    link: &Rc<Link>,
    neighbor: &Neighbor,
) -> Option<(Rc<Request>, Rc<Neighbor>)> {
    let key = RequestObject::Neighbor(Rc::new(Neighbor {
        dst_addr: neighbor.dst_addr,
        ..Neighbor::default()
    }));
    let req = m
        .request_queue
        .find(Some(link), RequestType::Neighbor, key)?;
    let RequestObject::Neighbor(n) = &req.object else {
        return None;
    };
    let n = Rc::clone(n);
    Some((req, n))
}

pub fn neighbor_get(link: &Link, in_: &Neighbor) -> Option<Rc<Neighbor>> {
    link.neighbors_set.borrow().get(in_).cloned()
}

/// Whether the link remembers this very object, `neighbor->link` in C.
fn neighbor_is_attached(link: &Link, neighbor: &Neighbor) -> bool {
    neighbor_get(link, neighbor).is_some_and(|n| std::ptr::eq(&*n, neighbor))
}

fn log_neighbor_debug(neighbor: &Neighbor, str: &str, link: &Link) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(neighbor.state.get());
    log_link_debug!(
        link,
        "{str} {} neighbor ({}): lladdr: {}, dst: {}",
        neighbor.source.get(),
        empty_to_na(Some(&state)),
        hw_addr_to_string(&neighbor.ll_addr.borrow()),
        neighbor.dst_addr_to_string()
    );
}

fn neighbor_forget(m: &Manager, link: &Rc<Link>, neighbor: &Neighbor, msg: &str) {
    if let Some((_, requested)) = neighbor_get_request(m, link, neighbor) {
        requested.enter_removed();
    }
    let Some(neighbor) = neighbor_get(link, neighbor) else {
        return;
    };
    neighbor.enter_removed();
    log_neighbor_debug(&neighbor, msg, link);
    link.neighbors_set.borrow_mut().swap_remove(&neighbor);
}

fn neighbor_configure(m: &Manager, neighbor: &Neighbor, link: &Link, req: &Rc<Request>) -> Result {
    log_neighbor_debug(neighbor, "Configuring", link);

    let dst_addr = neighbor.dst_addr.ok_or(Errno::EINVAL)?;
    let rtnl = m.rtnl()?;
    let mut message =
        Message::new_neigh(&rtnl, RTM_NEWNEIGH, link.ifindex, in_addr_family(dst_addr))?;
    message.neigh_set_state(NUD_PERMANENT)?;
    message.append_hw_addr(NDA_LLADDR, &neighbor.ll_addr.borrow())?;
    message.append_in_addr(NDA_DST, dst_addr)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn neighbor_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    neighbor: &Neighbor,
) -> Result<bool> {
    if !link_is_ready_to_configure(m, link, false) {
        return Ok(false);
    }
    neighbor_configure(m, neighbor, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure neighbor"))?;

    neighbor.enter_configuring();
    if let Some(existing) = neighbor_get(link, neighbor) {
        existing.enter_configuring();
    }
    Ok(true)
}

fn static_neighbor_configure_handler(
    m: &mut Manager,
    message: &Message,
    link: &Rc<Link>,
) -> Result {
    if let Err(e) = message.errno()
        && e != Errno::EEXIST
    {
        log_link_message_warning_errno!(link, message, e, "Could not set neighbor");
        link_enter_failed(m, link);
        return Ok(());
    }
    if link.static_neighbor_messages.get() == 0 {
        log_link_debug!(link, "Neighbors set");
        link.static_neighbors_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn link_request_neighbor(m: &mut Manager, link: &Rc<Link>, neighbor: &Neighbor) -> Result {
    let (length, expected) = (
        neighbor.ll_addr.borrow().bytes().len(),
        link.hw_addr.borrow().bytes().len(),
    );
    if length != expected {
        log_link_debug!(
            link,
            "The link layer address length ({length}) for neighbor {} does not match with the hardware address length \
             ({expected}), ignoring the setting.",
            neighbor.dst_addr_to_string()
        );
        return Ok(());
    }
    if neighbor_get_request(m, link, neighbor).is_some() {
        return Ok(());
    }

    let tmp = Rc::new(Neighbor {
        section: None,
        ..neighbor.clone()
    });
    let existing = neighbor_get(link, neighbor);
    if let Some(existing) = &existing {
        // For the message below.
        tmp.state.set(existing.state.get());
    }
    log_neighbor_debug(&tmp, "Requesting", link);

    let n = Rc::clone(&tmp);
    let (queued, _) = link_queue_request_full(
        m,
        link,
        RequestType::Neighbor,
        RequestObject::Neighbor(Rc::clone(&tmp)),
        move |m, req, link| neighbor_process_request(m, req, link, &n),
        Some(&link.static_neighbor_messages),
        Some(Rc::new(|m, message, req| match req.link() {
            Some(link) => static_neighbor_configure_handler(m, message, link),
            None => Err(Errno::EINVAL),
        })),
    )?;
    if queued {
        tmp.enter_requesting();
        if let Some(existing) = existing {
            existing.enter_requesting();
        }
    }
    Ok(())
}

pub fn link_request_static_neighbors(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    link.static_neighbors_configured.set(false);

    for neighbor in network.neighbors_by_section.values() {
        link_request_neighbor(m, link, neighbor)
            .map_err(|e| log_link_warning_errno!(link, e, "Could not request neighbor"))?;
    }

    if link.static_neighbor_messages.get() == 0 {
        link.static_neighbors_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Requesting neighbors");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

fn neighbor_remove_handler(m: &Manager, message: &Message, link: &Rc<Link>, neighbor: &Neighbor) {
    if link.state.get() == LinkState::Linger {
        return;
    }
    if let Err(e) = message.errno() {
        let gone = e == Errno::ESRCH || !neighbor_is_attached(link, neighbor);
        let level = if gone { LOG_DEBUG } else { LOG_WARNING };
        log_link_message_full_errno!(link, message, level, e, "Could not remove neighbor");

        // If it cannot be removed, assume that it is already.
        neighbor_forget(m, link, neighbor, "Forgetting");
    }
}

pub fn neighbor_remove(m: &mut Manager, neighbor: &Rc<Neighbor>, link: &Rc<Link>) -> Result {
    let neighbor = neighbor_get(link, neighbor).unwrap_or_else(|| Rc::clone(neighbor));
    log_neighbor_debug(&neighbor, "Removing", link);

    let dst_addr = neighbor.dst_addr.ok_or(Errno::EINVAL)?;
    let rtnl = m.rtnl()?;
    let mut message =
        Message::new_neigh(&rtnl, RTM_DELNEIGH, link.ifindex, in_addr_family(dst_addr)).map_err(
            |e| log_link_error_errno!(link, e, "Could not allocate RTM_DELNEIGH message"),
        )?;
    message
        .append_in_addr(NDA_DST, dst_addr)
        .map_err(|e| log_link_error_errno!(link, e, "Could not append NDA_DST attribute"))?;

    let (l, n) = (Rc::clone(link), Rc::clone(&neighbor));
    remove_request_add(m, Some(link), &rtnl, message, move |m, message| {
        neighbor_remove_handler(m, message, &l, &n);
        Ok(())
    });
    neighbor.enter_removing();
    Ok(())
}

pub fn link_drop_unmanaged_neighbors(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;

    for neighbor in link.neighbors() {
        if neighbor.exists()
            && link_should_mark_config(link, false, neighbor.source.get(), RTPROT_STATIC)
        {
            neighbor.mark();
        }
    }
    // Those that are requested will be configured later.
    for neighbor in network.neighbors_by_section.values() {
        if let Some(existing) = neighbor_get(link, neighbor) {
            existing.unmark();
        }
    }

    let mut r = Ok(());
    for neighbor in link.neighbors() {
        if neighbor.is_marked() {
            r = r.and(neighbor_remove(m, &neighbor, link));
        }
    }
    r
}

pub fn link_drop_static_neighbors(m: &mut Manager, link: &Rc<Link>) -> Result {
    let mut r = Ok(());
    for neighbor in link.neighbors() {
        if neighbor.source.get() == NetworkConfigSource::Static && neighbor.exists() {
            r = r.and(neighbor_remove(m, &neighbor, link));
        }
    }
    r
}

pub fn manager_rtnl_process_neighbor(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive neighbor message, ignoring"
            );
        }
        return Ok(false);
    }

    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWNEIGH | RTM_DELNEIGH) {
        log_warning!(
            "rtnl: received unexpected message type {message_type} when processing neighbor, ignoring."
        );
        return Ok(false);
    }
    match message.neigh_get_state() {
        Ok(state) if state & NUD_PERMANENT != 0 => {}
        // We only care for static neighbors.
        Ok(_) => return Ok(false),
        Err(e) => {
            log_warning_errno!(
                e,
                "rtnl: received neighbor message with invalid state, ignoring"
            );
            return Ok(false);
        }
    }
    let ifindex = match message.neigh_get_ifindex() {
        Ok(ifindex) if ifindex > 0 => ifindex,
        Ok(ifindex) => {
            log_warning!(
                "rtnl: received neighbor message with invalid ifindex {ifindex}, ignoring."
            );
            return Ok(false);
        }
        Err(e) => {
            log_warning_errno!(e, "rtnl: could not get ifindex from message, ignoring");
            return Ok(false);
        }
    };
    // While enumerating we may be out of sync, but will get the neighbor again. There also are messages about neighbors after
    // the link was removed.
    let Ok(link) = link_get_by_index(m, ifindex) else {
        return Ok(false);
    };

    let family = match message.neigh_get_family() {
        Ok(family @ (AF_INET | AF_INET6)) => family,
        // These are not supported.
        Ok(libc::AF_BRIDGE) => return Ok(false),
        Ok(family) => {
            log_link_debug!(
                link,
                "rtnl: received neighbor message with invalid family '{family}', ignoring."
            );
            return Ok(false);
        }
        Err(_) => {
            log_link_warning!(
                link,
                "rtnl: received neighbor message without family, ignoring."
            );
            return Ok(false);
        }
    };
    let dst_addr = match message.read_in_addr(NDA_DST, family) {
        Ok(dst_addr) => dst_addr,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "rtnl: received neighbor message without valid address, ignoring"
            );
            return Ok(false);
        }
    };
    let tmp = Neighbor {
        dst_addr: Some(dst_addr),
        ..Neighbor::default()
    };

    let known = neighbor_get(&link, &tmp);
    if message_type == RTM_DELNEIGH {
        match known {
            Some(neighbor) => neighbor_forget(m, &link, &neighbor, "Forgetting removed"),
            None => log_neighbor_debug(&tmp, "Kernel removed unknown", &link),
        }
        return Ok(false);
    }

    let is_new = known.is_none();
    let neighbor = known.unwrap_or_else(|| {
        let neighbor = Rc::new(tmp);
        link.neighbors_set.borrow_mut().insert(Rc::clone(&neighbor));
        neighbor
    });

    // What the kernel does not tell.
    let request = neighbor_get_request(m, &link, &neighbor);
    if let Some((req, n)) = &request
        && req.waiting_reply()
    {
        neighbor.source.set(n.source.get());
    }

    match message.read_hw_addr(NDA_LLADDR) {
        Ok(ll_addr) => {
            neighbor.ll_addr.replace(ll_addr);
        }
        Err(Errno::ENODATA) => {}
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: received neighbor message without valid link layer address, ignoring"
            );
        }
    }

    neighbor.enter_configured();
    if let Some((_, n)) = &request {
        n.enter_configured();
    }
    log_neighbor_debug(
        &neighbor,
        if is_new {
            "Remembering"
        } else {
            "Received remembered"
        },
        &link,
    );
    Ok(true)
}

fn neighbor_section_verify(neighbor: &Neighbor, section: &ConfigSection) -> bool {
    if neighbor.invalid {
        return false;
    }
    let why = if neighbor.dst_addr.is_none() {
        "Neighbor section without Address= configured."
    } else if neighbor.dst_addr.is_some_and(|a| a.is_ipv6()) && !socket_ipv6_is_supported() {
        "Neighbor section with an IPv6 destination address configured, but the kernel does not support IPv6."
    } else if neighbor.ll_addr.borrow().bytes().is_empty() {
        "Neighbor section without LinkLayerAddress= configured."
    } else {
        return true;
    };
    conf_log!(section, LOG_WARNING, "{why} Ignoring [Neighbor] section.");
    false
}

pub fn network_drop_invalid_neighbors(network: &mut Network) -> Result {
    let mut neighbors: IndexSet<Rc<Neighbor>> = IndexSet::new();
    let mut dropped = HashSet::new();
    for (section, neighbor) in &network.neighbors_by_section {
        if !neighbor_section_verify(neighbor, section) {
            dropped.insert(section.clone());
            continue;
        }
        // What is specified later wins.
        if let Some(dup) = neighbors
            .swap_take(neighbor)
            .and_then(|n| n.section.clone())
        {
            log_warning!(
                "{}: Duplicated neighbor settings for {} is specified at line {} and {}, dropping the neighbor setting \
                 specified at line {}.",
                dup.filename,
                neighbor.dst_addr_to_string(),
                section.line,
                dup.line,
                dup.line
            );
            dropped.insert(dup);
        }
        neighbors.insert(Rc::clone(neighbor));
    }
    network
        .neighbors_by_section
        .retain(|section, _| !dropped.contains(section));
    Ok(())
}

/// If something in the section cannot be parsed, all of it is ignored later.
fn section(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut Neighbor) -> Result<bool>,
) -> Result<bool> {
    let neighbor = section_object(&mut network.neighbors_by_section, c, Neighbor::new_static)?;
    let r = parse(c, neighbor);
    neighbor.invalid |= r != Ok(true);
    r
}

fn config_parse_link_layer_address(c: &ParseContext<'_>, neighbor: &mut Neighbor) -> Result<bool> {
    let mut ll_addr = None;
    let r = config_parse_hw_addr(c, &mut ll_addr)?;
    if r {
        neighbor.ll_addr.replace(ll_addr.unwrap_or_default());
    }
    Ok(r)
}

sd_basic::config_items! {
    pub fn network_items(n: &mut Network) {
        "Neighbor.Address": |c, n| section(c, n, |c, neighbor| config_parse_in_addr_data(c, &mut neighbor.dst_addr));
        "Neighbor.LinkLayerAddress": |c, n| section(c, n, config_parse_link_layer_address);
        // Deprecated.
        "Neighbor.MACAddress": |c, n| section(c, n, config_parse_link_layer_address);
    }
}

#[cfg(test)]
#[path = "tests/networkd_neighbor.rs"]
mod tests;
