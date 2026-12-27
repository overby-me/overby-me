//! ProxyNeighbor=: addresses that we answer for, although they are somewhere else.

use sd_basic::in_addr_util::{
    in_addr_family, in_addr_from_string_auto, in_addr_is_multicast, in_addr_is_null,
    in_addr_to_string,
};
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_netlink::linux::NTF_PROXY;
use sd_netlink::netlink_types_rtnl::{NDA_DST, RTM_NEWNEIGH};

use crate::networkd_link::{link_check_ready, link_is_ready_to_configure, link_set_state};
use crate::prelude::*;

pub fn network_adjust_neighbor_proxy(network: &mut Network) {
    let Network {
        filename,
        neighbor_proxy_addresses,
        ipv6_proxy_ndp,
        ..
    } = network;
    neighbor_proxy_addresses.retain(|address| {
        // For IPv4 the sysctl proxy_arp is not needed.
        if address.is_ipv4() {
            return true;
        }
        let a = in_addr_to_string(*address);
        if !socket_ipv6_is_supported() {
            log_warning!(
                "{filename}: Specified IPv6 proxy NDP address {a}, but IPv6 is not supported by the kernel, ignoring."
            );
            return false;
        }
        if *ipv6_proxy_ndp == Some(false) {
            log_warning!("{filename}: Specified IPv6 proxy NDP address {a}, but IPv6ProxyNDP= is disabled, ignoring.");
            return false;
        }
        // The entries have no effect without the sysctl proxy_ndp.
        *ipv6_proxy_ndp = Some(true);
        true
    });
}

fn neighbor_proxy_address_configure_handler(
    m: &mut Manager,
    message: &Message,
    link: &Rc<Link>,
) -> Result {
    if let Err(e) = message.errno() {
        log_link_message_warning_errno!(
            link,
            message,
            e,
            "Could not add neighbor proxy address entry, ignoring"
        );
    }
    if link.static_neighbor_proxy_messages.get() == 0 {
        log_link_debug!(link, "Neighbor proxy addresses set.");
        link.static_neighbor_proxy_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn neighbor_proxy_address_configure(
    m: &Manager,
    address: IpAddr,
    link: &Link,
    req: &Rc<Request>,
) -> Result {
    let rtnl = m.rtnl()?;
    let mut message =
        Message::new_neigh(&rtnl, RTM_NEWNEIGH, link.ifindex, in_addr_family(address))?;
    message.neigh_set_flags(NTF_PROXY)?;
    message.append_in_addr(NDA_DST, address)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn neighbor_proxy_address_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    address: IpAddr,
) -> Result<bool> {
    if !link_is_ready_to_configure(m, link, false) {
        return Ok(false);
    }
    neighbor_proxy_address_configure(m, address, link, req).map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to configure neighbor proxy address")
    })?;
    Ok(true)
}

pub fn link_request_static_neighbor_proxy_addresses(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    link.static_neighbor_proxy_configured.set(false);

    for address in network.neighbor_proxy_addresses.iter().copied() {
        link_queue_request_full(
            m,
            link,
            RequestType::NeighborProxy,
            RequestObject::NeighborProxy(address),
            move |m, req, link| neighbor_proxy_address_process_request(m, req, link, address),
            Some(&link.static_neighbor_proxy_messages),
            Some(Rc::new(|m, message, req| match req.link() {
                Some(link) => neighbor_proxy_address_configure_handler(m, message, link),
                None => Err(Errno::EINVAL),
            })),
        )
        .map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to request neighbor proxy address")
        })?;
    }

    if link.static_neighbor_proxy_messages.get() == 0 {
        link.static_neighbor_proxy_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Setting neighbor proxy addresses.");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

pub fn config_parse_neighbor_proxy_address(
    c: &ParseContext<'_>,
    addresses: &mut IndexSet<IpAddr>,
) -> Result<bool> {
    let ParseContext { lvalue, rvalue, .. } = c;
    if rvalue.is_empty() {
        addresses.clear();
        return Ok(true);
    }
    let a = match in_addr_from_string_auto(rvalue) {
        Ok(a) => a,
        Err(e) => return c.parse_error(e),
    };
    // The kernel would refuse these.
    let what = if in_addr_is_null(a) {
        "the ANY address"
    } else if in_addr_is_multicast(a) {
        "a multicast address"
    } else if a == Ipv4Addr::BROADCAST {
        "the limited broadcast address"
    } else {
        addresses.insert(a);
        return Ok(true);
    };
    conf_log!(
        c,
        LOG_WARNING,
        "{lvalue}= cannot be {what}, ignoring: {rvalue}"
    );
    Ok(false)
}

#[cfg(test)]
#[path = "tests/networkd_neighbor_proxy.rs"]
mod tests;
