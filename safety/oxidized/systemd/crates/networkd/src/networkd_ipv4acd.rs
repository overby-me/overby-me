//! Address conflict detection for IPv4 addresses, before they are configured and as long as they are.

use libsystemd_network::sd_ipv4acd::Ipv4AcdEvent;
use sd_basic::ether_addr_util::ether_addr_is_null;
use sd_basic::in_addr_util::in_addr_to_string;
use sd_netlink::linux::{ARPHRD_ETHER, IFF_LOOPBACK, IPVLAN_MODE_L3, IPVLAN_MODE_L3S};

use crate::forward::*;
use crate::netdev::ipvlan::link_get_ipvlan_mode;
use crate::networkd_address::{Address, address_get_harder, address_remove};
use crate::networkd_dhcp4::dhcp4_lease_lost;
use crate::networkd_link::{link_enter_failed, link_get_by_hw_addr, link_has_carrier};
use crate::prelude::*;

/// The hardware address if it can be used for ARP.
fn link_get_mac(link: &Link) -> Option<EtherAddr> {
    link.hw_addr
        .borrow()
        .ether()
        .filter(|mac| !ether_addr_is_null(mac))
}

pub fn link_ipv4acd_supported(link: &Link) -> bool {
    link.flags.get() & IFF_LOOPBACK == 0
        // InfiniBand might work, too, but not with the library.
        && link.iftype == ARPHRD_ETHER
        && link_get_mac(link).is_some()
        && link.kind.as_deref() != Some("vrf")
        // There is no ARP in these modes.
        && !matches!(link_get_ipvlan_mode(link), Some(IPVLAN_MODE_L3 | IPVLAN_MODE_L3S))
}

fn address_ipv4acd_enabled(link: &Link, address: &Address) -> bool {
    address.family == AF_INET
        && address
            .duplicate_address_detection
            .contains(AddressFamily::IPV4)
        && matches!(
            address.source.get(),
            NetworkConfigSource::Static | NetworkConfigSource::Dhcp4
        )
        && link_ipv4acd_supported(link)
}

pub fn link_ipv4acd_enabled(link: &Link) -> bool {
    link.network().is_some_and(|n| {
        n.addresses_by_section
            .values()
            .any(|a| address_ipv4acd_enabled(link, a))
    })
}

fn ipv4acd_get(link: &Link, address: &Address) -> Option<Rc<Ipv4Acd>> {
    link.ipv4acd_by_address.borrow().get(address).cloned()
}

fn ipv4acds(link: &Link) -> Vec<Rc<Ipv4Acd>> {
    link.ipv4acd_by_address.borrow().values().cloned().collect()
}

/// Whether nothing speaks against using the address, so also true if there is no detection for it.
pub fn ipv4acd_bound(link: &Link, address: &Address) -> bool {
    address.family != AF_INET || ipv4acd_get(link, address).is_none_or(|acd| acd.is_bound())
}

