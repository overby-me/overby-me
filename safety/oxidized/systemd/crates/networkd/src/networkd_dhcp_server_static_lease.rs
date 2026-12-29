//! [DHCPServerStaticLease] sections: the addresses that the DHCPv4 server reserves for known clients.

use libsystemd_network::dns_domain::dns_name_is_valid_ldh;
use sd_basic::conf_log_errno_field;
use sd_basic::config_items;
use sd_basic::ether_addr_util::{ether_addr_is_multicast, ether_addr_is_null, parse_ether_addr};
use sd_basic::in_addr_util::in_addr_from_string;

use crate::prelude::*;

/// The type of a client ID that is an Ethernet address, see RFC 2132.
const CLIENT_ID_TYPE_ETHERNET: u8 = 1;

pub struct DhcpStaticLease {
    pub section: ConfigSection,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    /// Null if not set.
    pub address: Ipv4Addr,
    pub client_id: Vec<u8>,
    pub hostname: Option<String>,
}

fn lease_new_static<'a>(network: &'a mut Network, c: &ParseContext<'_>) -> &'a mut DhcpStaticLease {
    let section = ConfigSection::new(c.filename, c.section_line);
    network
        .dhcp_static_leases_by_section
        .entry(section.clone())
        .or_insert_with(|| DhcpStaticLease {
            section,
            invalid: false,
            address: Ipv4Addr::UNSPECIFIED,
            client_id: Vec::new(),
            hostname: None,
        })
}

fn static_lease_verify(static_lease: &DhcpStaticLease) -> bool {
    if static_lease.invalid {
        return false;
    }
    let ConfigSection { filename, line } = &static_lease.section;
    let ignore = |missing: &str| {
        log_warning!(
            "{filename}: DHCP static lease without {missing}= field configured. Ignoring [DHCPServerStaticLease] \
             section from line {line}."
        );
        false
    };
    if static_lease.address.is_unspecified() {
        return ignore("Address");
    }
    if static_lease.client_id.is_empty() {
        return ignore("MACAddress");
    }
    true
}

pub fn network_drop_invalid_static_leases(network: &mut Network) {
    network
        .dhcp_static_leases_by_section
        .retain(|_, static_lease| static_lease_verify(static_lease));
}

pub fn config_parse_dhcp_static_lease_address(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let lease = lease_new_static(network, c);
    if c.rvalue.is_empty() {
        lease.address = Ipv4Addr::UNSPECIFIED;
        return Ok(true);
    }
    match in_addr_from_string(AF_INET, c.rvalue) {
        Ok(IpAddr::V4(address)) if !address.is_unspecified() => {
            lease.address = address;
            return Ok(true);
        }
        Ok(_) => conf_log!(
            c,
            LOG_WARNING,
            "IPv4 address for DHCPv4 static lease cannot be the ANY address, ignoring assignment: {}",
            c.rvalue
        ),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse IPv4 address for DHCPv4 static lease, ignoring assignment: {}",
                c.rvalue
            );
        }
    }
    lease.invalid = true;
    Ok(false)
}

pub fn config_parse_dhcp_static_lease_hwaddr(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let lease = lease_new_static(network, c);
    if c.rvalue.is_empty() {
        lease.client_id.clear();
        return Ok(true);
    }
    match parse_ether_addr(c.rvalue) {
        Ok(hwaddr) if !ether_addr_is_null(&hwaddr) && !ether_addr_is_multicast(&hwaddr) => {
            lease.client_id = [&[CLIENT_ID_TYPE_ETHERNET], &hwaddr[..]].concat();
            return Ok(true);
        }
        Ok(_) => conf_log!(
            c,
            LOG_WARNING,
            "MAC address for DHCPv4 static lease cannot be null or multicast, ignoring assignment: {}",
            c.rvalue
        ),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse MAC address for DHCPv4 static lease, ignoring assignment: {}",
                c.rvalue
            );
        }
    }
    lease.invalid = true;
    Ok(false)
}

pub fn config_parse_dhcp_static_lease_hostname(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let lease = lease_new_static(network, c);
    if c.rvalue.is_empty() {
        lease.hostname = None;
        return Ok(true);
    }
    if !dns_name_is_valid_ldh(c.rvalue) {
        lease.invalid = true;
        return c.parse_error_full(None, false);
    }
    lease.hostname = Some(c.rvalue.into());
    Ok(true)
}

config_items! {
    pub fn network_items(n: &mut Network) {
        "DHCPServerStaticLease.Address": config_parse_dhcp_static_lease_address;
        "DHCPServerStaticLease.MACAddress": config_parse_dhcp_static_lease_hwaddr;
        "DHCPServerStaticLease.Hostname": config_parse_dhcp_static_lease_hostname;
    }
}
