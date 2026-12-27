//! `src/libsystemd/sd-network/sd-network.c`: what systemd-networkd says about the network and about its links, in files
//! below `/run/systemd/netif/`.

use sd_basic::env_file::parse_env_file;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::parse_util::{parse_boolean, parse_ifindex};
use sd_basic::strv::{strv_split, strv_split_full, strv_uniq};
use sd_basic::{Errno, Result};

pub use sd_shared::sd_network::*;

fn link_state_file(ifindex: i32) -> Result<String> {
    if ifindex <= 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(format!("/run/systemd/netif/links/{ifindex}"))
    }
}

/// ENODATA if it is not known, ENOENT if systemd-networkd does not know the link.
fn network_link_get_string(ifindex: i32, field: &str) -> Result<String> {
    let [s] = parse_env_file(&link_state_file(ifindex)?, [field])?;
    s.filter(|s| !s.is_empty()).ok_or(Errno::ENODATA)
}

fn network_link_get_boolean(ifindex: i32, key: &str) -> Result<bool> {
    parse_boolean(&network_link_get_string(ifindex, key)?)
}

fn network_link_get_strv(ifindex: i32, key: &str) -> Result<Vec<String>> {
    let mut l = strv_split(&network_link_get_string(ifindex, key)?, None);
    strv_uniq(&mut l);
    Ok(l)
}

fn link_get_config_file_dropins_internal(ifindex: i32, field: &str) -> Result<Vec<String>> {
    strv_split_full(
        &network_link_get_string(ifindex, field)?,
        Some(":"),
        ExtractFlags::CUNESCAPE,
    )
}

fn network_link_get_ifindexes(ifindex: i32, key: &str) -> Result<Vec<i32>> {
    parse_ifindexes(&network_link_get_string(ifindex, key)?)
}

fn parse_ifindexes(s: &str) -> Result<Vec<i32>> {
    strv_split_full(s, None, ExtractFlags::empty())?
        .iter()
        .map(|word| parse_ifindex(word))
        .collect()
}

macro_rules! link_getters {
    ($read:ident -> $type:ty { $($name:ident = $field:literal;)* }) => {
        $(pub fn $name(ifindex: i32) -> Result<$type> {
            $read(ifindex, $field)
        })*
    };
}

link_getters! { network_link_get_string -> String {
    sd_network_link_get_setup_state = "ADMIN_STATE";
    sd_network_link_get_network_file = "NETWORK_FILE";
    sd_network_link_get_netdev_file = "NETDEV_FILE";
    sd_network_link_get_operational_state = "OPER_STATE";
    sd_network_link_get_required_family_for_online = "REQUIRED_FAMILY_FOR_ONLINE";
    sd_network_link_get_carrier_state = "CARRIER_STATE";
    sd_network_link_get_address_state = "ADDRESS_STATE";
    sd_network_link_get_ipv4_address_state = "IPV4_ADDRESS_STATE";
    sd_network_link_get_ipv6_address_state = "IPV6_ADDRESS_STATE";
    sd_network_link_get_online_state = "ONLINE_STATE";
    sd_network_link_get_dhcp6_client_iaid_string = "DHCP6_CLIENT_IAID";
    sd_network_link_get_dhcp6_client_duid_string = "DHCP6_CLIENT_DUID";
    sd_network_link_get_required_operstate_for_online = "REQUIRED_OPER_STATE_FOR_ONLINE";
    sd_network_link_get_activation_policy = "ACTIVATION_POLICY";
    sd_network_link_get_llmnr = "LLMNR";
    sd_network_link_get_mdns = "MDNS";
    sd_network_link_get_dns_over_tls = "DNS_OVER_TLS";
    sd_network_link_get_dnssec = "DNSSEC";
    sd_network_link_get_captive_portal = "CAPTIVE_PORTAL";
}}

link_getters! { network_link_get_boolean -> bool {
    sd_network_link_get_required_for_online = "REQUIRED_FOR_ONLINE";
    sd_network_link_get_dns_default_route = "DNS_DEFAULT_ROUTE";
}}

link_getters! { network_link_get_strv -> Vec<String> {
    sd_network_link_get_dnssec_negative_trust_anchors = "DNSSEC_NTA";
    sd_network_link_get_dns = "DNS";
    sd_network_link_get_ntp = "NTP";
    sd_network_link_get_sip = "SIP";
    sd_network_link_get_search_domains = "DOMAINS";
    sd_network_link_get_route_domains = "ROUTE_DOMAINS";
}}

link_getters! { link_get_config_file_dropins_internal -> Vec<String> {
    sd_network_link_get_network_file_dropins = "NETWORK_FILE_DROPINS";
    sd_network_link_get_netdev_file_dropins = "NETDEV_FILE_DROPINS";
}}

link_getters! { network_link_get_ifindexes -> Vec<i32> {
    sd_network_link_get_carrier_bound_to = "CARRIER_BOUND_TO";
    sd_network_link_get_carrier_bound_by = "CARRIER_BOUND_BY";
}}

/// Tells whether there is news about a link.
pub fn sd_network_link_get_stat(ifindex: i32) -> Result<nix::sys::stat::FileStat> {
    nix::sys::stat::stat(link_state_file(ifindex)?.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ifindexes() {
        assert_eq!(parse_ifindexes("1 23  4"), Ok(vec![1, 23, 4]));
        assert_eq!(parse_ifindexes("1 0"), Err(Errno::EINVAL));
        assert_eq!(parse_ifindexes("eth0"), Err(Errno::EINVAL));
    }

    #[test]
    fn links_have_positive_numbers() {
        assert_eq!(sd_network_link_get_setup_state(0), Err(Errno::EINVAL));
        assert_eq!(sd_network_link_get_dns(-1), Err(Errno::EINVAL));
        assert_eq!(
            sd_network_link_get_required_for_online(i32::MAX),
            Err(Errno::ENOENT)
        );
        assert_eq!(
            sd_network_link_get_stat(i32::MAX).map(drop),
            Err(Errno::ENOENT)
        );
    }
}
