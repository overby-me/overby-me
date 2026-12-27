//! `networkd-network-gperf.gperf`: which function parses a setting of a .network file. The settings of [Match], [Link], [Network],
//! [Bridge], [LLDP] and [IPoIB] are here, those of other sections in the modules that they belong to.

use sd_basic::condition::ConditionType;
use sd_basic::conf_parser::*;
use sd_basic::socket_util::IfnameValidFlags;
use sd_net_shared::net_condition::*;

use crate::netdev::bridge::{config_parse_bridge_port_priority, config_parse_multicast_router};
use crate::netdev::ipoib::config_parse_ipoib_mode;
use crate::networkd_address_generation::config_parse_address_generation_type;
use crate::networkd_dhcp_common::config_parse_dhcp;
use crate::networkd_dhcp_relay::config_parse_dhcp_relay_interface_mode;
use crate::networkd_dns::*;
use crate::networkd_ipv4ll::{config_parse_ipv4ll, config_parse_ipv4ll_address};
use crate::networkd_ipv6ll::config_parse_ipv6_link_local_address_gen_mode;
use crate::networkd_lldp_rx::config_parse_lldp_mode;
use crate::networkd_lldp_tx::config_parse_lldp_multicast_mode;
use crate::networkd_neighbor_proxy::config_parse_neighbor_proxy_address;
use crate::networkd_network::*;
use crate::networkd_ntp::config_parse_ntp;
use crate::networkd_radv::config_parse_router_prefix_delegation;
use crate::networkd_sysctl::{
    config_parse_ip_forward_deprecated, config_parse_ip_reverse_path_filter,
    config_parse_ipv4_force_igmp_version, config_parse_ipv6_privacy_extensions,
};
use crate::networkd_util::{
    AddressFamily, config_parse_ip_masquerade, config_parse_link_local_address_family,
    config_parse_mud_url,
};
use crate::prelude::*;
use crate::resolve_util::*;
use crate::{
    networkd_address, networkd_address_label, networkd_bridge_fdb, networkd_bridge_mdb,
    networkd_bridge_vlan, networkd_can, networkd_dhcp_prefix_delegation, networkd_dhcp_relay,
    networkd_dhcp_server, networkd_dhcp_server_static_lease, networkd_dhcp4, networkd_dhcp6,
    networkd_ndisc, networkd_neighbor, networkd_nexthop, networkd_radv, networkd_route,
    networkd_routing_policy_rule, networkd_sriov, networkd_wwan, tc,
};

const LEGACY: i32 = Disabled::Legacy as i32;
const ALTERNATIVE: i32 = IfnameValidFlags::ALTERNATIVE.bits() as i32;

