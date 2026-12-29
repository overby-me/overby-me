//! The .network files.

use std::collections::HashMap;

use bitflags::bitflags;
use libsystemd_network::network_util::{
    link_required_address_family_from_string, network_dirs, parse_operational_state_range,
};
use libsystemd_network::sd_dhcp_lease::DhcpLeaseServerType;
use libsystemd_network::sd_lldp_tx::LldpMulticastMode;
use libsystemd_network::sd_radv::{
    RADV_DEFAULT_ROUTER_LIFETIME_USEC, RADV_DEFAULT_VALID_LIFETIME_USEC,
};
use libsystemd_network::tlv_util::TlvFlags;
use sd_basic::condition::{Condition, condition_test_list_net, condition_type_to_string};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_parser::{
    ConfigParseFlags, StatsByPath, config_item_perf_lookup, config_parse_enum,
    config_parse_many_full, stats_by_path_equal,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::SyntaxLocation;
use sd_basic::parse_util::{parse_boolean, safe_atoi};
use sd_basic::path_util::path_extract_filename;
use sd_basic::socket_util::ifname_valid;
use sd_basic::stat_util::null_or_empty_path;
use sd_basic::string_table;
use sd_basic::time::parse_sec;
use sd_basic::{conf_log_errno_field, log_warning_errno_field};
use sd_net_shared::net_condition::{NetMatch, net_match_is_empty};
use sd_net_shared::netif_sriov::{SrIov, sr_iov_drop_invalid_sections};
use sd_netlink::linux::{RT_TABLE_MAIN, RTN_UNREACHABLE};

use crate::forward::*;
use crate::netdev::bridge::MulticastRouter;
use crate::netdev::ipoib::IpoibMode;
use crate::netdev::macvlan::MacVlanMode;
use crate::netdev::{NetDev, netdev_get};
use crate::networkd_address::{Address, network_drop_invalid_addresses};
use crate::networkd_address_generation::Ipv6Token;
use crate::networkd_address_label::{AddressLabel, network_drop_invalid_address_labels};
use crate::networkd_bridge_fdb::{BridgeFdb, network_drop_invalid_bridge_fdb_entries};
use crate::networkd_bridge_mdb::{
    BridgeMdb, BridgeMdbGroup, network_drop_invalid_bridge_mdb_entries,
};
use crate::networkd_bridge_vlan::{
    BRIDGE_VLAN_BITMAP_LEN, BRIDGE_VLAN_KEEP_PVID, BridgeVlanBitmap, network_adjust_bridge_vlan,
};
use crate::networkd_dhcp_common::{
    DHCP_ROUTE_METRIC, DHCP6PD_ROUTE_METRIC, Duid, IPV6RA_ROUTE_METRIC_HIGH,
    IPV6RA_ROUTE_METRIC_LOW, IPV6RA_ROUTE_METRIC_MEDIUM, UPLINK_INDEX_AUTO, network_adjust_dhcp,
};
use crate::networkd_dhcp_relay::DhcpRelayInterfaceMode;
use crate::networkd_dhcp_server::DhcpServerPersistLeases;
use crate::networkd_dhcp_server_static_lease::{
    DhcpStaticLease, network_drop_invalid_static_leases,
};
use crate::networkd_dhcp4::DhcpClientIdentifier;
use crate::networkd_dhcp6::Dhcp6ClientStartMode;
use crate::networkd_dns::{NetworkDnsSettings, UseDomains};
use crate::networkd_ipv6ll::Ipv6LinkLocalAddressGenMode;
use crate::networkd_lldp_rx::LldpMode;
use crate::networkd_ndisc::{Ipv6AcceptRaStartDhcp6Client, network_adjust_ndisc};
use crate::networkd_neighbor::{Neighbor, network_drop_invalid_neighbors};
use crate::networkd_neighbor_proxy::network_adjust_neighbor_proxy;
use crate::networkd_network_gperf::network_network_gperf_lookup;
use crate::networkd_nexthop::{NextHop, manager_build_nexthop_ids, network_drop_invalid_nexthops};
use crate::networkd_radv::{
    Prefix, Prefix64, RadvPrefixDelegation, RoutePrefix, network_adjust_radv,
};
use crate::networkd_route::{
    Route, network_add_default_route_on_device, network_add_ipv4ll_route,
    network_drop_invalid_routes,
};
use crate::networkd_routing_policy_rule::{
    RoutingPolicyRule, network_drop_invalid_routing_policy_rules,
};
use crate::networkd_sysctl::{IpReversePathFilter, Ipv4ForceIgmpVersion, Ipv6PrivacyExtensions};
use crate::prelude::*;
use crate::tc::qdisc::{QDisc, network_drop_invalid_qdisc};
use crate::tc::tclass::{TClass, network_drop_invalid_tclass};

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct KeepConfiguration: u32 {
        const NO = 0;
        const DYNAMIC_ON_START = 1 << 0;
        const DYNAMIC_ON_STOP = 1 << 1;
        const DYNAMIC = Self::DYNAMIC_ON_START.bits() | Self::DYNAMIC_ON_STOP.bits();
        const STATIC = 1 << 2;
        const YES = Self::DYNAMIC.bits() | Self::STATIC.bits();
    }
}

/// What Priority= in [Bridge] is as long as it is not set, more than the kernel accepts.
pub const LINK_BRIDGE_PORT_PRIORITY_INVALID: u16 = 128;

string_table! {
    pub enum ActivationPolicy {
        Up = "up",
        AlwaysUp = "always-up",
        Manual = "manual",
        AlwaysDown = "always-down",
        Down = "down",
        Bound = "bound",
    }
}

#[derive(Clone, Default)]
pub struct NetworkDhcpServerEmitAddress {
    pub emit: bool,
    pub addresses: Vec<Ipv4Addr>,
}

/// A .network file. It does not change after it was loaded.
///
/// `None` in place of C's -1 or invalid value of a setting that can be left out (`tristate`), and in place of a null address.
pub struct Network {
    pub name: String,
    pub filename: String,
    pub dropins: Vec<String>,
    pub stats_by_path: StatsByPath,
    pub description: Option<String>,
    /// A copy of the manager's, for parsers, which do not have the manager.
    pub route_table_numbers_by_name: HashMap<String, u32>,

    // [Match]
    pub match_: NetMatch,
    pub conditions: Vec<Condition>,

    pub keep_master: bool,
    pub batadv: Option<Rc<NetDev>>,
    pub bridge: Option<Rc<NetDev>>,
    pub bond: Option<Rc<NetDev>>,
    pub vrf: Option<Rc<NetDev>>,
    pub xfrm: Option<Rc<NetDev>>,
    /// By name.
    pub stacked_netdevs: IndexMap<String, Rc<NetDev>>,
    pub batadv_name: Option<String>,
    pub bridge_name: Option<String>,
    pub bond_name: Option<String>,
    pub vrf_name: Option<String>,
    /// With the kind the setting is about, `None` for Tunnel=.
    pub stacked_netdev_names: IndexMap<String, Option<NetDevKind>>,

    // [Link]
    pub hw_addr: Option<HwAddrData>,
    pub mtu: u32,
    pub group: Option<u32>,
    pub arp: Option<bool>,
    pub multicast: Option<bool>,
    pub allmulticast: Option<bool>,
    pub promiscuous: Option<bool>,
    pub unmanaged: bool,
    pub required_for_online: Option<bool>,
    pub required_operstate_for_online: Option<LinkOperationalStateRange>,
    pub required_family_for_online: Option<AddressFamily>,
    pub activation_policy: Option<ActivationPolicy>,

