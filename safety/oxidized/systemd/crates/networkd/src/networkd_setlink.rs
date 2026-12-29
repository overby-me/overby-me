//! `networkd-setlink.c`: attributes of the interface itself, and bringing it up or down.

use sd_basic::parse_util::IPV6_MIN_MTU;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_net_shared::netif_util::net_verify_hardware_address;
use sd_netlink::linux::{
    ARPHRD_CAN, ARPHRD_INFINIBAND, IFF_ALLMULTI, IFF_MULTICAST, IFF_NOARP, IFF_PROMISC, IFF_UP,
};
use sd_netlink::netlink_types_rtnl::*;

use crate::forward::ReloadReply;
use crate::netdev::ipoib::ipoib_set_netlink_message;
use crate::networkd_address::link_drop_ipv6ll_addresses;
use crate::networkd_bridge_vlan::{BRIDGE_VLAN_KEEP_PVID, bridge_vlan_set_message};
use crate::networkd_can::can_set_netlink_message;
use crate::networkd_ipv4acd::link_ipv4acd_enabled;
use crate::networkd_ipv4ll::link_ipv4ll_enabled;
use crate::networkd_ipv6ll::{
    Ipv6LinkLocalAddressGenMode, ipv6ll_addrgen_mode_fill_message, link_get_ipv6ll_addrgen_mode,
    link_set_ipv6ll_addrgen_mode,
};
use crate::networkd_link::{
    link_call_getlink, link_check_ready, link_enter_failed, link_get_by_index, link_get_master,
    link_getlink_handler_internal, link_handle_bound_to_list, link_ipv6_enabled, link_is_up,
};
use crate::networkd_network::{ActivationPolicy, LINK_BRIDGE_PORT_PRIORITY_INVALID};
use crate::networkd_sriov::check_ready_for_all_sr_iov_ports;
use crate::networkd_wiphy::link_rfkilled;
use crate::prelude::*;

type GetLinkHandler = fn(&mut Manager, &mut Message, &Rc<Link>) -> Result;
type SetLinkHandler = fn(&mut Manager, &mut Message, &Rc<Request>, &Rc<Link>) -> Result;

fn get_link_default(m: &mut Manager, message: &mut Message, link: &Rc<Link>) -> Result<bool> {
    link_getlink_handler_internal(m, message, link, "Failed to sync link information")
}

fn get_link_default_handler(m: &mut Manager, message: &mut Message, link: &Rc<Link>) -> Result {
    get_link_default(m, message, link).map(drop)
}

fn get_link_master_handler(m: &mut Manager, message: &mut Message, link: &Rc<Link>) -> Result {
    if get_link_default(m, message, link)? {
        link.master_set.set(true);
    }
    Ok(())
}

fn get_link_update_flag_handler(m: &mut Manager, message: &mut Message, link: &Rc<Link>) -> Result {
    link.set_flags_messages.decrement();
    get_link_default_handler(m, message, link)
}

/// Returns false if the kernel refused.
fn set_link_handler_internal(
    m: &mut Manager,
    message: &Message,
    req: &Request,
    link: &Rc<Link>,
    ignore: bool,
    get_link_handler: Option<GetLinkHandler>,
) -> Result<bool> {
    if let Err(e) = message.errno() {
        let suffix = if ignore { ", ignoring" } else { "" };
        log_link_message_warning_errno!(
            link,
            message,
            e,
            "Failed to set {}{suffix}",
            req.request_type
        );
        if !ignore {
            link_enter_failed(m, link);
        }
        return Ok(false);
    }
    log_link_debug!(link, "{} set.", req.request_type);

    if let Some(handler) = get_link_handler
        && link_call_getlink(m, link, handler).is_err()
    {
        link_enter_failed(m, link);
        return Ok(false);
    }
    if link.set_link_messages.get() == 0 {
        link_check_ready(m, link);
    }
    Ok(true)
}

fn link_set_addrgen_mode_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    if set_link_handler_internal(m, message, req, link, true, None)?
        && let Err(e) = link_drop_ipv6ll_addresses(m, link)
    {
        log_link_warning_errno!(link, e, "Failed to drop IPv6LL addresses");
        link_enter_failed(m, link);
    }
    Ok(())
}

fn link_set_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, false, None).map(drop)
}

fn link_set_ignoring_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, true, None).map(drop)
}

fn link_set_bridge_vlan_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    if set_link_handler_internal(m, message, req, link, false, None)? {
        link.bridge_vlan_set.set(true);
    }
    Ok(())
}

fn link_set_flags_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, false, Some(get_link_default_handler))
        .map(drop)
}