sd_basic::config_items! {
    fn own_items(n: &mut Network) {
        "Match.MACAddress": config_parse_hw_addrs => n.match_.hw_addr;
        "Match.PermanentMACAddress": config_parse_hw_addrs => n.match_.permanent_hw_addr;
        "Match.Path": config_parse_match_strv => n.match_.path;
        "Match.Driver": config_parse_match_strv => n.match_.driver;
        "Match.Type": config_parse_match_strv => n.match_.iftype;
        "Match.Kind": config_parse_match_strv => n.match_.kind;
        "Match.WLANInterfaceType": config_parse_match_strv => n.match_.wlan_iftype;
        "Match.SSID": config_parse_match_strv => n.match_.ssid;
        "Match.BSSID": config_parse_ether_addrs => n.match_.bssid;
        "Match.Name": config_parse_match_ifnames, ALTERNATIVE => n.match_.ifname;
        "Match.Property": config_parse_match_property => n.match_.property;
        "Match.Host": |c, n| condition(c, n, ConditionType::Host);
        "Match.Virtualization": |c, n| condition(c, n, ConditionType::Virtualization);
        "Match.KernelCommandLine": |c, n| condition(c, n, ConditionType::KernelCommandLine);
        "Match.KernelVersion": |c, n| condition(c, n, ConditionType::Version);
        "Match.Version": |c, n| condition(c, n, ConditionType::Version);
        "Match.Credential": |c, n| condition(c, n, ConditionType::Credential);
        "Match.Architecture": |c, n| condition(c, n, ConditionType::Architecture);
        "Match.Firmware": |c, n| condition(c, n, ConditionType::Firmware);
        "Match.MachineTag": |c, n| condition(c, n, ConditionType::MachineTag);
        "Link.MACAddress": config_parse_hw_addr => n.hw_addr;
        "Link.MTUBytes": config_parse_mtu, AF_UNSPEC => n.mtu;
        "Link.Group": config_parse_link_group => n.group;
        "Link.ARP": config_parse_tristate => n.arp;
        "Link.Multicast": config_parse_tristate => n.multicast;
        "Link.AllMulticast": config_parse_tristate => n.allmulticast;
        "Link.Promiscuous": config_parse_tristate => n.promiscuous;
        "Link.Unmanaged": config_parse_bool => n.unmanaged;
        "Link.ActivationPolicy": config_parse_activation_policy => n.activation_policy;
        "Link.RequiredForOnline": config_parse_required_for_online;
        "Link.RequiredFamilyForOnline": config_parse_required_family_for_online => n.required_family_for_online;
        "Network.Description": config_parse_string => n.description;
        "Network.KeepMaster": config_parse_bool => n.keep_master;
        "Network.BatmanAdvanced": config_parse_ifname => n.batadv_name;
        "Network.Bond": config_parse_ifname => n.bond_name;
        "Network.Bridge": config_parse_ifname => n.bridge_name;
        "Network.VRF": config_parse_ifname => n.vrf_name;
        "Network.IPoIB": |c, n| stacked_netdev(c, n, NetDevKind::Ipoib);
        "Network.IPVLAN": |c, n| stacked_netdev(c, n, NetDevKind::Ipvlan);
        "Network.IPVTAP": |c, n| stacked_netdev(c, n, NetDevKind::Ipvtap);
        "Network.L2TP": config_parse_warn_compat, LEGACY;
        "Network.MACsec": |c, n| stacked_netdev(c, n, NetDevKind::Macsec);
        "Network.MACVLAN": |c, n| stacked_netdev(c, n, NetDevKind::Macvlan);
        "Network.MACVTAP": |c, n| stacked_netdev(c, n, NetDevKind::Macvtap);
        "Network.Tunnel": |c, n| config_parse_stacked_netdev(c, &mut n.stacked_netdev_names, None);
        "Network.VLAN": |c, n| stacked_netdev(c, n, NetDevKind::Vlan);
        "Network.VXLAN": |c, n| stacked_netdev(c, n, NetDevKind::Vxlan);
        "Network.Xfrm": |c, n| stacked_netdev(c, n, NetDevKind::Xfrm);
        "Network.DHCP": config_parse_dhcp => n.dhcp;
        "Network.DHCPRelay": config_parse_dhcp_relay_interface_mode => n.dhcp_relay_interface_mode;
        "Network.DHCPServer": config_parse_bool => n.dhcp_server;
        "Network.LinkLocalAddressing": config_parse_link_local => n.link_local;
        "Network.IPv6LinkLocalAddressGenerationMode":
            config_parse_ipv6_link_local_address_gen_mode => n.ipv6ll_address_gen_mode;
        "Network.IPv6StableSecretAddress": config_parse_stable_secret => n.ipv6ll_stable_secret;
        "Network.IPv4LLStartAddress": config_parse_ipv4ll_address => n.ipv4ll_start_address;
        "Network.IPv4LLRoute": config_parse_bool => n.ipv4ll_route;
        "Network.DefaultRouteOnDevice": config_parse_bool => n.default_route_on_device;
        "Network.Gateway": networkd_route::config_parse_network_gateway;
        "Network.LLDP": config_parse_lldp_mode => n.lldp_mode;
        "Network.EmitLLDP": config_parse_lldp_multicast_mode => n.lldp_multicast_mode;
        "Network.Domains": config_parse_domains => n.dns_settings;
        "Network.UseDomains": config_parse_use_domains => n.use_domains;
        "Network.DNS": config_parse_dns => n.dns_settings.dns;
        "Network.DNSDefaultRoute": config_parse_tristate => n.dns_settings.dns_default_route;
        "Network.LLMNR": config_parse_resolve_support => n.dns_settings.llmnr;
        "Network.MulticastDNS": config_parse_resolve_support => n.dns_settings.mdns;
        "Network.DNSOverTLS": config_parse_dns_over_tls_mode => n.dns_settings.dns_over_tls_mode;
        "Network.DNSSEC": config_parse_dnssec_mode => n.dns_settings.dnssec_mode;
        "Network.DNSSECNegativeTrustAnchors":
            config_parse_dnssec_negative_trust_anchors => n.dns_settings.dnssec_negative_trust_anchors;
        "Network.NTP": config_parse_ntp => n.ntp;
        "Network.IPForward": config_parse_ip_forward_deprecated;
        "Network.IPv4Forwarding": config_parse_tristate => n.ip_forwarding[0];
        "Network.IPv6Forwarding": config_parse_tristate => n.ip_forwarding[1];
        "Network.IPMasquerade": config_parse_ip_masquerade => n.ip_masquerade;
        "Network.IPv6PrivacyExtensions": config_parse_ipv6_privacy_extensions => n.ipv6_privacy_extensions;
        "Network.IPv6AcceptRA": config_parse_tristate => n.ndisc;
        "Network.IPv6AcceptRouterAdvertisements": config_parse_tristate => n.ndisc;
        "Network.IPv6DuplicateAddressDetection": config_parse_dad_transmits => n.ipv6_dad_transmits;
        "Network.IPv4DuplicateAddressDetectionTimeoutSec": config_parse_sec => n.ipv4_dad_timeout_usec;
        "Network.IPv6HopLimit": config_parse_uint8 => n.ipv6_hop_limit;
        "Network.IPv6RetransmissionTimeSec": config_parse_sec => n.ipv6_retransmission_time;
        "Network.IPv6ProxyNDP": config_parse_tristate => n.ipv6_proxy_ndp;
        "Network.IPv6MTUBytes": config_parse_mtu, AF_INET6 => n.ipv6_mtu;
        "Network.IPv4AcceptLocal": config_parse_tristate => n.ipv4_accept_local;
        "Network.IPv4RouteLocalnet": config_parse_tristate => n.ipv4_route_localnet;
        "Network.IPv4SrcValidMark": config_parse_tristate => n.ipv4_src_valid_mark;
        "Network.ActiveSlave": config_parse_bool => n.active_slave;
        "Network.PrimarySlave": config_parse_bool => n.primary_slave;
        "Network.IPv4ProxyARP": config_parse_tristate => n.proxy_arp;
        "Network.IPv4ProxyARPPrivateVLAN": config_parse_tristate => n.proxy_arp_pvlan;
        "Network.ProxyARP": config_parse_tristate => n.proxy_arp;
        "Network.IPv6ProxyNDPAddress": config_parse_neighbor_proxy_address => n.neighbor_proxy_addresses;
        "Network.ProxyNeighbor": config_parse_neighbor_proxy_address => n.neighbor_proxy_addresses;
        "Network.IPv4ReversePathFilter": config_parse_ip_reverse_path_filter => n.ipv4_rp_filter;
        "Network.MulticastIGMPVersion": config_parse_ipv4_force_igmp_version => n.ipv4_force_igmp_version;
        "Network.MPLSRouting": config_parse_tristate => n.mpls_input;
        "Network.BindCarrier": config_parse_strv => n.bind_carrier;
        "Network.ConfigureWithoutCarrier": config_parse_bool => n.configure_without_carrier;
        "Network.IgnoreCarrierLoss": config_parse_ignore_carrier_loss;
        "Network.KeepConfiguration": config_parse_keep_configuration => n.keep_configuration_setting;
        "Network.IPv6SendRA": config_parse_router_prefix_delegation => n.router_prefix_delegation;
        "Network.IPv6PrefixDelegation": config_parse_router_prefix_delegation => n.router_prefix_delegation;
        "Network.DHCPPrefixDelegation": config_parse_tristate => n.dhcp_pd;
        "Network.DHCPv6PrefixDelegation": config_parse_tristate => n.dhcp_pd;
        "Network.IPv4LL": config_parse_ipv4ll => n.link_local;
        "Network.IPv6Token": config_parse_address_generation_type => n.ndisc_tokens;
        "Bridge.Cost": config_parse_uint32 => n.cost;
        "Bridge.UseBPDU": config_parse_tristate => n.use_bpdu;
        "Bridge.HairPin": config_parse_tristate => n.hairpin;
        "Bridge.Isolated": config_parse_tristate => n.isolated;
        "Bridge.FastLeave": config_parse_tristate => n.fast_leave;
        "Bridge.AllowPortToBeRoot": config_parse_tristate => n.allow_port_to_be_root;
        "Bridge.UnicastFlood": config_parse_tristate => n.unicast_flood;
        "Bridge.MulticastFlood": config_parse_tristate => n.multicast_flood;
        "Bridge.MulticastToUnicast": config_parse_tristate => n.multicast_to_unicast;
        "Bridge.NeighborSuppression": config_parse_tristate => n.neighbor_suppression;
        "Bridge.Learning": config_parse_tristate => n.learning;
        "Bridge.ProxyARP": config_parse_tristate => n.bridge_proxy_arp;
        "Bridge.ProxyARPWiFi": config_parse_tristate => n.bridge_proxy_arp_wifi;
        "Bridge.Priority": config_parse_bridge_port_priority => n.priority;
        "Bridge.MulticastRouter": config_parse_multicast_router => n.multicast_router;
        "Bridge.Locked": config_parse_tristate => n.bridge_locked;
        "Bridge.MACAuthenticationBypass": config_parse_tristate => n.bridge_mac_authentication_bypass;
        "Bridge.VLANTunnel": config_parse_tristate => n.bridge_vlan_tunnel;
        "LLDP.MUDURL": config_parse_mud_url => n.lldp_mudurl;
        "IPoIB.Mode": config_parse_ipoib_mode => n.ipoib_mode;
        "IPoIB.IgnoreUserspaceMulticastGroups": config_parse_tristate => n.ipoib_umcast;
    }
}