    pub configure_without_carrier: bool,
    pub ignore_carrier_loss_set: bool,
    pub ignore_carrier_loss_usec: Usec,
    pub keep_configuration: KeepConfiguration,
    /// Only while the file is parsed.
    pub keep_configuration_setting: Option<KeepConfiguration>,
    pub bind_carrier: Vec<String>,
    pub default_route_on_device: bool,
    pub ip_masquerade: AddressFamily,
    pub ipv4_dad_timeout_usec: Usec,

    pub use_domains: Option<UseDomains>,
    /// For compatibility, only applied to DHCPv4 and DHCPv6. The same goes for the next two.
    pub compat_dhcp_use_domains: Option<UseDomains>,
    pub compat_dhcp_use_dns: Option<bool>,
    pub compat_dhcp_use_ntp: Option<bool>,

    // [DHCPv4]
    pub dhcp: AddressFamily,
    pub dhcp_request_address: Option<IpAddr>,
    pub dhcp_use_bootp: bool,
    pub dhcp_client_identifier: Option<DhcpClientIdentifier>,
    pub dhcp_duid: Duid,
    pub dhcp_iaid: u32,
    pub dhcp_iaid_set: bool,
    pub dhcp_vendor_class_identifier: Option<String>,
    pub dhcp_mudurl: Option<String>,
    pub dhcp_user_class: Vec<Vec<u8>>,
    pub dhcp_hostname: Option<String>,
    pub dhcp_label: Option<String>,
    pub dhcp_max_attempts: u64,
    pub dhcp_route_metric: u32,
    pub dhcp_route_metric_set: bool,
    pub dhcp_route_table: u32,
    pub dhcp_route_table_set: bool,
    pub dhcp_fallback_lease_lifetime_usec: Usec,
    pub dhcp_route_mtu: u32,
    pub dhcp_client_port: u16,
    pub dhcp_port: u16,
    pub dhcp_critical: Option<bool>,
    pub dhcp_ip_service_type: Option<i32>,
    pub dhcp_socket_priority: Option<i32>,
    pub dhcp_anonymize: bool,
    pub dhcp_send_hostname: bool,
    pub dhcp_send_hostname_set: bool,
    pub dhcp_broadcast: Option<bool>,
    pub dhcp_ipv6_only_mode: Option<bool>,
    pub dhcp_use_rapid_commit: Option<bool>,
    pub dhcp_use_dns: Option<bool>,
    pub dhcp_use_dnr: Option<bool>,
    pub dhcp_routes_to_dns: bool,
    pub dhcp_use_ntp: Option<bool>,
    pub dhcp_routes_to_ntp: bool,
    pub dhcp_use_sip: bool,
    pub dhcp_use_captive_portal: bool,
    pub dhcp_use_mtu: bool,
    pub dhcp_use_routes: bool,
    pub dhcp_use_gateway: Option<bool>,
    pub dhcp_quickack: bool,
    pub dhcp_initial_congestion_window: u32,
    pub dhcp_advertised_receive_window: u32,
    pub dhcp_use_timezone: bool,
    pub dhcp_use_hostname: bool,
    pub dhcp_use_6rd: bool,
    pub dhcp_6rd_prefix_route_type: u8,
    pub dhcp_send_release: bool,
    pub dhcp_send_decline: bool,
    pub dhcp_use_domains: Option<UseDomains>,
    pub dhcp_deny_listed_ip: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub dhcp_allow_listed_ip: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub dhcp_request_options: IndexSet<u32>,
    pub dhcp_extra_options: Tlv,
    pub dhcp_vendor_options: Tlv,
    pub dhcp_netlabel: Option<String>,
    pub dhcp_nft_set_context: NftSetContext,

    // [DHCPv6]
    pub dhcp6_use_address: bool,
    pub dhcp6_use_pd_prefix: bool,
    pub dhcp6_send_hostname: bool,
    pub dhcp6_send_hostname_set: bool,
    pub dhcp6_use_dns: Option<bool>,
    pub dhcp6_use_dnr: Option<bool>,
    pub dhcp6_use_hostname: bool,
    pub dhcp6_use_ntp: Option<bool>,
    pub dhcp6_use_sip: bool,
    pub dhcp6_use_captive_portal: bool,
    pub dhcp6_use_rapid_commit: bool,
    pub dhcp6_use_domains: Option<UseDomains>,
    pub dhcp6_iaid: u32,
    pub dhcp6_iaid_set: bool,
    pub dhcp6_iaid_set_explicitly: bool,
    pub dhcp6_duid: Duid,
    pub dhcp6_pd_prefix_length: u8,
    pub dhcp6_pd_prefix_hint: Ipv6Addr,
    pub dhcp6_pd_prefix_route_type: u8,
    pub dhcp6_hostname: Option<String>,
    pub dhcp6_mudurl: Option<String>,
    pub dhcp6_user_class: Vec<String>,
    pub dhcp6_vendor_class: Vec<String>,
    pub dhcp6_client_start_mode: Option<Dhcp6ClientStartMode>,
    pub dhcp6_client_send_options: IndexMap<u32, Dhcp6Option>,
    pub dhcp6_client_send_vendor_options: IndexMap<u32, Dhcp6Option>,
    pub dhcp6_request_options: IndexSet<u32>,
    pub dhcp6_netlabel: Option<String>,
    pub dhcp6_send_release: bool,
    pub dhcp6_nft_set_context: NftSetContext,
    pub dhcp6_route_table: u32,
    pub dhcp6_route_table_set: bool,

    // [DHCPRelay]
    pub dhcp_relay_interface_mode: Option<DhcpRelayInterfaceMode>,
    pub dhcp_relay_agent_address: Option<Rc<Address>>,
    /// For the deprecated RelayTarget= of [DHCPServer].
    pub dhcp_relay_target_address: Option<IpAddr>,
    pub dhcp_relay_agent_address_in_addr: Option<IpAddr>,
    pub dhcp_relay_gateway_address: Option<IpAddr>,
    /// For the deprecated RelayAgentRemoteId= of [DHCPServer].
    pub dhcp_relay_remote_id: Vec<u8>,
    pub dhcp_relay_circuit_id: Vec<u8>,
    pub dhcp_relay_vss: Vec<u8>,
    pub dhcp_relay_extra_options: Tlv,
    pub dhcp_relay_interface_priority: i32,

    // [DHCPServer]
    pub dhcp_server: bool,
    pub dhcp_server_address_prefixlen: u8,
    pub dhcp_server_address_in_addr: Ipv4Addr,
    pub dhcp_server_address: Option<Rc<Address>>,
    /// An index, or one of the `UPLINK_INDEX_*`.
    pub dhcp_server_uplink_index: i32,
    pub dhcp_server_uplink_name: Option<String>,
    /// By [`DhcpLeaseServerType`].
    pub dhcp_server_emit: [NetworkDhcpServerEmitAddress; DhcpLeaseServerType::COUNT],
    pub dhcp_server_emit_router: bool,
    pub dhcp_server_router: Option<IpAddr>,
    pub dhcp_server_emit_timezone: bool,
    pub dhcp_server_timezone: Option<String>,
    pub dhcp_server_emit_domain: bool,
    pub dhcp_server_domain: Option<String>,
    pub dhcp_server_default_lease_time_usec: Usec,
    pub dhcp_server_max_lease_time_usec: Usec,
    pub dhcp_server_pool_offset: u32,
    pub dhcp_server_pool_size: u32,
    pub dhcp_server_extra_options: Tlv,
    pub dhcp_server_vendor_options: Tlv,
    pub dhcp_server_boot_server_address: Option<IpAddr>,
    pub dhcp_server_boot_server_name: Option<String>,
    pub dhcp_server_boot_filename: Option<String>,
    pub dhcp_server_ipv6_only_preferred_usec: Usec,
    pub dhcp_server_rapid_commit: bool,
    pub dhcp_server_persist_leases: Option<DhcpServerPersistLeases>,
    pub dhcp_server_local_lease_domain: Option<String>,