fn link_set_mac_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, true, Some(get_link_default_handler)).map(drop)
}

fn link_set_mac_allow_retry_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    if message.errno() != Err(Errno::EBUSY) {
        return link_set_mac_handler(m, message, req, link);
    }

    // Most real network devices refuse to set its hardware address with -EBUSY when its operstate is not down. See
    // eth_prepare_mac_addr_change() in net/ethernet/eth.c of kernel.
    log_link_message_debug_errno!(
        link,
        message,
        Errno::EBUSY,
        "Failed to set MAC address, retrying again"
    );

    // While this request is in the queue, the new one is dropped as a duplicate.
    request_detach(m, req);
    if link_request_to_set_mac(m, link, false).is_err() {
        link_enter_failed(m, link);
    }
    Ok(())
}

fn link_set_master_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, false, Some(get_link_master_handler)).map(drop)
}

/// Some devices do not support setting master ifindex. Let's ignore error on unsetting master ifindex.
fn link_unset_master_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, true, Some(get_link_master_handler)).map(drop)
}

fn link_set_mtu_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
) -> Result {
    set_link_handler_internal(m, message, req, link, true, Some(get_link_default_handler)).map(drop)
}

fn link_get_arp(link: &Link, network: &Network) -> Option<bool> {
    // Enable ARP when IPv4ACD or IPv4LL is enabled. Otherwise, do not change the flag.
    network
        .arp
        .or_else(|| (link_ipv4acd_enabled(link) || link_ipv4ll_enabled(link)).then_some(true))
}

fn fill_bond(link: &Link, network: &Network, message: &mut Message) -> Result {
    let ifindex = link.ifindex as u32;
    message.open_container(IFLA_LINKINFO)?;
    message.open_container_union(IFLA_INFO_DATA, "bond")?;
    if network.active_slave {
        message.append_u32(IFLA_BOND_ACTIVE_SLAVE, ifindex)?;
    }
    if network.primary_slave {
        message.append_u32(IFLA_BOND_PRIMARY, ifindex)?;
    }
    message.close_container()?;
    message.close_container()
}

fn fill_bridge(network: &Network, message: &mut Message) -> Result {
    message.link_set_family(libc::AF_BRIDGE)?;
    message.open_container(IFLA_PROTINFO)?;
    let mut append = |attr_type, value: Option<bool>| match value {
        Some(b) => message.append_u8(attr_type, b.into()),
        None => Ok(()),
    };
    append(IFLA_BRPORT_GUARD, network.use_bpdu.map(|b| !b))?;
    append(IFLA_BRPORT_MODE, network.hairpin)?;
    append(IFLA_BRPORT_ISOLATED, network.isolated)?;
    append(IFLA_BRPORT_FAST_LEAVE, network.fast_leave)?;
    append(
        IFLA_BRPORT_PROTECT,
        network.allow_port_to_be_root.map(|b| !b),
    )?;
    append(IFLA_BRPORT_UNICAST_FLOOD, network.unicast_flood)?;
    append(IFLA_BRPORT_MCAST_FLOOD, network.multicast_flood)?;
    append(IFLA_BRPORT_MCAST_TO_UCAST, network.multicast_to_unicast)?;
    append(IFLA_BRPORT_NEIGH_SUPPRESS, network.neighbor_suppression)?;
    append(IFLA_BRPORT_LEARNING, network.learning)?;
    append(IFLA_BRPORT_PROXYARP, network.bridge_proxy_arp)?;
    append(IFLA_BRPORT_PROXYARP_WIFI, network.bridge_proxy_arp_wifi)?;
    append(IFLA_BRPORT_LOCKED, network.bridge_locked)?;
    append(IFLA_BRPORT_MAB, network.bridge_mac_authentication_bypass)?;
    append(IFLA_BRPORT_VLAN_TUNNEL, network.bridge_vlan_tunnel)?;
    if network.cost != 0 {
        message.append_u32(IFLA_BRPORT_COST, network.cost)?;
    }
    if network.priority != LINK_BRIDGE_PORT_PRIORITY_INVALID {
        message.append_u16(IFLA_BRPORT_PRIORITY, network.priority)?;
    }
    if let Some(router) = network.multicast_router {
        message.append_u8(IFLA_BRPORT_MULTICAST_ROUTER, router as u8)?;
    }
    message.close_container()
}

