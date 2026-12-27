//! network-tables.txt has the names of upstream's enums in the order of their numbers, as test-network-tables prints them.

use libsystemd_network::dhcp6_protocol::{
    dhcp6_message_status_to_string, dhcp6_message_type_to_string,
};
use libsystemd_network::sd_lldp_rx::LldpRxEvent;
use sd_net_shared::ethtool_util::Duplex;

use crate::forward::*;
use crate::netdev::bond_util::*;
use crate::netdev::ipvlan_util::*;
use crate::netdev::macvlan_util::MacVlanMode;
use crate::netdev::tunnel::TunnelMode;
use crate::networkd_dns::UseDomains;
use crate::networkd_lldp_rx::LldpMode;
use crate::networkd_radv::{RadvPrefixDelegation, config_parse_router_prefix_delegation};
use crate::networkd_sysctl::Ipv6PrivacyExtensions;
use crate::prelude::*;

fn names(table: &str) -> Vec<&'static str> {
    let tables = include_str!("network-tables.txt");
    let names = tables
        .lines()
        .find_map(|l| l.strip_prefix(table)?.strip_prefix(": "));
    names
        .unwrap_or_else(|| panic!("{table}"))
        .split(',')
        .collect()
}

macro_rules! test_table {
    ($($table:ident: $t:ident,)+) => {
        $(
            let ours: Vec<&str> = $t::ALL.iter().map(|v| v.as_str()).collect();
            assert_eq!(ours, names(stringify!($table)));
            assert!($t::ALL.iter().all(|v| $t::from_string(v.as_str()) == Some(*v)));
        )+
    };
}

#[test]
fn enums() {
    test_table! {
        bond_ad_select: BondAdSelect,
        bond_arp_all_targets: BondArpAllTargets,
        bond_arp_validate: BondArpValidate,
        bond_fail_over_mac: BondFailOverMac,
        bond_lacp_rate: BondLacpRate,
        bond_mode: BondMode,
        bond_primary_reselect: BondPrimaryReselect,
        bond_xmit_hash_policy: BondXmitHashPolicy,
        use_domains: UseDomains,
        duplex: Duplex,
        tunnel_mode: TunnelMode,
        ipv6_privacy_extensions: Ipv6PrivacyExtensions,
        ipvlan_flags: IpVlanFlags,
        ipvlan_mode: IpVlanMode,
        link_operstate: LinkOperationalState,
        lldp_mode: LldpMode,
        lldp_rx_event: LldpRxEvent,
        macvlan_mode: MacVlanMode,
        netdev_kind: NetDevKind,
    }
}

#[test]
fn numbers() {
    let status: Vec<&str> = (0..=u16::MAX)
        .filter_map(dhcp6_message_status_to_string)
        .collect();
    assert_eq!(status, names("dhcp6_message_status"));
    let types: Vec<&str> = (0..=u8::MAX)
        .filter_map(dhcp6_message_type_to_string)
        .collect();
    assert_eq!(types, names("dhcp6_message_type"));
    let families: Vec<&str> = (0..=3)
        .map(|f| AddressFamily::from_bits_truncate(f).as_str())
        .collect();
    assert_eq!(families, names("address_family"));
    assert!(
        families
            .iter()
            .zip(0..)
            .all(|(name, f)| AddressFamily::from_string(name).is_some_and(|x| x.bits() == f))
    );
}

#[test]
fn prefix_delegation() {
    for (rvalue, n) in names("radv_prefix_delegation").into_iter().zip(0..) {
        let mut ra = RadvPrefixDelegation::empty();
        let c = ParseContext {
            unit: None,
            filename: "filename",
            line: 1,
            section: Some("Network"),
            section_line: 1,
            lvalue: "IPv6PrefixDelegation",
            ltype: 0,
            rvalue,
        };
        config_parse_router_prefix_delegation(&c, &mut ra).unwrap();
        assert_eq!(ra.bits(), n, "{rvalue}");
    }
}

#[test]
fn config_states() {
    use crate::networkd_util::{NetworkConfigState, network_config_state_to_string};

    let names: Vec<String> = NetworkConfigState::all()
        .iter()
        .map(network_config_state_to_string)
        .collect();
    assert_eq!(
        names,
        [
            "requesting",
            "configuring",
            "configured",
            "marked",
            "removing"
        ]
    );
    assert_eq!(
        network_config_state_to_string(NetworkConfigState::from_bits_retain(u32::MAX)),
        names.join(",")
    );
}