    // Link-local addresses.
    pub link_local: Option<AddressFamily>,
    pub ipv6ll_address_gen_mode: Option<Ipv6LinkLocalAddressGenMode>,
    pub ipv6ll_stable_secret: Ipv6Addr,
    pub ipv4ll_start_address: Option<IpAddr>,
    pub ipv4ll_route: bool,

    // [IPv6SendRA]
    pub router_prefix_delegation: RadvPrefixDelegation,
    pub router_lifetime_usec: Usec,
    pub router_preference: u8,
    pub router_reachable_usec: Usec,
    pub router_retransmit_usec: Usec,
    pub router_hop_limit: u8,
    pub router_managed: bool,
    pub router_other_information: bool,
    pub router_emit_dns: bool,
    pub router_emit_domains: bool,
    pub router_dns_lifetime_usec: Usec,
    pub router_dns: Vec<Ipv6Addr>,
    pub router_search_domains: IndexSet<String>,
    pub router_uplink_index: i32,
    pub router_uplink_name: Option<String>,
    pub router_home_agent_information: bool,
    pub router_home_agent_preference: u16,
    pub home_agent_lifetime_usec: Usec,

    // [DHCPPrefixDelegation]
    pub dhcp_pd: Option<bool>,
    pub dhcp_pd_announce: bool,
    pub dhcp_pd_assign: bool,
    pub dhcp_pd_manage_temporary_address: bool,
    pub dhcp_pd_subnet_id: Option<u64>,
    pub dhcp_pd_route_metric: u32,
    pub dhcp_pd_tokens: IndexSet<Rc<Ipv6Token>>,
    pub dhcp_pd_uplink_index: i32,
    pub dhcp_pd_uplink_name: Option<String>,
    pub dhcp_pd_netlabel: Option<String>,
    pub dhcp_pd_nft_set_context: NftSetContext,

    // [Bridge]
    pub use_bpdu: Option<bool>,
    pub hairpin: Option<bool>,
    pub isolated: Option<bool>,
    pub fast_leave: Option<bool>,
    pub allow_port_to_be_root: Option<bool>,
    pub unicast_flood: Option<bool>,
    pub multicast_flood: Option<bool>,
    pub multicast_to_unicast: Option<bool>,
    pub neighbor_suppression: Option<bool>,
    pub learning: Option<bool>,
    pub bridge_proxy_arp: Option<bool>,
    pub bridge_proxy_arp_wifi: Option<bool>,
    pub cost: u32,
    pub priority: u16,
    pub multicast_router: Option<MulticastRouter>,
    pub bridge_locked: Option<bool>,
    pub bridge_mac_authentication_bypass: Option<bool>,
    pub bridge_vlan_tunnel: Option<bool>,

    // [BridgeVLAN]
    pub bridge_vlan_pvid: u16,
    pub bridge_vlan_bitmap: BridgeVlanBitmap,
    pub bridge_vlan_untagged_bitmap: BridgeVlanBitmap,

    // [CAN]
    pub can_bitrate: u32,
    pub can_sample_point: u32,
    pub can_time_quanta_ns: u64,
    pub can_propagation_segment: u32,
    pub can_phase_buffer_segment_1: u32,
    pub can_phase_buffer_segment_2: u32,
    pub can_sync_jump_width: u32,
    pub can_data_bitrate: u32,
    pub can_data_sample_point: u32,
    pub can_data_time_quanta_ns: u64,
    pub can_data_propagation_segment: u32,
    pub can_data_phase_buffer_segment_1: u32,
    pub can_data_phase_buffer_segment_2: u32,
    pub can_data_sync_jump_width: u32,
    pub can_restart_us: Usec,
    pub can_control_mode_mask: u32,
    pub can_control_mode_flags: u32,
    pub can_termination: u16,
    pub can_termination_set: bool,

    // [IPoIB]
    pub ipoib_mode: Option<IpoibMode>,
    pub ipoib_umcast: Option<bool>,

    // sysctls
    /// IPv4 and IPv6.
    pub ip_forwarding: [Option<bool>; 2],
    pub ipv4_accept_local: Option<bool>,
    pub ipv4_route_localnet: Option<bool>,
    pub ipv4_src_valid_mark: Option<bool>,
    pub ipv6_dad_transmits: Option<i32>,
    pub ipv6_hop_limit: u8,
    pub ipv6_retransmission_time: Usec,
    pub proxy_arp: Option<bool>,
    pub proxy_arp_pvlan: Option<bool>,
    pub ipv6_mtu: u32,
    pub ipv6_privacy_extensions: Option<Ipv6PrivacyExtensions>,
    pub ipv4_rp_filter: Option<IpReversePathFilter>,
    pub ipv4_force_igmp_version: Option<Ipv4ForceIgmpVersion>,
    pub ipv6_proxy_ndp: Option<bool>,
    pub neighbor_proxy_addresses: IndexSet<IpAddr>,
    pub mpls_input: Option<bool>,

    // [IPv6AcceptRA]
    pub ndisc: Option<bool>,
    pub ndisc_use_dnr: Option<bool>,
    pub ndisc_use_redirect: bool,
    pub ndisc_use_dns: Option<bool>,
    pub ndisc_use_gateway: bool,
    pub ndisc_use_route_prefix: bool,
    pub ndisc_use_autonomous_prefix: bool,
    pub ndisc_use_onlink_prefix: bool,
    pub ndisc_use_mtu: bool,
    pub ndisc_use_hop_limit: bool,
    pub ndisc_use_reachable_time: bool,
    pub ndisc_use_retransmission_time: bool,
    pub ndisc_quickack: bool,
    pub ndisc_use_captive_portal: bool,
    pub ndisc_use_pref64: bool,
    pub active_slave: bool,
    pub primary_slave: bool,
    pub ndisc_use_domains: Option<UseDomains>,
    pub ndisc_start_dhcp6_client: Ipv6AcceptRaStartDhcp6Client,
    pub ndisc_route_table: u32,
    pub ndisc_route_table_set: bool,
    pub ndisc_route_metric_high: u32,
    pub ndisc_route_metric_medium: u32,
    pub ndisc_route_metric_low: u32,
    pub ndisc_route_metric_set: bool,
    pub ndisc_deny_listed_router: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub ndisc_allow_listed_router: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub ndisc_deny_listed_prefix: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub ndisc_allow_listed_prefix: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub ndisc_deny_listed_route_prefix: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub ndisc_allow_listed_route_prefix: IndexSet<sd_basic::in_addr_util::InAddrPrefix>,
    pub ndisc_tokens: IndexSet<Rc<Ipv6Token>>,
    pub ndisc_netlabel: Option<String>,
    pub ndisc_nft_set_context: NftSetContext,

    // LLDP
    pub lldp_mode: LldpMode,
    pub lldp_multicast_mode: Option<LldpMulticastMode>,
    pub lldp_mudurl: Option<String>,