fn fill_flags(link: &Link, network: &Network, message: &mut Message) -> Result {
    let settings = [
        (IFF_NOARP, link_get_arp(link, network).map(|arp| !arp)),
        (IFF_MULTICAST, network.multicast),
        (IFF_ALLMULTI, network.allmulticast),
        (IFF_PROMISC, network.promiscuous),
    ];
    let bits = |f: fn(bool) -> bool| {
        settings
            .iter()
            .filter(|(_, value)| value.is_some_and(f))
            .fold(0, |bits, (flag, _)| bits | flag)
    };
    message.link_set_flags(bits(|on| on), bits(|_| true))
}

/// What some of the requests are about is in [`Request::value`].
fn link_configure_fill_message(
    link: &Rc<Link>,
    network: &Network,
    message: &mut Message,
    req: &Request,
) -> Result {
    match req.request_type {
        RequestType::SetLinkAddressGenerationMode => {
            let mode = Ipv6LinkLocalAddressGenMode::ALL
                .get(req.value.get() as usize)
                .ok_or(Errno::EINVAL)?;
            ipv6ll_addrgen_mode_fill_message(message, *mode)
        }
        RequestType::SetLinkBond => fill_bond(link, network, message),
        RequestType::SetLinkBridge => fill_bridge(network, message),
        RequestType::SetLinkBridgeVlan => bridge_vlan_set_message(link, message, true),
        RequestType::DelLinkBridgeVlan => bridge_vlan_set_message(link, message, false),
        RequestType::SetLinkCan => can_set_netlink_message(link, message),
        RequestType::SetLinkFlags => fill_flags(link, network, message),
        RequestType::SetLinkGroup => {
            message.append_u32(IFLA_GROUP, network.group.ok_or(Errno::EINVAL)?)
        }
        RequestType::SetLinkMac => {
            message.append_hw_addr(IFLA_ADDRESS, &link.requested_hw_addr.borrow())
        }
        RequestType::SetLinkIpoib => ipoib_set_netlink_message(link, message),
        RequestType::SetLinkMaster => message.append_u32(IFLA_MASTER, req.value.get()),
        RequestType::SetLinkMtu => message.append_u32(IFLA_MTU, req.value.get()),
        _ => Err(Errno::EINVAL),
    }
}

fn link_configure(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    req: &Rc<Request>,
) -> Result {
    log_link_debug!(link, "Setting {}", req.request_type);
    let (message_type, ifindex) = match req.request_type {
        RequestType::SetLinkBond => (RTM_NEWLINK, link.master_ifindex.get()),
        RequestType::SetLinkCan | RequestType::SetLinkIpoib => (RTM_NEWLINK, link.ifindex),
        RequestType::DelLinkBridgeVlan => (RTM_DELLINK, link.ifindex),
        _ => (RTM_SETLINK, link.ifindex),
    };
    let rtnl = m.rtnl()?;
    let mut message = Message::new_link(&rtnl, message_type, ifindex)?;
    link_configure_fill_message(link, network, &mut message, req)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn netdev_is_ready(netdev: &NetDev) -> bool {
    netdev.state.get() == NetDevState::Ready && netdev.ifindex.get() != 0
}

fn link_adjust_mtu(link: &Rc<Link>, network: &Network, mut mtu: u32) -> u32 {
    let mut min_mtu = link.min_mtu.get();
    let mut origin = "the minimum MTU of the interface";
    if link_ipv6_enabled(link) {
        // IPv6 protocol requires a minimum MTU of IPV6_MTU_MIN(1280) bytes on the interface.
        if min_mtu < IPV6_MIN_MTU {
            min_mtu = IPV6_MIN_MTU;
            origin = "the minimum IPv6 MTU";
        }
        if min_mtu < network.ipv6_mtu {
            min_mtu = network.ipv6_mtu;
            origin = "the requested IPv6 MTU in IPv6MTUBytes=";
        }
    }

    if mtu < min_mtu {
        log_link_warning!(
            link,
            "Bumping the requested MTU {mtu} to {origin} ({min_mtu})"
        );
        mtu = min_mtu;
    }
    let max_mtu = link.max_mtu.get();
    if mtu > max_mtu {
        log_link_warning!(
            link,
            "Reducing the requested MTU {mtu} to the interface's maximum MTU {max_mtu}."
        );
        mtu = max_mtu;
    }
    mtu
}

fn has_kind(link: &Link, kind: &str) -> bool {
    link.kind.as_deref() == Some(kind)
}

fn is_requested(m: &Manager, link: &Rc<Link>, request_type: RequestType) -> bool {
    m.request_queue
        .find(Some(link), request_type, RequestObject::None)
        .is_some()
}

/// EALREADY if there is nothing to do.
fn link_is_ready_to_set_master(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    req: &Request,
) -> Result<bool> {
    let wait_for_mac =
        network.batadv.is_none() && (network.bond.is_some() || network.bridge.is_some());
    if wait_for_mac && is_requested(m, link, RequestType::SetLinkMac) {
        return Ok(false);
    }
    let netdev = [
        &network.batadv,
        &network.bond,
        &network.bridge,
        &network.vrf,
    ]
    .into_iter()
    .flatten()
    .next();
    if !netdev.is_none_or(|netdev| netdev_is_ready(netdev)) {
        return Ok(false);
    }
    let master = netdev.map_or(0, |netdev| netdev.ifindex.get());
    if master == link.master_ifindex.get() {
        link.master_set.set(true);
        return Err(Errno::EALREADY);
    }

    // Do not check link.set_flags_messages here, as it is ok even if link.flags is outdated, and checking the counter causes a deadlock.
    if network.bond.is_some() && link_is_up(link) {
        // The link must be down when joining to bond master.
        link_down_now(m, link)?;
    }

    if network.bridge.is_some()
        && !link_is_up(link)
        && let Some(dev) = { link.dev.borrow().clone() }
    {
        // Some devices require the port to be up before joining the bridge, e.g. Texas Instruments SoC Ethernet running in switch mode.
        match dev.property_bool("ID_NET_BRING_UP_BEFORE_JOINING_BRIDGE") {
            Ok(true) => link_up_now(m, link)?,
            Ok(false) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_link_warning_errno!(
                    link,
                    e,
                    "Failed to get or parse ID_NET_BRING_UP_BEFORE_JOINING_BRIDGE property, ignoring"
                );
            }
        }
    }

    req.value.set(master as u32);
    Ok(true)
}