fn static_ipv4acd_address_remove(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Rc<Address>,
    on_conflict: bool,
) -> Result {
    if !address.exists() {
        return Ok(());
    }
    let a = in_addr_to_string(address.in_addr);
    if on_conflict {
        log_link_warning!(
            link,
            "Dropping address {a}, as an address conflict was detected."
        );
    } else {
        log_link_debug!(link, "Removing address {a}, as the ACD client is stopped.");
    }

    // Not address_remove_and_cancel(): without the request, the interface might become configured without the address.
    address_remove(m, address, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to remove address {a}"))
}

fn dhcp4_address_on_conflict(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_warning!(
        link,
        "Dropping DHCPv4 lease, as an address conflict was detected."
    );

    let client = link.dhcp_client.borrow().clone();
    if let Some(client) = client
        && let Err(e) = client.send_decline(m)
    {
        log_link_warning_errno!(link, e, "Failed to send DHCP DECLINE, ignoring");
    }
    if link.dhcp_lease.borrow().is_none() {
        return Ok(());
    }
    // This removes the address, too.
    dhcp4_lease_lost(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to drop DHCPv4 lease"))
}

fn on_acd(m: &mut Manager, acd: &Rc<Ipv4Acd>, event: Ipv4AcdEvent, link: &Rc<Link>) {
    let key = {
        let acds = link.ipv4acd_by_address.borrow();
        acds.iter()
            .find(|(_, other)| Rc::ptr_eq(other, acd))
            .map(|(key, _)| Rc::clone(key))
    };
    let Some(address) = key.and_then(|key| address_get_harder(m, link, &key)) else {
        return;
    };
    let is_static = address.source.get() == NetworkConfigSource::Static;
    let a = in_addr_to_string(address.in_addr);

    let r = match event {
        Ipv4AcdEvent::Stop if is_static => static_ipv4acd_address_remove(m, link, &address, false),
        // The DHCP client was stopped before, see link_stop_engines().
        Ipv4AcdEvent::Stop => Ok(()),
        Ipv4AcdEvent::Bind => {
            log_link_debug!(link, "Successfully claimed address {a}");
            Ok(())
        }
        Ipv4AcdEvent::Conflict => {
            log_link_warning!(
                link,
                "Dropping address {a}, as an address conflict was detected."
            );
            if is_static {
                static_ipv4acd_address_remove(m, link, &address, true)
            } else {
                dhcp4_address_on_conflict(m, link)
            }
        }
    };
    if r.is_err() {
        link_enter_failed(m, link);
    }
}

fn ipv4acd_check_mac(m: &Manager, mac: &EtherAddr) -> bool {
    HwAddrData::new(mac).is_ok_and(|hw_addr| link_get_by_hw_addr(m, &hw_addr).is_ok())
}

fn ipv4acd_start_one(m: &mut Manager, link: &Rc<Link>, acd: &Rc<Ipv4Acd>) -> Result {
    if acd.is_running() || !link_has_carrier(link) {
        return Ok(());
    }
    acd.start(m, true)
}

/// Starts the detection if there is to be one. Whether the address can be used is known from [`ipv4acd_bound`].
pub fn ipv4acd_configure(m: &mut Manager, link: &Rc<Link>, address: &Address) -> Result {
    let IpAddr::V4(in_addr) = address.in_addr else {
        return Ok(());
    };
    let existing = ipv4acd_get(link, address);

    if !address_ipv4acd_enabled(link, address) {
        if let Some(acd) = existing {
            acd.stop(m);
        }
        return Ok(());
    }
    if let Some(acd) = existing {
        return ipv4acd_start_one(m, link, &acd);
    }

    log_link_debug!(link, "Configuring IPv4ACD for address {in_addr}.");

    let key = Address {
        in_addr_peer: address.in_addr_peer.clone(),
        ..Address::new(address.in_addr, address.prefixlen.get())
    };
    let network = link.network().ok_or(Errno::EINVAL)?;
    let mac = link_get_mac(link).ok_or(Errno::EINVAL)?;

    let acd = Ipv4Acd::new();
    acd.attach_event(0)?;
    acd.set_ifindex(link.ifindex)?;
    acd.set_mac(m, mac)?;
    acd.set_address(m, in_addr)?;
    acd.set_timeout(network.ipv4_dad_timeout_usec);
    let weak = Rc::downgrade(link);
    acd.set_callback(Some(Rc::new(move |m, acd, event| {
        if let Some(link) = weak.upgrade() {
            on_acd(m, acd, event, &link);
        }
    })));
    acd.set_check_mac_callback(Some(Rc::new(|m, _, mac| ipv4acd_check_mac(m, mac))));

    ipv4acd_start_one(m, link, &acd)?;
    link.ipv4acd_by_address
        .borrow_mut()
        .insert(Rc::new(key), acd);
    Ok(())
}

pub fn ipv4acd_detach(m: &mut Manager, link: &Link, address: &Address) {
    let acd = link.ipv4acd_by_address.borrow_mut().swap_remove(address);
    if let Some(acd) = acd {
        acd.free(m);
    }
}

pub fn ipv4acd_update_mac(m: &mut Manager, link: &Link) -> Result {
    let Some(mac) = link_get_mac(link) else {
        return Ok(());
    };
    ipv4acds(link)
        .iter()
        .try_for_each(|acd| acd.set_mac(m, mac))
}

pub fn ipv4acd_start(m: &mut Manager, link: &Rc<Link>) -> Result {
    ipv4acds(link)
        .iter()
        .try_for_each(|acd| ipv4acd_start_one(m, link, acd))
}

pub fn ipv4acd_stop(m: &mut Manager, link: &Link) -> Result {
    ipv4acds(link).iter().for_each(|acd| acd.stop(m));
    Ok(())
}

pub fn ipv4acd_set_ifname(link: &Link) -> Result {
    let ifname = link.ifname();
    ipv4acds(link)
        .iter()
        .try_for_each(|acd| acd.set_ifname(&ifname))
}

#[cfg(test)]
#[path = "tests/networkd_ipv4acd.rs"]
mod tests;