    // Sections that a file can have several of. While the file is parsed, `Rc::get_mut()` works on each of them.
    pub addresses_by_section: IndexMap<ConfigSection, Rc<Address>>,
    pub routes_by_section: IndexMap<ConfigSection, Rc<Route>>,
    pub nexthops_by_section: IndexMap<ConfigSection, Rc<NextHop>>,
    pub bridge_fdb_entries_by_section: IndexMap<ConfigSection, Rc<BridgeFdb>>,
    pub bridge_mdb_entries_by_section: IndexMap<ConfigSection, Rc<BridgeMdb>>,
    pub neighbors_by_section: IndexMap<ConfigSection, Rc<Neighbor>>,
    pub address_labels_by_section: IndexMap<ConfigSection, Rc<AddressLabel>>,
    pub prefixes_by_section: IndexMap<ConfigSection, Prefix>,
    pub route_prefixes_by_section: IndexMap<ConfigSection, RoutePrefix>,
    pub pref64_prefixes_by_section: IndexMap<ConfigSection, Prefix64>,
    pub rules_by_section: IndexMap<ConfigSection, Rc<RoutingPolicyRule>>,
    pub dhcp_static_leases_by_section: IndexMap<ConfigSection, DhcpStaticLease>,
    pub qdiscs_by_section: IndexMap<ConfigSection, Rc<QDisc>>,
    pub tclasses_by_section: IndexMap<ConfigSection, Rc<TClass>>,
    pub sr_iov_by_section: IndexMap<ConfigSection, SrIov>,

    pub dns_settings: NetworkDnsSettings,
    pub ntp: Vec<String>,

    // [MobileNetwork]
    pub mm_apn: Option<String>,
    pub mm_allow_roaming: bool,
    pub mm_allowed_auth: u32,
    pub mm_ip_family: u32,
    pub mm_operator_id: Option<String>,
    pub mm_user: Option<String>,
    pub mm_password: Option<String>,
    pub mm_pin: Option<String>,
    pub mm_use_gateway: Option<bool>,
    pub mm_route_metric: u32,
    pub mm_route_metric_set: bool,
}