/// EALREADY if there is nothing to do.
fn link_is_ready_to_set_link(
    m: &mut Manager,
    link: &Rc<Link>,
    network: &Network,
    req: &Request,
) -> Result<bool> {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(false);
    }
    let misses_master = network.keep_master && link.master_ifindex.get() <= 0;

    match req.request_type {
        RequestType::SetLinkBond | RequestType::SetLinkBridge => {
            Ok(link.master_set.get() && !misses_master)
        }
        RequestType::SetLinkBridgeVlan => {
            Ok(link.master_set.get() && (!misses_master || has_kind(link, "bridge")))
        }
        RequestType::DelLinkBridgeVlan => Ok(link.bridge_vlan_set.get()),
        RequestType::SetLinkCan => {
            // Do not check link.set_flags_messages here, as it is ok even if link.flags is outdated, and checking the counter causes a
            // deadlock.
            if link_is_up(link) {
                // The CAN interface must be down to configure bitrate, etc...
                link_down_now(m, link)?;
            }
            Ok(true)
        }
        RequestType::SetLinkMac => {
            if req.value.get() == MAC_SECOND_ATTEMPT {
                // The first attempt failed as the interface was up. The slaves of a bond have to be down as well.
                link_down_now(m, link)?;
                if has_kind(link, "bond") {
                    link_down_slave_links(m, link)?;
                }
            }
            Ok(true)
        }
        RequestType::SetLinkMaster => link_is_ready_to_set_master(m, link, network, req),
        RequestType::SetLinkMtu => {
            // Changing FD mode may affect MTU. See https://docs.kernel.org/networking/can.html#can-fd-flexible-data-rate-driver-support
            if is_requested(m, link, RequestType::SetLinkIpoib)
                || is_requested(m, link, RequestType::SetLinkCan)
            {
                return Ok(false);
            }
            let mtu = link_adjust_mtu(link, network, req.value.get());
            if mtu == link.mtu.get() {
                return Err(Errno::EALREADY);
            }
            req.value.set(mtu);
            Ok(true)
        }
        _ => Ok(true),
    }
}

fn link_process_set_link(m: &mut Manager, req: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    let Some(network) = link.network() else {
        return Ok(false);
    };
    match link_is_ready_to_set_link(m, link, &network, req) {
        Ok(true) => {}
        // Cancel the request.
        Err(Errno::EALREADY) => return Ok(true),
        r => return r,
    }
    link_configure(m, link, &network, req).inspect_err(|e| {
        log_link_warning_errno_field!(link, e, "Failed to set {}", req.request_type);
    })?;
    Ok(true)
}

