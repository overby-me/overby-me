//! The DHCPv4 relay agent: one for the manager, to which the links with DHCPRelay= are added.

use libsystemd_network::sd_dhcp_relay::DHCP_RELAY_IFINDEX_UNBOUND;
use sd_basic::conf_parser::{
    config_parse_enum_with_default, config_parse_in_addr_non_null, config_parse_int,
};
use sd_basic::config_items;
use sd_basic::id128::{Id128, sd_id128_get_machine_app_specific};
use sd_basic::in_addr_util::{in_addr_is_link_local, in_addr_is_localhost};
use sd_netlink::linux::RT_SCOPE_UNIVERSE;

use crate::forward::*;
use crate::networkd_address::{Address, address_get, address_is_ready};
use crate::networkd_dhcp_common::{config_parse_dhcp_option, config_parse_dhcp_option_tlv};
use crate::networkd_link::{link_has_carrier, link_is_ready_to_configure};
use crate::prelude::*;

const DHCP_RELAY_APP_REMOTE_ID: Id128 = Id128::make("85bbebd2b856470bb0864cf3d39bc1b5");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpRelayInterfaceMode {
    Upstream,
    Downstream,
    /// For [DHCPServer] RelayTarget=, not a value of the setting: a downstream interface along with a socket for the server that
    /// is not bound to any interface.
    Compat,
}

pub(crate) fn as_ipv4(address: Option<IpAddr>) -> Option<Ipv4Addr> {
    match address {
        Some(IpAddr::V4(a)) if !a.is_unspecified() => Some(a),
        _ => None,
    }
}

fn is_agent_address(network: &Network, a: &Address) -> bool {
    if a.family != AF_INET || a.in_addr_peer.get().is_some() {
        return false;
    }
    match as_ipv4(network.dhcp_relay_agent_address_in_addr) {
        Some(configured) => a.in_addr == configured,
        None => {
            !in_addr_is_localhost(a.in_addr)
                && !in_addr_is_link_local(a.in_addr)
                && a.scope.get() == RT_SCOPE_UNIVERSE
        }
    }
}

pub fn network_adjust_dhcp_relay(m: &Manager, network: &mut Network) {
    if network.dhcp_relay_interface_mode.is_none() {
        return;
    }

    let filename = &network.filename;
    if network.bond.is_some() {
        log_warning!(
            "{filename}: DHCPRelay= is enabled for bond slave. Disabling DHCP relay agent."
        );
    } else if network.dhcp_server {
        log_warning!(
            "{filename}: DHCPRelay= cannot be enabled when DHCPServer= is enabled. Disabling DHCP relay agent."
        );
    } else if network.dhcp.contains(AddressFamily::IPV4) {
        log_warning!(
            "{filename}: DHCPRelay= cannot be enabled when DHCPv4 client is enabled. Disabling DHCP relay agent."
        );
    } else if as_ipv4(m.dhcp_relay_server_address).is_none() {
        log_warning!(
            "{filename}: DHCPRelay= is enabled, but [DHCPRelay] ServerAddress= in networkd.conf is not configured. \
             Disabling DHCP relay agent."
        );
    } else {
        let address = network
            .addresses_by_section
            .values()
            .find(|a| is_agent_address(network, a))
            .cloned();
        if address.is_some() {
            network.dhcp_relay_agent_address = address;
            return;
        }
        match as_ipv4(network.dhcp_relay_agent_address_in_addr) {
            Some(a) => log_warning!(
                "{filename}: Configured AgentAddress={a} not found among static addresses. Disabling DHCP relay agent."
            ),
            None => log_warning!(
                "{filename}: DHCPRelay= is enabled, but no suitable static address configured. Disabling DHCP relay agent."
            ),
        }
    }
    network.dhcp_relay_interface_mode = None;
}

fn manager_configure_dhcp_relay(m: &mut Manager) -> Result<Rc<DhcpRelay>> {
    if let Some(relay) = &m.dhcp_relay {
        return Ok(Rc::clone(relay));
    }

    let server_address = as_ipv4(m.dhcp_relay_server_address).ok_or(Errno::EADDRNOTAVAIL)?;

    let relay = DhcpRelay::new();
    relay.attach_event(0)?;
    relay.set_server_address(server_address)?;
    if m.dhcp_relay_remote_id.is_empty() {
        let id = sd_id128_get_machine_app_specific(DHCP_RELAY_APP_REMOTE_ID)?;
        relay.set_remote_id(id.to_string().as_bytes());
    } else {
        relay.set_remote_id(&m.dhcp_relay_remote_id);
    }
    relay.set_server_identifier_override(m.dhcp_relay_override_server_id);
    relay.set_extra_options(Some(m.dhcp_relay_extra_options.clone()));

    m.dhcp_relay = Some(Rc::clone(&relay));
    Ok(relay)
}