/// With the initial values of the settings.
#[expect(
    clippy::too_many_lines,
    reason = "a list of all settings with their initial values"
)]
pub fn network_new(m: &Manager, filename: &str, name: &str) -> Network {
    Network {
        name: name.into(),
        filename: filename.into(),
        dropins: Vec::new(),
        stats_by_path: StatsByPath::new(),
        description: None,
        route_table_numbers_by_name: m.route_table_numbers_by_name.clone(),

        match_: NetMatch::default(),
        conditions: Vec::new(),

        keep_master: false,
        batadv: None,
        bridge: None,
        bond: None,
        vrf: None,
        xfrm: None,
        stacked_netdevs: IndexMap::new(),
        batadv_name: None,
        bridge_name: None,
        bond_name: None,
        vrf_name: None,
        stacked_netdev_names: IndexMap::new(),

        hw_addr: None,
        mtu: 0,
        group: None,
        arp: None,
        multicast: None,
        allmulticast: None,
        promiscuous: None,
        unmanaged: false,
        required_for_online: None,
        required_operstate_for_online: None,
        required_family_for_online: Some(AddressFamily::NO),
        activation_policy: None,

        configure_without_carrier: false,
        ignore_carrier_loss_set: false,
        ignore_carrier_loss_usec: 0,
        keep_configuration: KeepConfiguration::NO,
        keep_configuration_setting: None,
        bind_carrier: Vec::new(),
        default_route_on_device: false,
        ip_masquerade: AddressFamily::NO,
        ipv4_dad_timeout_usec: 0,

        use_domains: None,
        compat_dhcp_use_domains: None,
        compat_dhcp_use_dns: None,
        compat_dhcp_use_ntp: None,

        dhcp: AddressFamily::NO,
        dhcp_request_address: None,
        dhcp_use_bootp: false,
        dhcp_client_identifier: None,
        dhcp_duid: Duid::default(),
        dhcp_iaid: 0,
        dhcp_iaid_set: false,
        dhcp_vendor_class_identifier: None,
        dhcp_mudurl: None,
        dhcp_user_class: Vec::new(),
        dhcp_hostname: None,
        dhcp_label: None,
        dhcp_max_attempts: 0,
        dhcp_route_metric: DHCP_ROUTE_METRIC,
        dhcp_route_metric_set: false,
        dhcp_route_table: RT_TABLE_MAIN,
        dhcp_route_table_set: false,
        dhcp_fallback_lease_lifetime_usec: 0,
        dhcp_route_mtu: 0,
        dhcp_client_port: 0,
        dhcp_port: 0,
        dhcp_critical: None,
        dhcp_ip_service_type: None,
        dhcp_socket_priority: None,
        dhcp_anonymize: false,
        dhcp_send_hostname: true,
        dhcp_send_hostname_set: false,
        dhcp_broadcast: None,
        dhcp_ipv6_only_mode: None,
        dhcp_use_rapid_commit: None,
        dhcp_use_dns: None,
        dhcp_use_dnr: None,
        dhcp_routes_to_dns: true,
        dhcp_use_ntp: None,
        dhcp_routes_to_ntp: true,
        dhcp_use_sip: true,
        dhcp_use_captive_portal: true,
        dhcp_use_mtu: false,
        dhcp_use_routes: true,
        dhcp_use_gateway: None,
        dhcp_quickack: false,
        dhcp_initial_congestion_window: 0,
        dhcp_advertised_receive_window: 0,
        dhcp_use_timezone: false,
        dhcp_use_hostname: true,
        dhcp_use_6rd: false,
        dhcp_6rd_prefix_route_type: RTN_UNREACHABLE,
        dhcp_send_release: true,
        dhcp_send_decline: false,
        dhcp_use_domains: None,
        dhcp_deny_listed_ip: IndexSet::new(),
        dhcp_allow_listed_ip: IndexSet::new(),
        dhcp_request_options: IndexSet::new(),
        dhcp_extra_options: Tlv::new(TlvFlags::DHCP4),
        dhcp_vendor_options: Tlv::new(TlvFlags::DHCP4_SUBOPTION),
        dhcp_netlabel: None,
        dhcp_nft_set_context: NftSetContext::new(),

        dhcp6_use_address: true,
        dhcp6_use_pd_prefix: true,
        dhcp6_send_hostname: true,
        dhcp6_send_hostname_set: false,
        dhcp6_use_dns: None,
        dhcp6_use_dnr: None,
        dhcp6_use_hostname: true,
        dhcp6_use_ntp: None,
        dhcp6_use_sip: true,
        dhcp6_use_captive_portal: true,
        dhcp6_use_rapid_commit: true,
        dhcp6_use_domains: None,
        dhcp6_iaid: 0,
        dhcp6_iaid_set: false,
        dhcp6_iaid_set_explicitly: false,
        dhcp6_duid: Duid::default(),
        dhcp6_pd_prefix_length: 0,
        dhcp6_pd_prefix_hint: Ipv6Addr::UNSPECIFIED,
        dhcp6_pd_prefix_route_type: RTN_UNREACHABLE,
        dhcp6_hostname: None,
        dhcp6_mudurl: None,
        dhcp6_user_class: Vec::new(),
        dhcp6_vendor_class: Vec::new(),
        dhcp6_client_start_mode: None,
        dhcp6_client_send_options: IndexMap::new(),
        dhcp6_client_send_vendor_options: IndexMap::new(),
        dhcp6_request_options: IndexSet::new(),
        dhcp6_netlabel: None,
        dhcp6_send_release: true,
        dhcp6_nft_set_context: NftSetContext::new(),
        dhcp6_route_table: RT_TABLE_MAIN,
        dhcp6_route_table_set: false,

        dhcp_relay_interface_mode: None,
        dhcp_relay_agent_address: None,
        dhcp_relay_target_address: None,
        dhcp_relay_agent_address_in_addr: None,
        dhcp_relay_gateway_address: None,
        dhcp_relay_remote_id: Vec::new(),
        dhcp_relay_circuit_id: Vec::new(),
        dhcp_relay_vss: Vec::new(),
        dhcp_relay_extra_options: Tlv::new(TlvFlags::DHCP4_SUBOPTION),
        dhcp_relay_interface_priority: 0,

        dhcp_server: false,
        dhcp_server_address_prefixlen: 0,
        dhcp_server_address_in_addr: Ipv4Addr::UNSPECIFIED,
        dhcp_server_address: None,
        dhcp_server_uplink_index: UPLINK_INDEX_AUTO,
        dhcp_server_uplink_name: None,
        dhcp_server_emit: DhcpLeaseServerType::ALL.map(|t| NetworkDhcpServerEmitAddress {
            emit: matches!(
                t,
                DhcpLeaseServerType::Dns | DhcpLeaseServerType::Ntp | DhcpLeaseServerType::Sip
            ),
            addresses: Vec::new(),
        }),
        dhcp_server_emit_router: true,
        dhcp_server_router: None,
        dhcp_server_emit_timezone: true,
        dhcp_server_timezone: None,
        dhcp_server_emit_domain: false,
        dhcp_server_domain: None,
        dhcp_server_default_lease_time_usec: 0,
        dhcp_server_max_lease_time_usec: 0,
        dhcp_server_pool_offset: 0,
        dhcp_server_pool_size: 0,
        dhcp_server_extra_options: Tlv::new(TlvFlags::DHCP4),
        dhcp_server_vendor_options: Tlv::new(TlvFlags::DHCP4_SUBOPTION),
        dhcp_server_boot_server_address: None,
        dhcp_server_boot_server_name: None,
        dhcp_server_boot_filename: None,
        dhcp_server_ipv6_only_preferred_usec: 0,
        dhcp_server_rapid_commit: true,
        dhcp_server_persist_leases: None,
        dhcp_server_local_lease_domain: None,

        link_local: None,
        ipv6ll_address_gen_mode: None,
        ipv6ll_stable_secret: Ipv6Addr::UNSPECIFIED,
        ipv4ll_start_address: None,
        ipv4ll_route: false,

        router_prefix_delegation: RadvPrefixDelegation::empty(),
        router_lifetime_usec: RADV_DEFAULT_ROUTER_LIFETIME_USEC,
        router_preference: 0,
        router_reachable_usec: 0,
        router_retransmit_usec: 0,
        router_hop_limit: 0,
        router_managed: false,
        router_other_information: false,
        router_emit_dns: true,
        router_emit_domains: true,
        router_dns_lifetime_usec: RADV_DEFAULT_VALID_LIFETIME_USEC,
        router_dns: Vec::new(),
        router_search_domains: IndexSet::new(),
        router_uplink_index: UPLINK_INDEX_AUTO,
        router_uplink_name: None,
        router_home_agent_information: false,
        router_home_agent_preference: 0,
        home_agent_lifetime_usec: 0,

        dhcp_pd: None,
        dhcp_pd_announce: true,
        dhcp_pd_assign: true,
        dhcp_pd_manage_temporary_address: true,
        dhcp_pd_subnet_id: None,
        dhcp_pd_route_metric: DHCP6PD_ROUTE_METRIC,
        dhcp_pd_tokens: IndexSet::new(),
        dhcp_pd_uplink_index: UPLINK_INDEX_AUTO,
        dhcp_pd_uplink_name: None,
        dhcp_pd_netlabel: None,
        dhcp_pd_nft_set_context: NftSetContext::new(),

        use_bpdu: None,
        hairpin: None,
        isolated: None,
        fast_leave: None,
        allow_port_to_be_root: None,
        unicast_flood: None,
        multicast_flood: None,
        multicast_to_unicast: None,
        neighbor_suppression: None,
        learning: None,
        bridge_proxy_arp: None,
        bridge_proxy_arp_wifi: None,
        cost: 0,
        priority: LINK_BRIDGE_PORT_PRIORITY_INVALID,
        multicast_router: None,
        bridge_locked: None,
        bridge_mac_authentication_bypass: None,
        bridge_vlan_tunnel: None,

        bridge_vlan_pvid: BRIDGE_VLAN_KEEP_PVID,
        bridge_vlan_bitmap: [0; BRIDGE_VLAN_BITMAP_LEN],
        bridge_vlan_untagged_bitmap: [0; BRIDGE_VLAN_BITMAP_LEN],

        can_bitrate: 0,
        can_sample_point: 0,
        can_time_quanta_ns: 0,
        can_propagation_segment: 0,
        can_phase_buffer_segment_1: 0,
        can_phase_buffer_segment_2: 0,
        can_sync_jump_width: 0,
        can_data_bitrate: 0,
        can_data_sample_point: 0,
        can_data_time_quanta_ns: 0,
        can_data_propagation_segment: 0,
        can_data_phase_buffer_segment_1: 0,
        can_data_phase_buffer_segment_2: 0,
        can_data_sync_jump_width: 0,
        can_restart_us: 0,
        can_control_mode_mask: 0,
        can_control_mode_flags: 0,
        // C has -1 here, which nothing looks at unless can_termination_set.
        can_termination: u16::MAX,
        can_termination_set: false,

        ipoib_mode: None,
        ipoib_umcast: None,

        ip_forwarding: [None; 2],
        ipv4_accept_local: None,
        ipv4_route_localnet: None,
        ipv4_src_valid_mark: None,
        ipv6_dad_transmits: None,
        ipv6_hop_limit: 0,
        ipv6_retransmission_time: 0,
        proxy_arp: None,
        proxy_arp_pvlan: None,
        ipv6_mtu: 0,
        ipv6_privacy_extensions: None,
        ipv4_rp_filter: None,
        ipv4_force_igmp_version: None,
        ipv6_proxy_ndp: None,
        neighbor_proxy_addresses: IndexSet::new(),
        mpls_input: None,

        ndisc: None,
        ndisc_use_dnr: None,
        ndisc_use_redirect: true,
        ndisc_use_dns: None,
        ndisc_use_gateway: true,
        ndisc_use_route_prefix: true,
        ndisc_use_autonomous_prefix: true,
        ndisc_use_onlink_prefix: true,
        ndisc_use_mtu: true,
        ndisc_use_hop_limit: true,
        ndisc_use_reachable_time: true,
        ndisc_use_retransmission_time: true,
        ndisc_quickack: false,
        ndisc_use_captive_portal: true,
        ndisc_use_pref64: false,
        active_slave: false,
        primary_slave: false,
        ndisc_use_domains: None,
        ndisc_start_dhcp6_client: Ipv6AcceptRaStartDhcp6Client::Yes,
        ndisc_route_table: RT_TABLE_MAIN,
        ndisc_route_table_set: false,
        ndisc_route_metric_high: IPV6RA_ROUTE_METRIC_HIGH,
        ndisc_route_metric_medium: IPV6RA_ROUTE_METRIC_MEDIUM,
        ndisc_route_metric_low: IPV6RA_ROUTE_METRIC_LOW,
        ndisc_route_metric_set: false,
        ndisc_deny_listed_router: IndexSet::new(),
        ndisc_allow_listed_router: IndexSet::new(),
        ndisc_deny_listed_prefix: IndexSet::new(),
        ndisc_allow_listed_prefix: IndexSet::new(),
        ndisc_deny_listed_route_prefix: IndexSet::new(),
        ndisc_allow_listed_route_prefix: IndexSet::new(),
        ndisc_tokens: IndexSet::new(),
        ndisc_netlabel: None,
        ndisc_nft_set_context: NftSetContext::new(),

        lldp_mode: LldpMode::RoutersOnly,
        lldp_multicast_mode: None,
        lldp_mudurl: None,

        addresses_by_section: IndexMap::new(),
        routes_by_section: IndexMap::new(),
        nexthops_by_section: IndexMap::new(),
        bridge_fdb_entries_by_section: IndexMap::new(),
        bridge_mdb_entries_by_section: IndexMap::new(),
        neighbors_by_section: IndexMap::new(),
        address_labels_by_section: IndexMap::new(),
        prefixes_by_section: IndexMap::new(),
        route_prefixes_by_section: IndexMap::new(),
        pref64_prefixes_by_section: IndexMap::new(),
        rules_by_section: IndexMap::new(),
        dhcp_static_leases_by_section: IndexMap::new(),
        qdiscs_by_section: IndexMap::new(),
        tclasses_by_section: IndexMap::new(),
        sr_iov_by_section: IndexMap::new(),

        dns_settings: NetworkDnsSettings {
            llmnr: Some(ResolveSupport::Yes),
            mdns: Some(ResolveSupport::No),
            ..Default::default()
        },
        ntp: Vec::new(),

        mm_apn: None,
        mm_allow_roaming: true,
        mm_allowed_auth: 0,
        mm_ip_family: 0,
        mm_operator_id: None,
        mm_user: None,
        mm_password: None,
        mm_pin: None,
        mm_use_gateway: None,
        mm_route_metric: 0,
        mm_route_metric_set: false,
    }
}