/// Returns whether the request is new, and the request.
fn link_request_set_link(
    m: &mut Manager,
    link: &Rc<Link>,
    request_type: RequestType,
    netlink_handler: SetLinkHandler,
) -> Result<(bool, Rc<Request>)> {
    let r = link_queue_request_full(
        m,
        link,
        request_type,
        RequestObject::None,
        link_process_set_link,
        Some(&link.set_link_messages),
        Some(Rc::new(move |m, message, req| match req.link() {
            Some(link) => netlink_handler(m, message, req, link),
            None => Err(Errno::EINVAL),
        })),
    )
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to request to set {request_type}"))?;
    log_link_debug!(link, "Requested to set {request_type}");
    Ok(r)
}

/// EINVAL if there is no .network file, which does not happen while the interface is configured.
fn network_of(link: &Link) -> Result<Rc<Network>> {
    link.network().ok_or(Errno::EINVAL)
}

pub fn link_request_to_set_addrgen_mode(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !socket_ipv6_is_supported() {
        return Ok(());
    }
    let mode = link_get_ipv6ll_addrgen_mode(link);
    if link.ipv6ll_address_gen_mode.get() == Some(mode) {
        return Ok(());
    }

    // If the link is already up, then changing the mode by netlink does not take effect until the link goes down. Hence, we need to
    // reset the interface. However, setting the mode by sysctl does not need that. See also issue #22424.
    if mode != Ipv6LinkLocalAddressGenMode::None && link_is_up(link) {
        if let Err(e) = link_set_ipv6ll_addrgen_mode(m, link, mode) {
            log_link_warning_errno!(link, e, "Cannot set IPv6 address generation mode, ignoring");
        }
        return Ok(());
    }

    let request_type = RequestType::SetLinkAddressGenerationMode;
    let (_, req) = link_request_set_link(m, link, request_type, link_set_addrgen_mode_handler)?;
    req.value.set(mode as u32);
    Ok(())
}

/// Whether KeepMaster= is set, and the master is of that kind.
fn keeps_master_of_kind(m: &Manager, link: &Link, network: &Network, kind: &str) -> bool {
    network.keep_master && link_get_master(m, link).is_ok_and(|master| has_kind(&master, kind))
}

pub fn link_request_to_set_bond(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    if network.bond.is_none() && !keeps_master_of_kind(m, link, &network, "bond") {
        return Ok(());
    }
    link_request_set_link(m, link, RequestType::SetLinkBond, link_set_handler).map(drop)
}

pub fn link_request_to_set_bridge(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    if network.bridge.is_none() && !keeps_master_of_kind(m, link, &network, "bridge") {
        return Ok(());
    }
    link_request_set_link(
        m,
        link,
        RequestType::SetLinkBridge,
        link_set_ignoring_handler,
    )
    .map(drop)
}

pub fn link_request_to_set_bridge_vlan(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    // If nothing configured, use the default vlan ID.
    if network.bridge_vlan_bitmap.iter().all(|w| *w == 0)
        && network.bridge_vlan_pvid == BRIDGE_VLAN_KEEP_PVID
    {
        return Ok(());
    }
    let of_bridge = network.bridge.is_some() || has_kind(link, "bridge");
    if !of_bridge && !keeps_master_of_kind(m, link, &network, "bridge") {
        return Ok(());
    }

    link.bridge_vlan_set.set(false);
    link_request_set_link(
        m,
        link,
        RequestType::SetLinkBridgeVlan,
        link_set_bridge_vlan_handler,
    )?;
    link_request_set_link(m, link, RequestType::DelLinkBridgeVlan, link_set_handler).map(drop)
}

pub fn link_request_to_set_can(m: &mut Manager, link: &Rc<Link>) -> Result {
    if link.iftype != ARPHRD_CAN || !has_kind(link, "can") {
        return Ok(());
    }
    link_request_set_link(m, link, RequestType::SetLinkCan, link_set_handler).map(drop)
}

pub fn link_request_to_set_flags(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    if link_get_arp(link, &network).is_none()
        && network.multicast.is_none()
        && network.allmulticast.is_none()
        && network.promiscuous.is_none()
    {
        return Ok(());
    }
    link_request_set_link(m, link, RequestType::SetLinkFlags, link_set_flags_handler).map(drop)
}

pub fn link_request_to_set_group(m: &mut Manager, link: &Rc<Link>) -> Result {
    if network_of(link)?.group.is_none() {
        return Ok(());
    }
    link_request_set_link(m, link, RequestType::SetLinkGroup, link_set_handler).map(drop)
}

const MAC_SECOND_ATTEMPT: u32 = 1;