fn link_configure_dhcp_relay(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let agent_address = network
        .dhcp_relay_agent_address
        .as_ref()
        .ok_or(Errno::EINVAL)?;
    let address = as_ipv4(Some(agent_address.in_addr)).ok_or(Errno::EINVAL)?;
    let mode = network.dhcp_relay_interface_mode.ok_or(Errno::EINVAL)?;

    let relay = manager_configure_dhcp_relay(m)?;
    let upstream = mode == DhcpRelayInterfaceMode::Upstream;

    let interface = relay.add_interface(link.ifindex, upstream)?;
    interface.set_ifname(&link.ifname());
    interface.set_address(address, agent_address.prefixlen.get())?;
    if upstream {
        interface.upstream_set_priority(network.dhcp_relay_interface_priority)?;
    } else {
        let gateway_address = as_ipv4(network.dhcp_relay_gateway_address).unwrap_or(address);
        interface.downstream_set_gateway_address(gateway_address)?;
        if network.dhcp_relay_circuit_id.is_empty() {
            interface.downstream_set_circuit_id(link.ifname().as_bytes())?;
        } else {
            interface.downstream_set_circuit_id(&network.dhcp_relay_circuit_id)?;
        }
        interface.downstream_set_virtual_subnet_selection(&network.dhcp_relay_vss)?;
        interface.downstream_set_extra_options(Some(network.dhcp_relay_extra_options.clone()))?;
    }

    *link.dhcp_relay_interface.borrow_mut() = Some(interface);

    if mode == DhcpRelayInterfaceMode::Compat && link.dhcp_relay_interface_compat.borrow().is_none()
    {
        let compat = relay.add_interface(DHCP_RELAY_IFINDEX_UNBOUND, true)?;
        *link.dhcp_relay_interface_compat.borrow_mut() = Some(compat);
    }
    Ok(())
}

fn dhcp_relay_is_ready_to_configure(m: &Manager, link: &Rc<Link>) -> bool {
    link_is_ready_to_configure(m, link, false)
        && link_has_carrier(link)
        && link.static_addresses_configured.get()
        && link
            .network()
            .and_then(|n| address_get(link, n.dhcp_relay_agent_address.as_ref()?))
            .is_some_and(|a| address_is_ready(link, &a))
}

fn dhcp_relay_process_request(m: &mut Manager, _: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    if !dhcp_relay_is_ready_to_configure(m, link) {
        return Ok(false);
    }

    link_configure_dhcp_relay(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure DHCP relay agent"))?;
    log_link_debug!(link, "DHCP relay agent is configured.");

    link_start_dhcp_relay(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCP relay agent"))?;
    Ok(true)
}

pub fn link_request_dhcp_relay(m: &mut Manager, link: &Rc<Link>) -> Result {
    if m.state.get() != ManagerState::Running
        || link
            .network()
            .is_none_or(|n| n.dhcp_relay_interface_mode.is_none())
        || link.dhcp_relay_interface.borrow().is_some()
    {
        return Ok(());
    }

    link_queue_request(m, link, RequestType::DhcpRelay, dhcp_relay_process_request).map_err(
        |e| {
            log_link_warning_errno!(
                link,
                e,
                "Failed to request configuring of the DHCP relay agent"
            )
        },
    )?;
    log_link_debug!(link, "Requested configuring of the DHCP relay agent.");
    Ok(())
}

/// Does nothing if it is not configured yet.
pub fn link_start_dhcp_relay(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(interface) = link.dhcp_relay_interface.borrow().clone() else {
        return Ok(());
    };
    if !link_has_carrier(link) {
        return Ok(());
    }

    interface.start(m)?;
    let compat = link.dhcp_relay_interface_compat.borrow().clone();
    if let Some(compat) = compat {
        compat.start(m)?;
    }

    log_link_debug!(link, "Relaying DHCPv4 messages.");
    Ok(())
}

/// Called when an address is removed from the interface.
pub fn link_dhcp_relay_address_dropped(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Address,
) -> Result {
    if m.state.get() != ManagerState::Running || link.network().is_none() {
        return Ok(());
    }
    let Some(interface) = link.dhcp_relay_interface.borrow().clone() else {
        return Ok(());
    };
    if !interface
        .get_address()
        .is_some_and(|(a, prefixlen)| address.in_addr == a && address.prefixlen.get() == prefixlen)
    {
        return Ok(());
    }

    link.dhcp_relay_interface.take();
    interface.free(m);

    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }

    // The address may be configured again later. Then the interface of the relay agent has to follow.
    link_request_dhcp_relay(m, link)
}

/// `None` for the empty string.
pub fn config_parse_dhcp_relay_interface_mode(
    c: &ParseContext<'_>,
    data: &mut Option<DhcpRelayInterfaceMode>,
) -> Result<bool> {
    let from_string = |s: &str| match s {
        "upstream" => Some(Some(DhcpRelayInterfaceMode::Upstream)),
        "downstream" => Some(Some(DhcpRelayInterfaceMode::Downstream)),
        _ => None,
    };
    config_parse_enum_with_default(c, data, from_string, None)
}

config_items! {
    pub fn network_items(n: &mut Network) {
        "DHCPRelay.AgentAddress": config_parse_in_addr_non_null, AF_INET => n.dhcp_relay_agent_address_in_addr;
        "DHCPRelay.GatewayAddress": config_parse_in_addr_non_null, AF_INET => n.dhcp_relay_gateway_address;
        "DHCPRelay.CircuitId": config_parse_dhcp_option, 1 => n.dhcp_relay_circuit_id;
        "DHCPRelay.VirtualSubnetSelection": config_parse_dhcp_option, 1 => n.dhcp_relay_vss;
        "DHCPRelay.ExtraOption": config_parse_dhcp_option_tlv => n.dhcp_relay_extra_options;
        "DHCPRelay.InterfacePriority": config_parse_int => n.dhcp_relay_interface_priority;
    }
}

#[cfg(test)]
#[path = "tests/networkd_dhcp_relay.rs"]
mod tests;