/// `kind` is `None` for any tunnel.
fn network_resolve_netdev_one(
    m: &Manager,
    filename: &str,
    name: Option<&str>,
    kind: Option<NetDevKind>,
) -> Option<Rc<NetDev>> {
    use NetDevKind::*;

    let name = name?;
    let Some(netdev) = netdev_get(m, name) else {
        log_warning_errno_field!(
            Errno::ENOENT,
            "{filename}: {name} NetDev could not be found, ignoring assignment."
        );
        return None;
    };
    let matches = match kind {
        Some(kind) => netdev.kind == kind,
        None => matches!(
            netdev.kind,
            Erspan | Gre | Gretap | Ip6Gre | Ip6Gretap | Ip6Tnl | Ipip | Sit | Vti | Vti6
        ),
    };
    if !matches {
        let kind = kind.map_or("tunnel", NetDevKind::as_str);
        log_warning!("{filename}: NetDev {name} is not a {kind}, ignoring assignment");
        return None;
    }
    Some(netdev)
}

/// Completes and checks the settings, fails if there is nothing to use of them.
#[expect(
    clippy::too_many_lines,
    reason = "the checks come in the order of upstream, which shows in the log"
)]
pub fn network_verify(m: &mut Manager, network: &mut Network) -> Result {
    let filename = network.filename.clone();

    if net_match_is_empty(&network.match_) && network.conditions.is_empty() {
        log_warning!(
            "{filename}: No valid settings found in the [Match] section, ignoring file. To match all interfaces, add Name=* \
             in the [Match] section."
        );
        return Err(Errno::EINVAL);
    }

    let env: Vec<String> = std::env::vars_os()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    if !condition_test_list_net(
        &mut network.conditions,
        &env,
        condition_type_to_string,
        None,
    ) {
        log_debug!(
            "{filename}: Conditions in the file do not match the system environment, skipping."
        );
        return Err(Errno::EINVAL);
    }

    // Afterwards only the netdevs are needed.
    let batadv = network.batadv_name.take();
    let bond = network.bond_name.take();
    let bridge = network.bridge_name.take();
    let vrf = network.vrf_name.take();
    if network.keep_master {
        for (setting, name) in [
            ("BatmanAdvanced", &batadv),
            ("Bond", &bond),
            ("Bridge", &bridge),
            ("VRF", &vrf),
        ] {
            if name.is_some() {
                log_warning!(
                    "{filename}: {setting}= set with KeepMaster= enabled, ignoring {setting}=."
                );
            }
        }
    } else {
        let resolve = |name: Option<String>, kind| {
            network_resolve_netdev_one(m, &filename, name.as_deref(), Some(kind))
        };
        network.batadv = resolve(batadv, NetDevKind::Batadv);
        network.bond = resolve(bond, NetDevKind::Bond);
        network.bridge = resolve(bridge, NetDevKind::Bridge);
        network.vrf = resolve(vrf, NetDevKind::Vrf);
    }
    network.stacked_netdevs = std::mem::take(&mut network.stacked_netdev_names)
        .into_iter()
        .filter_map(|(name, kind)| {
            Some((
                name.clone(),
                network_resolve_netdev_one(m, &filename, Some(&name), kind)?,
            ))
        })
        .collect();

    if network.bond.is_some() {
        if network.link_local.is_some_and(|f| f != AddressFamily::NO) {
            log_warning!(
                "{filename}: Cannot enable LinkLocalAddressing= when Bond= is specified, disabling LinkLocalAddressing=."
            );
            network.link_local = Some(AddressFamily::NO);
        }
        if !network.addresses_by_section.is_empty() {
            log_warning!(
                "{filename}: Cannot set addresses when Bond= is specified, ignoring addresses."
            );
        }
        if !network.routes_by_section.is_empty() {
            log_warning!("{filename}: Cannot set routes when Bond= is specified, ignoring routes.");
        }
        network.addresses_by_section.clear();
        network.routes_by_section.clear();
    }

    let mut link_local = network.link_local.unwrap_or_else(|| {
        // If there is one in passthru mode, then there is no other.
        let mut macvlans = network
            .stacked_netdevs
            .values()
            .filter_map(|n| n.macvlan().ok());
        let passthru = macvlans
            .next()
            .is_some_and(|v| v.mode == Some(MacVlanMode::Passthru));
        if network.keep_master || network.bridge.is_some() || passthru {
            AddressFamily::NO
        } else {
            AddressFamily::IPV6
        }
    });
    if network.ipv6ll_address_gen_mode == Some(Ipv6LinkLocalAddressGenMode::None) {
        link_local.remove(AddressFamily::IPV6);
    }
    network.link_local = Some(link_local);

    if !network.ipv6ll_stable_secret.is_unspecified() && network.ipv6ll_address_gen_mode.is_none() {
        network.ipv6ll_address_gen_mode = Some(Ipv6LinkLocalAddressGenMode::StablePrivacy);
    }

    network_adjust_neighbor_proxy(network);
    network_adjust_ndisc(network);
    network_adjust_dhcp(m, network);
    network_adjust_radv(network);
    network_adjust_bridge_vlan(network);

    if network.mtu > 0 && network.dhcp_use_mtu {
        log_warning!(
            "{filename}: MTUBytes= in [Link] section and UseMTU= in [DHCP] section are set. Disabling UseMTU=."
        );
        network.dhcp_use_mtu = false;
    }

    let mut keep_configuration = network.keep_configuration_setting.or(m.keep_configuration);
    if let Some(critical) = network.dhcp_critical {
        if keep_configuration.is_none() {
            // This also preserves foreign static configurations.
            keep_configuration = Some(if critical {
                KeepConfiguration::YES
            } else {
                KeepConfiguration::NO
            });
        } else if m.keep_configuration.is_none() {
            log_warning!(
                "{filename}: Both KeepConfiguration= and deprecated CriticalConnection= are set. Ignoring CriticalConnection=."
            );
        }
    }
    network.keep_configuration = keep_configuration.unwrap_or(KeepConfiguration::NO);

    if !network.bind_carrier.is_empty() {
        if network
            .activation_policy
            .is_some_and(|p| p != ActivationPolicy::Bound)
        {
            log_warning!(
                "{filename}: ActivationPolicy=bound is required with BindCarrier=. Setting ActivationPolicy=bound."
            );
        }
        network.activation_policy = Some(ActivationPolicy::Bound);
    } else if network.activation_policy == Some(ActivationPolicy::Bound) {
        log_warning!(
            "{filename}: ActivationPolicy=bound requires BindCarrier=. Ignoring ActivationPolicy=bound."
        );
        network.activation_policy = Some(ActivationPolicy::Up);
    }
    let activation_policy = *network
        .activation_policy
        .get_or_insert(ActivationPolicy::Up);

    if activation_policy == ActivationPolicy::AlwaysUp {
        if network.ignore_carrier_loss_set && network.ignore_carrier_loss_usec < USEC_INFINITY {
            log_warning!(
                "{filename}: IgnoreCarrierLoss=no or finite timespan conflicts with ActivationPolicy=always-up. Setting \
                 IgnoreCarrierLoss=yes."
            );
        }
        network.ignore_carrier_loss_set = true;
        network.ignore_carrier_loss_usec = USEC_INFINITY;
    }
    if !network.ignore_carrier_loss_set {
        network.ignore_carrier_loss_usec = if network.configure_without_carrier {
            USEC_INFINITY
        } else {
            0
        };
    }

    use ActivationPolicy::{AlwaysDown, Down, Manual};
    if matches!(activation_policy, Down | AlwaysDown | Manual) {
        match network.required_for_online {
            Some(true) if activation_policy != AlwaysDown => log_warning!(
                "{filename}: RequiredForOnline=yes and ActivationPolicy={activation_policy}, this may cause a delay at boot."
            ),
            Some(false) => {}
            _ => {
                log_debug!(
                    "{filename}: Setting RequiredForOnline=no because ActivationPolicy={activation_policy}."
                );
                network.required_for_online = Some(false);
            }
        }
    }
    network.required_for_online.get_or_insert(true);

    network_drop_invalid_addresses(m, network)?;
    network_drop_invalid_routes(network);
    network_drop_invalid_nexthops(m, network);
    network_drop_invalid_bridge_fdb_entries(network);
    network_drop_invalid_bridge_mdb_entries(network);
    network_drop_invalid_neighbors(network)?;
    network_drop_invalid_address_labels(network);
    network_drop_invalid_routing_policy_rules(network);
    network_drop_invalid_qdisc(network);
    network_drop_invalid_tclass(network);
    sr_iov_drop_invalid_sections(None, &mut network.sr_iov_by_section);
    network_drop_invalid_static_leases(network);
    Ok(())
}