pub fn link_request_to_set_mac(m: &mut Manager, link: &Rc<Link>, allow_retry: bool) -> Result {
    let Some(mut hw_addr) = network_of(link)?.hw_addr.clone() else {
        return Ok(());
    };
    let r = net_verify_hardware_address(
        &link.ifname(),
        true,
        link.iftype,
        &link.hw_addr.borrow(),
        &mut hw_addr,
    );
    *link.requested_hw_addr.borrow_mut() = hw_addr;
    r?;
    if *link.hw_addr.borrow() == *link.requested_hw_addr.borrow() {
        return Ok(());
    }

    let handler = if allow_retry {
        link_set_mac_allow_retry_handler
    } else {
        link_set_mac_handler
    };
    let (is_new, req) = link_request_set_link(m, link, RequestType::SetLinkMac, handler)?;
    if is_new && !allow_retry {
        req.value.set(MAC_SECOND_ATTEMPT);
    }
    Ok(())
}

pub fn link_request_to_set_ipoib(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    if link.iftype != ARPHRD_INFINIBAND
        || (network.ipoib_mode.is_none() && network.ipoib_umcast.is_none())
    {
        return Ok(());
    }
    link_request_set_link(
        m,
        link,
        RequestType::SetLinkIpoib,
        link_set_ignoring_handler,
    )
    .map(drop)
}

pub fn link_request_to_set_master(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    let has_master = network.batadv.is_some()
        || network.bond.is_some()
        || network.bridge.is_some()
        || network.vrf.is_some();
    let handler = if network.keep_master {
        // When KeepMaster=yes, BatmanAdvanced=, Bond=, Bridge=, and VRF= are ignored.
        None
    } else if has_master {
        Some(link_set_master_handler as SetLinkHandler)
    } else if link.master_ifindex.get() != 0 {
        // Unset master only when it is set.
        Some(link_unset_master_handler as SetLinkHandler)
    } else {
        None
    };

    link.master_set.set(handler.is_none());
    match handler {
        Some(handler) => {
            link_request_set_link(m, link, RequestType::SetLinkMaster, handler).map(drop)
        }
        None => Ok(()),
    }
}

pub fn link_request_to_set_mtu(m: &mut Manager, link: &Rc<Link>, mtu: u32) -> Result {
    if mtu == 0 {
        return Ok(());
    }
    let (_, req) = link_request_set_link(m, link, RequestType::SetLinkMtu, link_set_mtu_handler)?;
    req.value.set(mtu);
    Ok(())
}

fn link_get_requested_mtu_by_stacked_netdevs(link: &Link, network: &Network) -> u32 {
    // See netif_reduces_vlan_mtu() in kernel.
    let vlan_header = if has_kind(link, "macsec") { 4 } else { 0 };
    let requested = |dev: &Rc<NetDev>| match dev.kind {
        // See vlan_dev_change_mtu() in kernel.
        NetDevKind::Vlan if dev.mtu > 0 => dev.mtu.saturating_add(vlan_header),
        // See macvlan_change_mtu() in kernel.
        NetDevKind::Macvlan => dev.mtu,
        _ => 0,
    };
    network
        .stacked_netdevs
        .values()
        .map(requested)
        .max()
        .unwrap_or(0)
}

pub fn link_configure_mtu(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = network_of(link)?;
    if network.mtu > 0 {
        return link_request_to_set_mtu(m, link, network.mtu);
    }
    let mtu = link_get_requested_mtu_by_stacked_netdevs(link, &network);
    if link.mtu.get() >= mtu {
        return Ok(());
    }
    log_link_notice!(
        link,
        "Bumping MTU bytes from {} to {mtu} because of stacked device. If it is not desired, then please explicitly \
         specify MTUBytes= setting.",
        link.mtu.get()
    );
    link_request_to_set_mtu(m, link, mtu)
}

/// For older kernels (specifically, older than 9d5ef190e5615a7b63af89f88c4106a5bc127974, kernel-5.12), it is necessary to bring up a
/// DSA slave that its master interface is already up. And bringing up the slave fails with -ENETDOWN. So, let's bring up the master
/// even if it is not managed by us, and try to bring up the slave after the master becomes up. Returns whether that is requested.
fn link_up_dsa_slave(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    let master = link.dsa_master_ifindex.get();
    if master <= 0 || link.driver.borrow().as_deref() != Some("dsa") {
        return Ok(false);
    }
    let Ok(master) = link_get_by_index(m, master) else {
        return Ok(false);
    };
    if master.state.get() == LinkState::Unmanaged {
        // If the DSA master interface is unmanaged, then it will never become up. Let's request to bring up the master.
        link_request_to_bring_up_or_down(m, &master, true)?;
    }
    link_request_to_bring_up_or_down(m, link, true)?;
    Ok(true)
}