fn condition(c: &ParseContext<'_>, n: &mut Network, condition_type: ConditionType) -> Result<bool> {
    config_parse_net_condition(c, &mut n.conditions, condition_type)
}

fn stacked_netdev(c: &ParseContext<'_>, n: &mut Network, kind: NetDevKind) -> Result<bool> {
    config_parse_stacked_netdev(c, &mut n.stacked_netdev_names, Some(kind))
}

fn config_parse_link_local(c: &ParseContext<'_>, data: &mut Option<AddressFamily>) -> Result<bool> {
    let mut family = data.unwrap_or_default();
    let done = config_parse_link_local_address_family(c, &mut family)?;
    if done {
        *data = Some(family);
    }
    Ok(done)
}

/// What is negative is the same as nothing.
fn config_parse_dad_transmits(c: &ParseContext<'_>, data: &mut Option<i32>) -> Result<bool> {
    let mut n = data.unwrap_or(-1);
    let done = config_parse_int(c, &mut n)?;
    *data = Some(n).filter(|n| *n >= 0);
    Ok(done)
}

fn config_parse_stable_secret(c: &ParseContext<'_>, secret: &mut Ipv6Addr) -> Result<bool> {
    let mut address = None;
    let done = config_parse_in_addr_non_null(
        &ParseContext {
            ltype: AF_INET6,
            ..*c
        },
        &mut address,
    )?;
    if done {
        *secret = if let Some(IpAddr::V6(a)) = address {
            a
        } else {
            Ipv6Addr::UNSPECIFIED
        };
    }
    Ok(done)
}

pub fn network_network_gperf_lookup(key: &str) -> Option<ConfigItem<Network>> {
    let tables = [
        own_items,
        networkd_address::network_items,
        networkd_neighbor::network_items,
        networkd_address_label::network_items,
        networkd_routing_policy_rule::network_items,
        networkd_route::network_items,
        networkd_nexthop::network_items,
        networkd_dhcp4::network_items,
        networkd_dhcp6::network_items,
        networkd_dhcp_prefix_delegation::network_items,
        networkd_dhcp_server::network_items,
        networkd_dhcp_server_static_lease::network_items,
        networkd_dhcp_relay::network_items,
        networkd_ndisc::network_items,
        networkd_radv::network_items,
        networkd_bridge_fdb::network_items,
        networkd_bridge_mdb::network_items,
        networkd_bridge_vlan::network_items,
        networkd_can::network_items,
        networkd_sriov::network_items,
        networkd_wwan::network_items,
        tc::network_items,
    ];
    tables.iter().find_map(|table| table(key))
}