const SECTIONS: &[&str] = &[
    "Match",
    "Link",
    "SR-IOV",
    "Network",
    "Address",
    "Neighbor",
    "IPv6AddressLabel",
    "RoutingPolicyRule",
    "Route",
    "NextHop",
    "DHCP", // Compatibility.
    "DHCPv4",
    "DHCPv6",
    "DHCPv6PrefixDelegation", // Compatibility.
    "DHCPPrefixDelegation",
    "DHCPRelay",
    "DHCPServer",
    "DHCPServerStaticLease",
    "IPv6AcceptRA",
    "Bridge",
    "BridgeFDB",
    "BridgeMDB",
    "BridgeVLAN",
    "IPv6SendRA",
    "IPv6PrefixDelegation",
    "IPv6Prefix",
    "IPv6RoutePrefix",
    "IPv6PREF64Prefix",
    "LLDP",
    "TrafficControlQueueingDiscipline",
    "CAN",
    "MobileNetwork",
    "QDisc",
    "BFIFO",
    "CAKE",
    "ControlledDelay",
    "DeficitRoundRobinScheduler",
    "DeficitRoundRobinSchedulerClass",
    "EnhancedTransmissionSelection",
    "FairQueueing",
    "FairQueueingControlledDelay",
    "FlowQueuePIE",
    "GenericRandomEarlyDetection",
    "HeavyHitterFilter",
    "HierarchyTokenBucket",
    "HierarchyTokenBucketClass",
    "ClassfulMultiQueueing",
    "BandMultiQueueing",
    "NetworkEmulator",
    "PFIFO",
    "PFIFOFast",
    "PFIFOHeadDrop",
    "PIE",
    "QuickFairQueueing",
    "QuickFairQueueingClass",
    "StochasticFairBlue",
    "StochasticFairnessQueueing",
    "TokenBucketFilter",
    "TrivialLinkEqualizer",
];

/// `None` if the file is empty.
pub fn network_load_one(m: &mut Manager, filename: &str) -> Result<Option<Network>> {
    let empty = null_or_empty_path(filename)
        .map_err(|e| log_warning_errno!(e, "Failed to check if \"{filename}\" is empty"))?;
    if empty {
        log_debug!("Skipping empty file: {filename}");
        return Ok(None);
    }

    let basename = path_extract_filename(filename)
        .map_err(|e| log_warning_errno!(e, "Failed to extract file name of \"{filename}\""))?;
    let Some((name, _)) = basename.rsplit_once('.') else {
        log_warning!("Invalid file name: {filename}");
        return Err(Errno::EINVAL);
    };

    let mut network = network_new(m, filename, name);
    let dirs = network_dirs();
    let parsed = config_parse_many_full(
        &[filename.into()],
        &dirs.iter().map(String::as_str).collect::<Vec<_>>(),
        &format!("{name}.network.d"),
        None,
        None,
        Some(SECTIONS),
        &config_item_perf_lookup(network_network_gperf_lookup),
        ConfigParseFlags::WARN,
        &mut network,
    )?;
    network.stats_by_path = parsed.stats_by_path;
    network.dropins = parsed.dropin_files;

    network_add_ipv4ll_route(&mut network)
        .map_err(|e| log_warning_errno!(e, "{filename}: Failed to add IPv4LL route"))?;
    network_add_default_route_on_device(&mut network)
        .map_err(|e| log_warning_errno!(e, "{filename}: Failed to add default route on device"))?;
    network_verify(m, &mut network)?;

    let at = SyntaxLocation {
        unit: None,
        config_file: Some(filename),
        config_line: 0,
    };
    conf_log!(at, LOG_DEBUG, "Successfully loaded.");
    Ok(Some(network))
}