fn up_or_down(up: bool) -> &'static str {
    if up { "up" } else { "down" }
}

/// Asks for the flags that the interface has now, which counts as a message about flags. Returns false if the link failed.
fn link_update_flags(m: &mut Manager, link: &Rc<Link>) -> bool {
    if link_call_getlink(m, link, get_link_update_flag_handler).is_err() {
        link_enter_failed(m, link);
        return false;
    }
    link.set_flags_messages.increment();
    true
}

fn link_up_or_down_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    up: bool,
) -> Result {
    let link = req.link().ok_or(Errno::EINVAL)?;
    match message.errno() {
        Err(Errno::ENETDOWN) if up && link_up_dsa_slave(m, link) == Ok(true) => {
            log_link_message_debug_errno!(
                link,
                message,
                Errno::ENETDOWN,
                "Could not bring up dsa slave, retrying again after dsa master becomes up"
            );
        }
        Err(e) => {
            log_link_message_warning_errno!(
                link,
                message,
                e,
                "Could not bring {} interface, ignoring",
                up_or_down(up)
            );
        }
        Ok(()) => {}
    }

    if link_update_flags(m, link) && req.request_type == RequestType::ActivateLink {
        link.activated.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn new_up_or_down_message(rtnl: &Netlink, link: &Link, up: bool) -> Result<Message> {
    let mut message = Message::new_link(rtnl, RTM_SETLINK, link.ifindex)?;
    message.link_set_flags(if up { IFF_UP } else { 0 }, IFF_UP)?;
    Ok(message)
}

fn link_up_or_down(m: &mut Manager, link: &Rc<Link>, up: bool, req: &Rc<Request>) -> Result {
    // The log message is checked by test_bond_active_slave() in upstream's systemd-networkd-tests.py.
    log_link_debug!(link, "Bringing link {}", up_or_down(up));
    let rtnl = m.rtnl()?;
    let mut message = new_up_or_down_message(&rtnl, link, up)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn link_is_ready_to_activate_one(link: &Rc<Link>, allow_unmanaged: bool) -> bool {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured | LinkState::Unmanaged
    ) {
        return false;
    }
    if link.network().is_none() {
        return allow_unmanaged;
    }
    link.set_link_messages.get() == 0
}

fn link_is_ready_to_activate(m: &Manager, link: &Rc<Link>, up: bool) -> bool {
    check_ready_for_all_sr_iov_ports(m, link, false, link_is_ready_to_activate_one)
        && !(up && link_rfkilled(m, link) == Ok(true))
}

fn link_process_activation(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    up: bool,
) -> Result<bool> {
    if !link_is_ready_to_activate(m, link, up) {
        return Ok(false);
    }
    link_up_or_down(m, link, up, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to activate link"))?;
    Ok(true)
}

pub fn link_request_to_activate(m: &mut Manager, link: &Rc<Link>) -> Result {
    let up = match network_of(link)?.activation_policy {
        Some(policy @ (ActivationPolicy::Bound | ActivationPolicy::Manual)) => {
            if policy == ActivationPolicy::Bound {
                link_handle_bound_to_list(m, link)?;
            }
            link.activated.set(true);
            link_check_ready(m, link);
            return Ok(());
        }
        Some(ActivationPolicy::Down | ActivationPolicy::AlwaysDown) => false,
        Some(ActivationPolicy::Up | ActivationPolicy::AlwaysUp) | None => true,
    };

    link.activated.set(false);
    link_queue_request_full(
        m,
        link,
        RequestType::ActivateLink,
        RequestObject::None,
        move |m, req, link| link_process_activation(m, req, link, up),
        Some(&link.set_flags_messages),
        Some(Rc::new(move |m, message, req| {
            link_up_or_down_handler(m, message, req, up)
        })),
    )
    .map_err(|e| log_link_error_errno!(link, e, "Failed to request to activate link"))?;
    log_link_debug!(link, "Requested to activate link");
    Ok(())
}

fn link_is_ready_to_bring_up_or_down(m: &Manager, link: &Link, up: bool) -> bool {
    let dsa_master = link.dsa_master_ifindex.get();
    // The master interface must be up, see link_up_dsa_slave().
    if up
        && dsa_master > 0
        && !link_get_by_index(m, dsa_master).is_ok_and(|master| link_is_up(&master))
    {
        return false;
    }
    match link.state.get() {
        LinkState::Unmanaged => true,
        LinkState::Configuring | LinkState::Configured => {
            link.set_link_messages.get() == 0
                && link.activated.get()
                && !(up && link_rfkilled(m, link) == Ok(true))
        }
        _ => false,
    }
}

fn link_process_up_or_down(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    up: bool,
) -> Result<bool> {
    if !link_is_ready_to_bring_up_or_down(m, link, up) {
        return Ok(false);
    }
    link_up_or_down(m, link, up, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to bring link {}", up_or_down(up)))?;
    Ok(true)
}

pub fn link_request_to_bring_up_or_down(m: &mut Manager, link: &Rc<Link>, up: bool) -> Result {
    link_queue_request_full(
        m,
        link,
        RequestType::UpDown,
        RequestObject::None,
        move |m, req, link| link_process_up_or_down(m, req, link, up),
        Some(&link.set_flags_messages),
        Some(Rc::new(move |m, message, req| {
            link_up_or_down_handler(m, message, req, up)
        })),
    )
    .map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to request to bring link {}",
            up_or_down(up)
        )
    })?;
    log_link_debug!(link, "Requested to bring link {}", up_or_down(up));
    Ok(())
}

/// Not through the queue. The handler is called after the message is not counted in `set_flags_messages` anymore.
fn call_up_or_down(
    m: &mut Manager,
    link: &Rc<Link>,
    up: bool,
    handler: impl Fn(&mut Manager, &mut Message, &Rc<Link>) -> Result + 'static,
) -> Result {
    let rtnl = m.rtnl()?;
    let mut message = new_up_or_down_message(&rtnl, link, up)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not allocate RTM_SETLINK message"))?;
    let l = Rc::clone(link);
    let handler = Rc::new(move |m: &mut Manager, message: &mut Message| {
        l.set_flags_messages.decrement();
        handler(m, message, &l)
    });
    rtnl.call_async(&mut message, handler, 0, "link_up_or_down_now")
        .map_err(|e| log_link_warning_errno!(link, e, "Could not send rtnetlink message"))?;
    link.set_flags_messages.increment();
    Ok(())
}

pub fn link_up_or_down_now(m: &mut Manager, link: &Rc<Link>, up: bool) -> Result {
    log_link_debug!(link, "Bringing link {}", up_or_down(up));
    call_up_or_down(m, link, up, move |m, message, link| {
        if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
            return Ok(());
        }
        if let Err(e) = message.errno() {
            log_link_message_warning_errno!(
                link,
                message,
                e,
                "Could not bring {} interface, ignoring",
                up_or_down(up)
            );
        }
        link_update_flags(m, link);
        Ok(())
    })
}