/// By name, in the order of the files.
pub fn network_load(m: &mut Manager) -> Result<IndexMap<String, Rc<Network>>> {
    let files = conf_files_list_strv(
        Some(".network"),
        None,
        ConfFilesFlags::WARN,
        &network_dirs(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to enumerate network files"))?;
    let mut networks = IndexMap::new();
    for file in files {
        // What is wrong with a file was logged, the others are used nevertheless.
        if let Ok(Some(network)) = network_load_one(m, &file) {
            networks.insert(network.name.clone(), Rc::new(network));
        }
    }
    Ok(networks)
}

/// Whether both refer to the same netdevs, and those did not change.
fn network_netdev_equal(a: &Network, b: &Network) -> bool {
    let same = |a: Option<&Rc<NetDev>>, b: Option<&Rc<NetDev>>| match (a, b) {
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        (a, b) => a.is_none() && b.is_none(),
    };
    [
        (&a.batadv, &b.batadv),
        (&a.bridge, &b.bridge),
        (&a.bond, &b.bond),
        (&a.vrf, &b.vrf),
        (&a.xfrm, &b.xfrm),
    ]
    .iter()
    .all(|(a, b)| same(a.as_ref(), b.as_ref()))
        && a.stacked_netdevs.len() == b.stacked_netdevs.len()
        && a.stacked_netdevs
            .iter()
            .all(|(ifname, n)| same(Some(n), b.stacked_netdevs.get(ifname)))
}

pub fn network_reload(m: &mut Manager) -> Result {
    let mut new_networks = network_load(m)?;
    for (name, n) in &mut new_networks {
        let Some(old) = m.networks.get(name) else {
            log_debug!("{}: Found new .network file.", n.filename);
            continue;
        };
        if !stats_by_path_equal(&n.stats_by_path, &old.stats_by_path) {
            log_debug!("{}: Found updated .network file.", n.filename);
            continue;
        }
        if !network_netdev_equal(n, old) {
            log_debug!(
                "{}: Detected update of referenced .netdev file(s).",
                n.filename
            );
            continue;
        }
        // The links that use it need not be reconfigured then.
        *n = Rc::clone(old);
    }
    m.networks = new_networks;

    manager_build_dhcp_pd_subnet_ids(m)?;
    manager_build_nexthop_ids(m)
}

pub fn manager_build_dhcp_pd_subnet_ids(m: &mut Manager) -> Result {
    m.dhcp_pd_subnet_ids = m
        .networks
        .values()
        .filter(|n| !n.unmanaged && n.dhcp_pd != Some(false))
        .filter_map(|n| n.dhcp_pd_subnet_id)
        .collect();
    Ok(())
}

/// ENOENT if there is none.
pub fn network_get_by_name(m: &Manager, name: &str) -> Result<Rc<Network>> {
    m.networks.get(name).cloned().ok_or(Errno::ENOENT)
}

pub fn network_has_static_ipv6_configurations(network: &Network) -> bool {
    network
        .addresses_by_section
        .values()
        .any(|a| a.family == AF_INET6)
        || network
            .routes_by_section
            .values()
            .any(|r| r.family == AF_INET6)
        || network
            .bridge_fdb_entries_by_section
            .values()
            .any(|f| matches!(f.destination_addr, Some(IpAddr::V6(_))))
        || network
            .bridge_mdb_entries_by_section
            .values()
            .any(|m| matches!(m.group, Some(BridgeMdbGroup::L3(IpAddr::V6(_)))))
        || network
            .neighbors_by_section
            .values()
            .any(|n| matches!(n.dst_addr, Some(IpAddr::V6(_))))
        || !network.address_labels_by_section.is_empty()
        || !network.prefixes_by_section.is_empty()
        || !network.route_prefixes_by_section.is_empty()
        || !network.pref64_prefixes_by_section.is_empty()
}

/// The object of the section that `c` is in, which `new` makes when its first setting is parsed. Afterwards network_load_one()
/// verifies it.
pub fn section_object<'a, T>(
    map: &'a mut IndexMap<ConfigSection, Rc<T>>,
    c: &ParseContext<'_>,
    new: impl FnOnce(ConfigSection) -> T,
) -> Result<&'a mut T> {
    let section = ConfigSection::new(c.filename, c.section_line);
    let object = map
        .entry(section.clone())
        .or_insert_with(|| Rc::new(new(section)));
    Rc::get_mut(object).ok_or(Errno::EBUSY)
}

/// `kind` is `None` for Tunnel=.
pub fn config_parse_stacked_netdev(
    c: &ParseContext<'_>,
    names: &mut IndexMap<String, Option<NetDevKind>>,
    kind: Option<NetDevKind>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        names.clear();
        return Ok(false);
    }

    let mut p = Some(c.rvalue);
    loop {
        let name = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(name)) => name,
            Ok(None) => return Ok(false),
            Err(e) => return c.parse_error(e),
        };
        if !ifname_valid(&name) {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid netdev name in {}=, ignoring assignment: {name}",
                c.lvalue
            );
            continue;
        }
        match names.get(&name) {
            None => {
                names.insert(name, kind);
            }
            Some(other) if *other == kind => {
                conf_log!(c, LOG_DEBUG, "NetDev '{name}' specified twice, ignoring.");
            }
            Some(_) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    Errno::EEXIST,
                    "Cannot add NetDev '{name}' to network, ignoring assignment"
                );
            }
        }
    }
}

pub fn config_parse_required_for_online(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    (
        network.required_for_online,
        network.required_operstate_for_online,
    ) = if c.rvalue.is_empty() {
        (None, None)
    } else if let Ok(range) = parse_operational_state_range(c.rvalue) {
        (Some(true), Some(range))
    } else if let Ok(b) = parse_boolean(c.rvalue) {
        (Some(b), Some(LinkOperationalStateRange::default()))
    } else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Failed to parse {}= setting, ignoring assignment: {}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    };
    Ok(false)
}

pub fn config_parse_link_group(c: &ParseContext<'_>, group: &mut Option<u32>) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        *group = None;
        return Ok(false);
    }
    match safe_atoi(rvalue).map(u32::try_from) {
        Ok(Ok(n)) => *group = Some(n),
        Ok(Err(_)) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Value of Group= must be in the range 0…2147483647, ignoring assignment: {rvalue}"
            );
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse Group=, ignoring assignment: {rvalue}"
            );
        }
    }
    Ok(false)
}

pub fn config_parse_ignore_carrier_loss(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        network.ignore_carrier_loss_set = false;
        return Ok(false);
    }
    let usec = match parse_boolean(c.rvalue) {
        Ok(b) => Ok(if b { USEC_INFINITY } else { 0 }),
        Err(_) => parse_sec(c.rvalue),
    };
    match usec {
        Ok(usec) => {
            network.ignore_carrier_loss_set = true;
            network.ignore_carrier_loss_usec = usec;
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}=, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn keep_configuration_from_string(s: &str) -> Option<KeepConfiguration> {
    Some(match s {
        "no" => KeepConfiguration::NO,
        // The latter for compatibility. The same goes for dhcp.
        "dynamic-on-stop" | "dhcp-on-stop" => KeepConfiguration::DYNAMIC_ON_STOP,
        "dynamic" | "dhcp" => KeepConfiguration::DYNAMIC,
        "static" => KeepConfiguration::STATIC,
        "yes" => KeepConfiguration::YES,
        s if parse_boolean(s).ok()? => KeepConfiguration::YES,
        _ => KeepConfiguration::NO,
    })
}

/// `None` is what the manager has.
pub fn config_parse_keep_configuration(
    c: &ParseContext<'_>,
    k: &mut Option<KeepConfiguration>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *k = None;
        return Ok(false);
    }
    config_parse_enum(c, k, |s| keep_configuration_from_string(s).map(Some))
}

pub fn config_parse_required_family_for_online(
    c: &ParseContext<'_>,
    f: &mut Option<AddressFamily>,
) -> Result<bool> {
    config_parse_enum(c, f, |s| {
        link_required_address_family_from_string(s).map(Some)
    })
}

pub fn config_parse_activation_policy(
    c: &ParseContext<'_>,
    p: &mut Option<ActivationPolicy>,
) -> Result<bool> {
    config_parse_enum(c, p, |s| ActivationPolicy::from_string(s).map(Some))
}

#[cfg(test)]
#[path = "tests/network.rs"]
mod tests;