pub fn link_up_now(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_up_or_down_now(m, link, true)
}

pub fn link_down_now(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_up_or_down_now(m, link, false)
}

/// `reply` is called with what the kernel says.
pub fn link_up_or_down_now_by_varlink(
    m: &mut Manager,
    link: &Rc<Link>,
    up: bool,
    reply: ReloadReply,
) -> Result {
    log_link_debug!(link, "Bringing link {} (varlink)", up_or_down(up));
    call_up_or_down(m, link, up, move |m, message, link| {
        let r = message.errno();
        reply(m, r);
        if let Err(e) = r {
            log_link_message_warning_errno!(
                link,
                message,
                e,
                "Could not bring {} interface",
                up_or_down(up)
            );
        }
        if link.state.get() != LinkState::Linger {
            link_update_flags(m, link);
        }
        Ok(())
    })
}

pub fn link_down_slave_links(m: &mut Manager, link: &Link) -> Result {
    let slaves: Vec<_> = link.slaves.borrow().values().cloned().collect();
    slaves.iter().try_for_each(|slave| link_down_now(m, slave))
}

pub fn link_remove(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_debug!(link, "Removing link.");
    let rtnl = m.rtnl()?;
    let mut message = Message::new_link(&rtnl, RTM_DELLINK, link.ifindex)
        .map_err(|e| log_link_debug_errno!(link, e, "Could not allocate RTM_DELLINK message"))?;
    let l = Rc::clone(link);
    let handler = Rc::new(move |_: &mut Manager, message: &mut Message| {
        if !matches!(l.state.get(), LinkState::Failed | LinkState::Linger)
            && let Err(e) = message.errno()
        {
            log_link_message_warning_errno!(l, message, e, "Could not remove interface, ignoring");
        }
        Ok(())
    });
    rtnl.call_async(&mut message, handler, 0, "link_remove")
        .map_err(|e| log_link_debug_errno!(link, e, "Could not send rtnetlink message"))?;
    Ok(())
}

#[cfg(test)]
#[path = "tests/networkd_setlink.rs"]
mod tests;
