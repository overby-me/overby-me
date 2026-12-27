//! Network interfaces: what is known about them, and bringing them into the state that .network files ask for.

use std::collections::{BTreeSet, HashMap, HashSet};

use bitflags::bitflags;
use libsystemd_network::dns_domain::dns_name_is_root;
use libsystemd_network::event_util::{
    event_reset_time_relative, event_source_disable, event_source_disable_unref, weak_handler,
};
use sd_basic::ether_addr_util::{hw_addr_is_null, hw_addr_to_string};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::in_addr_util::{InAddrPrefix, in_addr_prefix_to_string};
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::string_table;
use sd_basic::string_util::yes_no;
use sd_basic::strv::strv_fnmatch;
use sd_basic::time::RateLimit;
use sd_device::{Device, DeviceAction, log_device_debug, log_device_debug_errno, udev_available};
use sd_event::{HasEventLoop, SourceId};
use sd_net_shared::arphrd_util::arphrd_to_name;
use sd_net_shared::ethtool_util::ethtool_get_driver;
use sd_net_shared::net_condition::{NetMatchTarget, net_match_config};
use sd_net_shared::netif_util::netif_has_carrier;
use sd_net_shared::wifi_util::Nl80211Iftype;
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::forward::*;
use crate::log_macros::HasIfname;
use crate::netdev::{
    NetDev, link_assign_netdev, link_request_stacked_netdev, netdev_drop, netdev_enter_failed,
    netdev_get, netdev_needs_reconfigure, netdev_set_ifindex,
};
use crate::networkd_address::{
    Address, address_get, address_is_ready, address_remove, link_check_addresses_ready,
    link_drop_static_addresses, link_drop_unmanaged_addresses, link_get_address_states,
    link_request_static_addresses,
};
use crate::networkd_address_label::link_request_static_address_labels;
use crate::networkd_bridge_fdb::link_request_static_bridge_fdb;
use crate::networkd_bridge_mdb::link_request_static_bridge_mdb;
use crate::networkd_bridge_vlan::{
    BRIDGE_VLAN_BITMAP_LEN, BRIDGE_VLAN_KEEP_PVID, BridgeVlanBitmap, link_update_bridge_vlan,
};
use crate::networkd_dhcp_common::{link_dhcp4_enabled, link_dhcp6_enabled};
use crate::networkd_dhcp_prefix_delegation::{
    dhcp_pd_is_uplink, dhcp_pd_remove, dhcp_request_prefix_delegation, link_dhcp_pd_is_enabled,
    link_drop_dhcp_pd_config,
};
use crate::networkd_dhcp_relay::{link_request_dhcp_relay, link_start_dhcp_relay};
use crate::networkd_dhcp_server::{link_request_dhcp_server, link_start_dhcp4_server};
use crate::networkd_dhcp4::{
    dhcp4_start, dhcp4_update_mac, link_drop_dhcp4_config, link_request_dhcp4_client,
};
use crate::networkd_dhcp6::{
    dhcp6_start, dhcp6_update_mac, link_drop_dhcp6_config, link_request_dhcp6_client,
};
use crate::networkd_dns::LinkDnsSettings;
use crate::networkd_ipv4acd::{
    ipv4acd_detach, ipv4acd_set_ifname, ipv4acd_start, ipv4acd_stop, ipv4acd_update_mac,
};
use crate::networkd_ipv4ll::{
    ipv4ll_configure, ipv4ll_start, ipv4ll_update_mac, link_drop_ipv4ll_config, link_ipv4ll_enabled,
};
use crate::networkd_ipv6ll::{
    Ipv6LinkLocalAddressGenMode, link_ipv6ll_enabled, link_update_ipv6ll_addrgen_mode,
};
use crate::networkd_link_bus::link_send_changed;
use crate::networkd_lldp_rx::link_lldp_rx_configure;
use crate::networkd_lldp_tx::link_lldp_tx_configure;
use crate::networkd_ndisc::{
    NDiscCaptivePortal, NDiscDnr, NDiscDnssl, NDiscPref64, NDiscRdnss, link_drop_ndisc_config,
    link_ndisc_enabled, link_request_ndisc, ndisc_flush, ndisc_start, ndisc_stop, ndisc_update_mac,
};
use crate::networkd_neighbor::{
    Neighbor, link_drop_static_neighbors, link_drop_unmanaged_neighbors,
    link_request_static_neighbors, neighbor_get, neighbor_remove,
};
use crate::networkd_neighbor_proxy::link_request_static_neighbor_proxy_addresses;
use crate::networkd_network::{
    ActivationPolicy, KeepConfiguration, network_has_static_ipv6_configurations,
};
use crate::networkd_nexthop::{
    link_drop_static_nexthops, link_drop_unmanaged_nexthops, link_forget_nexthops,
    link_request_static_nexthops, nexthop_get_by_id, nexthop_remove,
};
use crate::networkd_radv::{
    link_drop_radv_config, link_radv_enabled, link_request_radv, radv_start, radv_update_mac,
};
use crate::networkd_resolve_hook::manager_notify_hook_filters;
use crate::networkd_route::{
    link_drop_static_routes, link_drop_unmanaged_routes, link_forget_routes,
    link_request_static_routes, route_get, route_remove,
};
use crate::networkd_route_util::link_has_default_gateway;
use crate::networkd_routing_policy_rule::{
    link_drop_static_routing_policy_rules, link_drop_unmanaged_routing_policy_rules,
    link_request_static_routing_policy_rules,
};
use crate::networkd_setlink::*;
use crate::networkd_sriov::{
    check_ready_for_all_sr_iov_ports, link_clear_sr_iov_ifindices, link_request_sr_iov_vfs,
    link_set_sr_iov_ifindices,
};
use crate::networkd_state_file::{link_clean, link_dirty, manager_clean_all};
use crate::networkd_sysctl::{
    link_clear_sysctl_shadows, link_set_ipv6_mtu, link_set_ipv6_mtu_async, link_set_sysctl,
};
use crate::networkd_wifi::link_get_wlan_interface;
use crate::networkd_wwan_bus::link_modem_reconfigure;
use crate::prelude::*;
use crate::tc::link_request_traffic_control;
use crate::tc::qdisc::QDisc;
use crate::tc::tclass::TClass;

string_table! {
    pub enum LinkState {
        /// udev has not initialized it.
        Pending = "pending",
        Initialized = "initialized",
        Configuring = "configuring",
        Configured = "configured",
        Unmanaged = "unmanaged",
        Failed = "failed",
        /// It is gone.
        Linger = "linger",
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct LinkReconfigurationFlag: u32 {
        /// Even if the .network file is the same.
        const UNCONDITIONALLY = 1 << 0;
        /// Drops everything that is configured first, instead of keeping what is still wanted.
        const CLEANLY = 1 << 1;
    }
}

/// `struct rtnl_link_stats64`, the part of it that is used.
#[derive(Clone, Copy, Default)]
pub struct LinkStats {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

pub struct Link {
    pub ifindex: i32,
    pub iftype: u16,
    pub kind: Option<String>,
    pub state_file: String,

    pub master_ifindex: Cell<i32>,
    pub dsa_master_ifindex: Cell<i32>,
    pub sr_iov_phys_port_ifindex: Cell<i32>,
    pub sr_iov_virt_port_ifindices: RefCell<BTreeSet<i32>>,

    /// Use [`Link::ifname`].
    pub ifname_cell: RefCell<Rc<str>>,
    pub alternative_names: RefCell<Vec<String>>,
    pub hw_addr: RefCell<HwAddrData>,
    pub bcast_addr: RefCell<HwAddrData>,
    pub permanent_hw_addr: RefCell<HwAddrData>,
    pub requested_hw_addr: RefCell<HwAddrData>,
    pub ipv6ll_address: Cell<Ipv6Addr>,
    pub mtu: Cell<u32>,
    pub min_mtu: Cell<u32>,
    pub max_mtu: Cell<u32>,
    pub original_mtu: Cell<u32>,
    pub dev: RefCell<Option<Device>>,
    pub driver: RefCell<Option<String>>,

    pub ipv6_mtu_wait_synced_event_source: Cell<Option<SourceId>>,
    pub ipv6_mtu_wait_trial_count: Cell<u32>,

    pub bridge_vlan_pvid: Cell<u16>,
    pub bridge_vlan_pvid_is_untagged: Cell<bool>,
    pub bridge_vlan_bitmap: RefCell<BridgeVlanBitmap>,

    /// So that these are asked for only once.
    pub ethtool_driver_read: Cell<bool>,

    pub ipv6ll_address_gen_mode: Cell<Option<Ipv6LinkLocalAddressGenMode>>,

    pub wlan_iftype: Cell<Nl80211Iftype>,
    pub ssid: RefCell<Option<String>>,
    pub previous_ssid: RefCell<Option<String>>,
    pub bssid: Cell<EtherAddr>,

    /// `IFF_*`
    pub flags: Cell<u32>,
    pub kernel_operstate: Cell<u8>,
    pub carrier_lost_timer: Cell<Option<SourceId>>,

    /// Use [`Link::network`].
    pub network_cell: RefCell<Option<Rc<Network>>>,
    /// Use [`Link::netdev`].
    pub netdev_cell: RefCell<Option<Rc<NetDev>>>,

    pub state: Cell<LinkState>,
    pub operstate: Cell<LinkOperationalState>,
    /// `None` before it was determined for the first time.
    pub carrier_state: Cell<Option<LinkCarrierState>>,
    pub address_state: Cell<LinkAddressState>,
    pub ipv4_address_state: Cell<LinkAddressState>,
    pub ipv6_address_state: Cell<LinkAddressState>,
    pub online_state: Cell<Option<LinkOnlineState>>,

    pub automatic_reconfigure_ratelimit: RefCell<RateLimit>,

    pub static_address_messages: Counter,
    pub static_address_label_messages: Counter,
    pub static_bridge_fdb_messages: Counter,
    pub static_bridge_mdb_messages: Counter,
    pub static_neighbor_messages: Counter,
    pub static_neighbor_proxy_messages: Counter,
    pub static_nexthop_messages: Counter,
    pub static_route_messages: Counter,
    pub static_routing_policy_rule_messages: Counter,
    pub tc_messages: Counter,
    pub sr_iov_messages: Counter,
    pub set_link_messages: Counter,
    pub set_flags_messages: Counter,
    pub create_stacked_netdev_messages: Counter,
    pub bearer_messages: Counter,

    /// Use [`Link::addresses`] to go through these.
    pub addresses_set: RefCell<IndexSet<Rc<Address>>>,
    pub neighbors_set: RefCell<IndexSet<Rc<Neighbor>>>,
    pub qdiscs_set: RefCell<IndexSet<Rc<QDisc>>>,
    pub tclasses_set: RefCell<IndexSet<Rc<TClass>>>,

    pub dhcp_client: RefCell<Option<Rc<DhcpClient>>>,
    pub dhcp_lease: RefCell<Option<Rc<DhcpLease>>>,
    pub dhcp4_messages: Counter,
    pub dhcp4_configured: Cell<bool>,
    pub dhcp4_6rd_tunnel_name: RefCell<Option<String>>,

    pub ipv4acd_by_address: RefCell<IndexMap<Rc<Address>, Rc<Ipv4Acd>>>,
    pub ipv4ll: RefCell<Option<Rc<Ipv4LL>>>,

    pub ipv4ll_address_configured: Cell<bool>,
    pub static_addresses_configured: Cell<bool>,
    pub static_address_labels_configured: Cell<bool>,
    pub static_bridge_fdb_configured: Cell<bool>,
    pub static_bridge_mdb_configured: Cell<bool>,
    pub static_neighbors_configured: Cell<bool>,
    pub static_neighbor_proxy_configured: Cell<bool>,
    pub static_nexthops_configured: Cell<bool>,
    pub static_routes_configured: Cell<bool>,
    pub static_routing_policy_rules_configured: Cell<bool>,
    pub tc_configured: Cell<bool>,
    pub sr_iov_configured: Cell<bool>,
    pub activated: Cell<bool>,
    pub master_set: Cell<bool>,
    pub stacked_netdevs_created: Cell<bool>,
    pub bridge_vlan_set: Cell<bool>,
    pub bearer_configured: Cell<bool>,

    pub dhcp_relay_interface: RefCell<Option<Rc<DhcpRelayInterface>>>,
    pub dhcp_relay_interface_compat: RefCell<Option<Rc<DhcpRelayInterface>>>,
    pub dhcp_server: RefCell<Option<Rc<DhcpServer>>>,

    pub ndisc: RefCell<Option<Rc<NDisc>>>,
    pub ndisc_expire: Cell<Option<SourceId>>,
    pub ndisc_routers_by_sender: RefCell<HashMap<Ipv6Addr, Rc<NDiscRouter>>>,
    pub ndisc_rdnss: RefCell<IndexSet<NDiscRdnss>>,
    pub ndisc_dnssl: RefCell<IndexSet<NDiscDnssl>>,
    pub ndisc_captive_portals: RefCell<IndexSet<NDiscCaptivePortal>>,
    pub ndisc_pref64: RefCell<IndexSet<NDiscPref64>>,
    pub ndisc_redirects: RefCell<IndexMap<Ipv6Addr, Rc<NDiscRedirect>>>,
    pub ndisc_dnr: RefCell<IndexSet<NDiscDnr>>,
    pub ndisc_mtu: Cell<u32>,
    pub ndisc_messages: Counter,
    pub ndisc_configured: Cell<bool>,

    pub radv: RefCell<Option<Rc<Radv>>>,

    pub dhcp6_client: RefCell<Option<Rc<Dhcp6Client>>>,
    pub dhcp6_lease: RefCell<Option<Rc<Dhcp6Lease>>>,
    pub dhcp6_messages: Counter,
    pub dhcp6_configured: Cell<bool>,

    pub dhcp_pd_prefixes: RefCell<HashSet<InAddrPrefix>>,
    pub dhcp_pd_messages: Counter,
    pub dhcp_pd_configured: Cell<bool>,

    pub lldp_rx: RefCell<Option<Rc<LldpRx>>>,
    pub lldp_tx: RefCell<Option<Rc<LldpTx>>>,

    /// By interface index.
    pub bound_by_links: RefCell<IndexMap<i32, Rc<Link>>>,
    pub bound_to_links: RefCell<IndexMap<i32, Rc<Link>>>,
    pub slaves: RefCell<IndexMap<i32, Rc<Link>>>,

    pub stats_old: Cell<LinkStats>,
    pub stats_new: Cell<LinkStats>,
    pub stats_updated: Cell<bool>,

    /// What was set over the bus or by Varlink.
    pub dns_settings: RefCell<LinkDnsSettings>,
    pub ntp: RefCell<Option<Vec<String>>>,
}

impl HasIfname for Link {
    fn log_ifname(&self) -> Option<Rc<str>> {
        Some(self.ifname())
    }
}

impl Link {
    pub fn ifname(&self) -> Rc<str> {
        Rc::clone(&self.ifname_cell.borrow())
    }

    pub fn network(&self) -> Option<Rc<Network>> {
        self.network_cell.borrow().clone()
    }

    pub fn netdev(&self) -> Option<Rc<NetDev>> {
        self.netdev_cell.borrow().clone()
    }

    /// A copy, so that the set can change meanwhile. The same goes for the following.
    pub fn addresses(&self) -> Vec<Rc<Address>> {
        self.addresses_set.borrow().iter().cloned().collect()
    }

    pub fn neighbors(&self) -> Vec<Rc<Neighbor>> {
        self.neighbors_set.borrow().iter().cloned().collect()
    }

    pub fn qdiscs(&self) -> Vec<Rc<QDisc>> {
        self.qdiscs_set.borrow().iter().cloned().collect()
    }

    pub fn tclasses(&self) -> Vec<Rc<TClass>> {
        self.tclasses_set.borrow().iter().cloned().collect()
    }
}

/// `link_new()` with C's initial values.
pub fn link_alloc(
    ifindex: i32,
    iftype: u16,
    ifname: &str,
    kind: Option<String>,
    state_file: String,
) -> Link {
    Link {
        ifindex,
        iftype,
        kind,
        state_file,
        master_ifindex: Cell::default(),
        dsa_master_ifindex: Cell::default(),
        sr_iov_phys_port_ifindex: Cell::default(),
        sr_iov_virt_port_ifindices: RefCell::default(),
        ifname_cell: RefCell::new(ifname.into()),
        alternative_names: RefCell::default(),
        hw_addr: RefCell::default(),
        bcast_addr: RefCell::default(),
        permanent_hw_addr: RefCell::default(),
        requested_hw_addr: RefCell::default(),
        ipv6ll_address: Cell::new(Ipv6Addr::UNSPECIFIED),
        mtu: Cell::default(),
        min_mtu: Cell::default(),
        max_mtu: Cell::default(),
        original_mtu: Cell::default(),
        dev: RefCell::default(),
        driver: RefCell::default(),
        ipv6_mtu_wait_synced_event_source: Cell::default(),
        ipv6_mtu_wait_trial_count: Cell::default(),
        bridge_vlan_pvid: Cell::new(BRIDGE_VLAN_KEEP_PVID),
        bridge_vlan_pvid_is_untagged: Cell::default(),
        bridge_vlan_bitmap: RefCell::new([0; BRIDGE_VLAN_BITMAP_LEN]),
        ethtool_driver_read: Cell::default(),
        ipv6ll_address_gen_mode: Cell::default(),
        wlan_iftype: Cell::new(Nl80211Iftype::Unspecified),
        ssid: RefCell::default(),
        previous_ssid: RefCell::default(),
        bssid: Cell::default(),
        flags: Cell::default(),
        kernel_operstate: Cell::default(),
        carrier_lost_timer: Cell::default(),
        network_cell: RefCell::default(),
        netdev_cell: RefCell::default(),
        state: Cell::new(LinkState::Pending),
        operstate: Cell::new(LinkOperationalState::Missing),
        carrier_state: Cell::new(None),
        address_state: Cell::new(LinkAddressState::Off),
        ipv4_address_state: Cell::new(LinkAddressState::Off),
        ipv6_address_state: Cell::new(LinkAddressState::Off),
        online_state: Cell::default(),
        automatic_reconfigure_ratelimit: RefCell::new(RateLimit::new(10 * USEC_PER_SEC, 5)),
        static_address_messages: Counter::default(),
        static_address_label_messages: Counter::default(),
        static_bridge_fdb_messages: Counter::default(),
        static_bridge_mdb_messages: Counter::default(),
        static_neighbor_messages: Counter::default(),
        static_neighbor_proxy_messages: Counter::default(),
        static_nexthop_messages: Counter::default(),
        static_route_messages: Counter::default(),
        static_routing_policy_rule_messages: Counter::default(),
        tc_messages: Counter::default(),
        sr_iov_messages: Counter::default(),
        set_link_messages: Counter::default(),
        set_flags_messages: Counter::default(),
        create_stacked_netdev_messages: Counter::default(),
        bearer_messages: Counter::default(),
        addresses_set: RefCell::default(),
        neighbors_set: RefCell::default(),
        qdiscs_set: RefCell::default(),
        tclasses_set: RefCell::default(),
        dhcp_client: RefCell::default(),
        dhcp_lease: RefCell::default(),
        dhcp4_messages: Counter::default(),
        dhcp4_configured: Cell::default(),
        dhcp4_6rd_tunnel_name: RefCell::default(),
        ipv4acd_by_address: RefCell::default(),
        ipv4ll: RefCell::default(),
        ipv4ll_address_configured: Cell::default(),
        static_addresses_configured: Cell::default(),
        static_address_labels_configured: Cell::default(),
        static_bridge_fdb_configured: Cell::default(),
        static_bridge_mdb_configured: Cell::default(),
        static_neighbors_configured: Cell::default(),
        static_neighbor_proxy_configured: Cell::default(),
        static_nexthops_configured: Cell::default(),
        static_routes_configured: Cell::default(),
        static_routing_policy_rules_configured: Cell::default(),
        tc_configured: Cell::default(),
        sr_iov_configured: Cell::default(),
        activated: Cell::default(),
        master_set: Cell::default(),
        stacked_netdevs_created: Cell::default(),
        bridge_vlan_set: Cell::default(),
        bearer_configured: Cell::default(),
        dhcp_relay_interface: RefCell::default(),
        dhcp_relay_interface_compat: RefCell::default(),
        dhcp_server: RefCell::default(),
        ndisc: RefCell::default(),
        ndisc_expire: Cell::default(),
        ndisc_routers_by_sender: RefCell::default(),
        ndisc_rdnss: RefCell::default(),
        ndisc_dnssl: RefCell::default(),
        ndisc_captive_portals: RefCell::default(),
        ndisc_pref64: RefCell::default(),
        ndisc_redirects: RefCell::default(),
        ndisc_dnr: RefCell::default(),
        ndisc_mtu: Cell::default(),
        ndisc_messages: Counter::default(),
        ndisc_configured: Cell::default(),
        radv: RefCell::default(),
        dhcp6_client: RefCell::default(),
        dhcp6_lease: RefCell::default(),
        dhcp6_messages: Counter::default(),
        dhcp6_configured: Cell::default(),
        dhcp_pd_prefixes: RefCell::default(),
        dhcp_pd_messages: Counter::default(),
        dhcp_pd_configured: Cell::default(),
        lldp_rx: RefCell::default(),
        lldp_tx: RefCell::default(),
        bound_by_links: RefCell::default(),
        bound_to_links: RefCell::default(),
        slaves: RefCell::default(),
        stats_old: Cell::default(),
        stats_new: Cell::default(),
        stats_updated: Cell::default(),
        dns_settings: RefCell::default(),
        ntp: RefCell::default(),
    }
}

fn is_master_kind(link: &Link) -> bool {
    matches!(
        link.kind.as_deref(),
        Some("batadv" | "bond" | "bridge" | "vrf")
    )
}

pub fn link_required_operstate_for_online(link: &Link) -> LinkOperationalStateRange {
    let network = link.network();
    if let Some(range) = network
        .as_ref()
        .and_then(|n| n.required_operstate_for_online)
    {
        return range;
    }
    let only = |state| LinkOperationalStateRange {
        min: state,
        max: state,
    };
    if link.iftype == ARPHRD_CAN {
        // CAN devices do not have addresses.
        only(LinkOperationalState::Carrier)
    } else if network.is_some_and(|n| n.bond.is_some()) {
        // Neither do the slaves of a bond.
        only(LinkOperationalState::Enslaved)
    } else if is_master_kind(link) {
        // Some of the slaves may be offline.
        LinkOperationalStateRange {
            min: LinkOperationalState::DegradedCarrier,
            max: LinkOperationalState::Routable,
        }
    } else {
        LinkOperationalStateRange::default()
    }
}

pub fn link_required_family_for_online(link: &Link) -> AddressFamily {
    let network = link.network();
    if let Some(family) = network.as_ref().and_then(|n| n.required_family_for_online) {
        return family;
    }
    if network.is_some_and(|n| n.required_operstate_for_online.is_some()) {
        return AddressFamily::NO;
    }
    // The state that such an interface has to have at least says nothing about addresses, see above.
    if is_master_kind(link) {
        AddressFamily::YES
    } else {
        AddressFamily::NO
    }
}

pub fn link_ipv6_enabled(link: &Rc<Link>) -> bool {
    if !socket_ipv6_is_supported() || link.iftype == ARPHRD_CAN {
        return false;
    }
    let Some(network) = link.network() else {
        return false;
    };
    network.bond.is_none()
        && (link_ipv6ll_enabled(link) || network_has_static_ipv6_configurations(&network))
}

pub fn link_has_ipv6_connectivity(m: &Manager, link: &Rc<Link>) -> bool {
    match link_get_address_states(link).1 {
        LinkAddressState::Routable => true,
        // Most likely link-local. There may be a gateway nevertheless.
        LinkAddressState::Degraded => link_has_default_gateway(m, link, AF_INET6),
        LinkAddressState::Off => false,
    }
}

fn link_is_ready_to_configure_one(link: &Rc<Link>, allow_unmanaged: bool) -> bool {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured | LinkState::Unmanaged
    ) {
        return false;
    }
    let Some(network) = link.network() else {
        return allow_unmanaged;
    };
    if !network.configure_without_carrier
        && (link.set_flags_messages.get() > 0 || !link_has_carrier(link))
    {
        return false;
    }
    link.set_link_messages.get() == 0 && link.activated.get()
}

pub fn link_is_ready_to_configure(m: &Manager, link: &Rc<Link>, allow_unmanaged: bool) -> bool {
    check_ready_for_all_sr_iov_ports(m, link, allow_unmanaged, link_is_ready_to_configure_one)
}

pub fn link_is_ready_to_configure_by_name(m: &Manager, name: &str, allow_unmanaged: bool) -> bool {
    link_get_by_name(m, name)
        .is_ok_and(|link| link_is_ready_to_configure(m, &link, allow_unmanaged))
}

pub fn link_ntp_settings_clear(link: &Link) {
    *link.ntp.borrow_mut() = None;
}

pub fn link_dns_settings_clear(link: &Link) {
    *link.dns_settings.borrow_mut() = LinkDnsSettings::default();
}

/// `sd_dhcp_server_unref()` and the like, of what runs on the event loop and may still have to say goodbye.
fn link_free_servers(m: &mut Manager, link: &Rc<Link>) {
    for i in [
        link.dhcp_relay_interface.take(),
        link.dhcp_relay_interface_compat.take(),
    ]
    .into_iter()
    .flatten()
    {
        i.free(m);
    }
    if let Some(s) = link.dhcp_server.take() {
        s.free(m);
    }
    if let Some(l) = link.lldp_rx.take() {
        l.stop(m);
    }
    if let Some(l) = link.lldp_tx.take() {
        l.stop(m);
    }
}

fn link_free_engines(m: &mut Manager, link: &Rc<Link>) {
    link_free_servers(m, link);

    if let Some(c) = link.dhcp_client.take() {
        c.free(m);
    }
    *link.dhcp_lease.borrow_mut() = None;
    *link.dhcp4_6rd_tunnel_name.borrow_mut() = None;

    for acd in link.ipv4acd_by_address.take().into_values() {
        acd.free(m);
    }
    if let Some(ll) = link.ipv4ll.take() {
        ll.free(m);
    }

    if let Some(c) = link.dhcp6_client.take() {
        c.free(m);
    }
    *link.dhcp6_lease.borrow_mut() = None;

    if let Some(n) = link.ndisc.take() {
        n.free(m);
    }
    event_source_disable_unref(m.event_loop(), &link.ndisc_expire);
    ndisc_flush(m, link);

    if let Some(r) = link.radv.take() {
        r.free(m);
    }
}

pub fn link_get_by_index(m: &Manager, ifindex: i32) -> Result<Rc<Link>> {
    if ifindex <= 0 {
        return Err(Errno::EINVAL);
    }
    m.links_by_index.get(&ifindex).cloned().ok_or(Errno::ENODEV)
}

pub fn link_get_by_name(m: &Manager, ifname: &str) -> Result<Rc<Link>> {
    m.links_by_name.get(ifname).cloned().ok_or(Errno::ENODEV)
}

pub fn link_get_by_hw_addr(m: &Manager, hw_addr: &HwAddrData) -> Result<Rc<Link>> {
    m.links_by_hw_addr
        .get(hw_addr)
        .cloned()
        .ok_or(Errno::ENODEV)
}

pub fn link_get_master(m: &Manager, link: &Link) -> Result<Rc<Link>> {
    let master = link.master_ifindex.get();
    if master <= 0 || master == link.ifindex {
        return Err(Errno::ENODEV);
    }
    link_get_by_index(m, master)
}

pub fn link_set_state(m: &mut Manager, link: &Rc<Link>, state: LinkState) {
    if link.state.get() == state {
        return;
    }
    log_link_debug!(link, "State changed: {} -> {state}", link.state.get());
    link.state.set(state);

    let _ = link_send_changed(m, link, &["AdministrativeState"]);
    link_dirty(m, link);
}

/// `RET_GATHER()`: keeps the first error.
fn gather(ret: &mut Result, r: Result) {
    if ret.is_ok() {
        *ret = r;
    }
}

pub fn link_stop_engines(m: &mut Manager, link: &Rc<Link>, may_keep_dynamic: bool) -> Result {
    let mut ret = Ok(());
    let mut check = |r: Result, what: &str| {
        if let Err(e) = r {
            gather(
                &mut ret,
                Err(log_link_warning_errno!(link, e, "Could not {what}")),
            );
        }
    };

    let keep_dynamic = may_keep_dynamic
        && link.network().is_some_and(|n| {
            m.state.get() == ManagerState::Restarting
                || n.keep_configuration
                    .contains(KeepConfiguration::DYNAMIC_ON_STOP)
        });
    if !keep_dynamic {
        if let Some(c) = link.dhcp_client.borrow().clone() {
            c.stop(m);
        }
        if let Some(ll) = link.ipv4ll.borrow().clone() {
            ll.stop(m);
        }
        if let Some(c) = link.dhcp6_client.borrow().clone() {
            c.stop(m);
        }
        check(
            dhcp_pd_remove(m, link, false),
            "remove DHCPv6 PD addresses and routes",
        );
        check(ndisc_stop(m, link), "stop IPv6 Router Discovery");
        ndisc_flush(m, link);
    }

    if let Some(i) = link.dhcp_relay_interface.borrow().clone() {
        i.stop(m);
    }
    if let Some(i) = link.dhcp_relay_interface_compat.borrow().clone() {
        i.stop(m);
    }
    if let Some(s) = link.dhcp_server.borrow().clone() {
        s.stop(m);
    }
    if let Some(l) = link.lldp_rx.borrow().clone() {
        l.stop(m);
    }
    if let Some(l) = link.lldp_tx.borrow().clone() {
        l.stop(m);
    }
    check(ipv4acd_stop(m, link), "stop IPv4 ACD client");
    if let Some(r) = link.radv.borrow().clone() {
        r.stop(m);
    }
    ret
}

pub fn link_enter_failed(m: &mut Manager, link: &Rc<Link>) {
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return;
    }
    log_link_warning!(link, "Failed");
    link_set_state(m, link, LinkState::Failed);

    if link.automatic_reconfigure_ratelimit.borrow_mut().below() {
        log_link_info!(link, "Trying to reconfigure the interface.");
        if link_reconfigure(m, link, LinkReconfigurationFlag::UNCONDITIONALLY) == Ok(true) {
            return;
        }
    } else {
        log_link_warning!(
            link,
            "The interface entered the failed state frequently, refusing to reconfigure it automatically."
        );
    }
    let _ = link_stop_engines(m, link, false);
}

/// What is missing for the link to be configured, as a message.
#[expect(
    clippy::too_many_lines,
    reason = "the reasons come in the order of upstream's link_check_ready()"
)]
fn link_not_ready_reason(m: &Manager, link: &Rc<Link>) -> Option<String> {
    let Some(network) = link.network() else {
        return Some("link is unmanaged".into());
    };
    let missing = |s: &str| Some(s.to_owned());

    if !link.tc_configured.get() {
        return missing("traffic controls are not configured");
    }
    if link.set_link_messages.get() > 0 {
        return missing("link layer is configuring");
    }
    if !link.activated.get() {
        return missing("link is not activated");
    }
    if link.iftype == ARPHRD_CAN {
        return None;
    }

    for (configured, what) in [
        (
            &link.stacked_netdevs_created,
            "stacked netdevs are not created",
        ),
        (
            &link.static_addresses_configured,
            "static addresses are not configured",
        ),
        (
            &link.static_address_labels_configured,
            "static address labels are not configured",
        ),
        (
            &link.static_bridge_fdb_configured,
            "static bridge FDB entries are not configured",
        ),
        (
            &link.static_bridge_mdb_configured,
            "static bridge MDB entries are not configured",
        ),
        (
            &link.static_neighbors_configured,
            "static neighbors are not configured",
        ),
        (
            &link.static_neighbor_proxy_configured,
            "static neighbor proxy addresses are not configured",
        ),
        (
            &link.static_nexthops_configured,
            "static nexthops are not configured",
        ),
        (
            &link.static_routes_configured,
            "static routes are not configured",
        ),
        (
            &link.static_routing_policy_rules_configured,
            "static routing policy rules are not configured",
        ),
        (&link.sr_iov_configured, "SR-IOV is not configured"),
        (&link.bearer_configured, "Bearer has not been applied"),
    ] {
        if !configured.get() {
            return missing(what);
        }
    }

    // It is assigned only after the carrier is there.
    if !network.configure_without_carrier
        && link_ipv6ll_enabled(link)
        && link.ipv6ll_address.get().is_unspecified()
    {
        return missing("IPv6LL is not configured yet");
    }

    let mut has_static_address = false;
    for a in link.addresses() {
        if !matches!(
            a.source.get(),
            NetworkConfigSource::Static | NetworkConfigSource::ModemManager
        ) {
            continue;
        }
        if !address_is_ready(link, &a) {
            let address = in_addr_prefix_to_string(a.in_addr, a.prefixlen.get().into());
            return Some(format!("static address {address} is not ready"));
        }
        has_static_address = true;
    }
    // With an address there is no need to wait for the protocols.
    if has_static_address {
        return None;
    }

    let ipv4ll = link_ipv4ll_enabled(link);
    let (dhcp4, dhcp6) = (link_dhcp4_enabled(m, link), link_dhcp6_enabled(m, link));
    let (dhcp_pd, ndisc) = (link_dhcp_pd_is_enabled(link), link_ndisc_enabled(m, link));
    // IPv6AcceptRA= is enabled by default, also for interfaces that shall not wait for a carrier.
    if !ipv4ll && !dhcp4 && !dhcp6 && !dhcp_pd && (network.configure_without_carrier || !ndisc) {
        return None;
    }

    let ready = |source| link_check_addresses_ready(link, source);
    let ipv4ll_ready =
        ipv4ll && link.ipv4ll_address_configured.get() && ready(NetworkConfigSource::Ipv4LL);
    let dhcp4_ready = dhcp4 && link.dhcp4_configured.get() && ready(NetworkConfigSource::Dhcp4);
    let dhcp6_ready = dhcp6
        && link.dhcp6_configured.get()
        && (!network.dhcp6_use_address || ready(NetworkConfigSource::Dhcp6));
    let dhcp_pd_ready = dhcp_pd
        && link.dhcp_pd_configured.get()
        && (!network.dhcp_pd_assign || ready(NetworkConfigSource::DhcpPd));
    let ndisc_ready = ndisc
        && link.ndisc_configured.get()
        && (!network.ndisc_use_autonomous_prefix || ready(NetworkConfigSource::NDisc));

    // If the prefix comes from the interface itself, the protocol it comes with has to be ready as well.
    if dhcp_pd_is_uplink(m, link, link, false) {
        if dhcp4
            && network.dhcp_use_6rd
            && link
                .dhcp_lease
                .borrow()
                .as_ref()
                .is_some_and(|l| l.has_6rd())
        {
            if !link.dhcp4_configured.get() {
                return missing(
                    "DHCPv4 6rd prefix is assigned, but DHCPv4 protocol is not finished yet",
                );
            }
            if !dhcp_pd_ready {
                return missing(
                    "DHCPv4 is finished, but prefix acquired by DHCPv4-6rd is not assigned yet",
                );
            }
        }
        if dhcp6
            && network.dhcp6_use_pd_prefix
            && link
                .dhcp6_lease
                .borrow()
                .as_ref()
                .is_some_and(|l| l.has_pd_prefix())
        {
            if !link.dhcp6_configured.get() {
                return missing(
                    "DHCPv6 IA_PD prefix is assigned, but DHCPv6 protocol is not finished yet",
                );
            }
            if !dhcp_pd_ready {
                return missing(
                    "DHCPv6 is finished, but prefix acquired by DHCPv6 IA_PD is not assigned yet",
                );
            }
        }
    }

    if !ipv4ll_ready && !dhcp4_ready && !dhcp6_ready && !dhcp_pd_ready && !ndisc_ready {
        return missing("dynamic addressing protocols are enabled but none of them finished yet");
    }
    log_link_debug!(
        link,
        "link_check_ready(): IPv4LL:{} DHCPv4:{} DHCPv6:{} DHCP-PD:{} NDisc:{}",
        yes_no(ipv4ll_ready),
        yes_no(dhcp4_ready),
        yes_no(dhcp6_ready),
        yes_no(dhcp_pd_ready),
        yes_no(ndisc_ready)
    );
    None
}

pub fn link_check_ready(m: &mut Manager, link: &Rc<Link>) {
    let state = link.state.get();
    if state == LinkState::Configured {
        return;
    }
    if state != LinkState::Configuring {
        log_link_debug!(link, "link_check_ready(): link is in {state} state.");
        return;
    }
    match link_not_ready_reason(m, link) {
        Some(reason) => log_link_debug!(link, "link_check_ready(): {reason}."),
        None => link_set_state(m, link, LinkState::Configured),
    }
}

fn link_request_static_configs(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_request_static_addresses(m, link)?;
    link_request_static_address_labels(m, link)?;
    link_request_static_bridge_fdb(m, link)?;
    link_request_static_bridge_mdb(m, link)?;
    link_request_static_neighbors(m, link)?;
    link_request_static_neighbor_proxy_addresses(m, link)?;
    link_request_static_nexthops(m, link, false)?;
    link_request_static_routes(m, link, false)?;
    link_request_static_routing_policy_rules(m, link)
}

pub fn link_request_stacked_netdevs(
    m: &mut Manager,
    link: &Rc<Link>,
    address_type: Option<NetDevLocalAddressType>,
) -> Result {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }
    let Some(network) = link.network() else {
        return Ok(());
    };

    link.stacked_netdevs_created.set(false);
    for netdev in network.stacked_netdevs.values() {
        if netdev_needs_reconfigure(netdev, address_type) {
            link_request_stacked_netdev(m, link, netdev)?;
        }
    }
    if link.create_stacked_netdev_messages.get() == 0 {
        link.stacked_netdevs_created.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn link_acquire_dynamic_ipv6_conf(m: &mut Manager, link: &Rc<Link>) -> Result {
    radv_start(m, link).map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to start IPv6 Router Advertisement engine")
    })?;
    ndisc_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start IPv6 Router Discovery"))?;
    dhcp6_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCPv6 client"))?;
    Ok(())
}

fn link_acquire_dynamic_ipv4_conf(m: &mut Manager, link: &Rc<Link>) -> Result {
    let ipv4ll = link.ipv4ll.borrow().clone();
    if link.dhcp_client.borrow().is_some() {
        dhcp4_start(m, link)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCPv4 client"))?;
        log_link_debug!(link, "Acquiring DHCPv4 lease.");
    } else if let Some(ll) = ipv4ll {
        if let Some(IpAddr::V4(address)) = link.network().and_then(|n| n.ipv4ll_start_address) {
            ll.set_address(m, address).map_err(|e| {
                log_link_warning_errno!(link, e, "Could not set IPv4 link-local start address")
            })?;
        }
        let started = ipv4ll_start(m, link).map_err(|e| {
            log_link_warning_errno!(link, e, "Could not acquire IPv4 link-local address")
        })?;
        if started {
            log_link_debug!(link, "Acquiring IPv4 link-local address.");
        }
    }

    link_start_dhcp_relay(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not start DHCP relay agent"))?;
    link_start_dhcp4_server(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not start DHCP server"))?;
    ipv4acd_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not start IPv4 ACD client"))
}

fn link_acquire_dynamic_conf(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_acquire_dynamic_ipv4_conf(m, link)?;
    if !link.ipv6ll_address.get().is_unspecified() {
        link_acquire_dynamic_ipv6_conf(m, link)?;
    }

    if !link_radv_enabled(link) || !link.network().is_some_and(|n| n.dhcp_pd_announce) {
        // This needs no IPv6LL address, but RADV to be there if the prefix is to be announced: then radv_start() does it.
        dhcp_request_prefix_delegation(m, link).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to request DHCP delegated subnet prefix")
        })?;
    }

    if let Some(l) = link.lldp_tx.borrow().clone() {
        l.start(m)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to start LLDP transmission"))?;
    }
    if let Some(l) = link.lldp_rx.borrow().clone() {
        l.start(m)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to start LLDP client"))?;
    }
    Ok(())
}

pub fn link_ipv6ll_gained(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_info!(link, "Gained IPv6LL");
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }
    link_acquire_dynamic_ipv6_conf(m, link)?;
    link_request_stacked_netdevs(m, link, Some(NetDevLocalAddressType::Ipv6LL))?;
    link_check_ready(m, link);
    Ok(())
}

pub fn link_ipv6ll_lost(
    m: &mut Manager,
    link: &Rc<Link>,
    dropped_ipv6ll: Ipv6Addr,
    has_replacement: bool,
) -> Result {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }
    log_link_info!(
        link,
        "Lost IPv6LL address {dropped_ipv6ll}{}.",
        if has_replacement {
            ", switching to alternate IPv6LL source"
        } else {
            ""
        }
    );

    let mut ret = Ok(());
    let mut check = |r: Result, what: &str| {
        if let Err(e) = r {
            gather(
                &mut ret,
                Err(log_link_warning_errno!(link, e, "Could not {what}")),
            );
        }
    };
    if let Some(c) = link.dhcp6_client.borrow().clone() {
        c.stop(m);
    }
    // Only DHCPv6 has to be restarted to use the other address. NDisc and RADV switch in link_ipv6ll_gained() and keep
    // what they know, hence link.ndisc_configured stays as it is.
    if has_replacement {
        return ret;
    }

    check(ndisc_stop(m, link), "stop IPv6 Router Discovery");
    link.ndisc_configured.set(false);
    ndisc_flush(m, link);
    if let Some(r) = link.radv.borrow().clone() {
        r.stop(m);
    }
    check(
        link_request_stacked_netdevs(m, link, Some(NetDevLocalAddressType::Ipv6LL)),
        "reconfigure stacked netdevs after IPv6LL loss",
    );
    ret
}

fn values(map: &RefCell<IndexMap<i32, Rc<Link>>>) -> Vec<Rc<Link>> {
    map.borrow().values().cloned().collect()
}

/// Brings the interface up if one that it is bound to has a carrier, and down if none has.
pub fn link_handle_bound_to_list(m: &mut Manager, link: &Rc<Link>) -> Result {
    let bound_to = values(&link.bound_to_links);
    if bound_to.is_empty() {
        return Ok(());
    }
    let required_up = bound_to.iter().any(|l| link_has_carrier(l));
    if required_up == link_is_up(link) {
        Ok(())
    } else {
        link_request_to_bring_up_or_down(m, link, required_up)
    }
}

fn link_handle_bound_by_list(m: &mut Manager, link: &Rc<Link>) -> Result {
    values(&link.bound_by_links)
        .iter()
        .try_for_each(|l| link_handle_bound_to_list(m, l))
}

type LinksByIndex = RefCell<IndexMap<i32, Rc<Link>>>;

fn link_put_carrier(
    m: &mut Manager,
    link: &Rc<Link>,
    carrier: &Rc<Link>,
    map: fn(&Link) -> &LinksByIndex,
) {
    if Rc::ptr_eq(link, carrier) || map(link).borrow().contains_key(&carrier.ifindex) {
        return;
    }
    map(link)
        .borrow_mut()
        .insert(carrier.ifindex, Rc::clone(carrier));
    link_dirty(m, link);
}

fn link_new_bound_by_list(m: &mut Manager, link: &Rc<Link>) {
    for carrier in m.links() {
        if carrier
            .network()
            .is_some_and(|n| strv_fnmatch(&n.bind_carrier, &link.ifname()))
        {
            link_put_carrier(m, link, &carrier, |l| &l.bound_by_links);
        }
    }
    for carrier in values(&link.bound_by_links) {
        link_put_carrier(m, &carrier, link, |l| &l.bound_to_links);
    }
}

fn link_new_bound_to_list(m: &mut Manager, link: &Rc<Link>) {
    let Some(network) = link.network() else {
        return;
    };
    if network.bind_carrier.is_empty() {
        return;
    }
    for carrier in m.links() {
        if strv_fnmatch(&network.bind_carrier, &carrier.ifname()) {
            link_put_carrier(m, link, &carrier, |l| &l.bound_to_links);
        }
    }
    for carrier in values(&link.bound_to_links) {
        link_put_carrier(m, &carrier, link, |l| &l.bound_by_links);
    }
}

fn link_free_bound_to_list(m: &mut Manager, link: &Rc<Link>) {
    let bound_to = link.bound_to_links.take();
    for l in bound_to.values() {
        if l.bound_by_links
            .borrow_mut()
            .shift_remove(&link.ifindex)
            .is_some()
        {
            link_dirty(m, l);
        }
    }
    if !bound_to.is_empty() {
        link_dirty(m, link);
    }
}

fn link_free_bound_by_list(m: &mut Manager, link: &Rc<Link>) {
    let bound_by = link.bound_by_links.take();
    for l in bound_by.values() {
        if l.bound_to_links
            .borrow_mut()
            .shift_remove(&link.ifindex)
            .is_some()
        {
            link_dirty(m, l);
            let _ = link_handle_bound_to_list(m, l);
        }
    }
    if !bound_by.is_empty() {
        link_dirty(m, link);
    }
}

pub fn link_append_to_master(m: &Manager, link: &Rc<Link>) {
    // The master may not have been announced yet.
    if let Ok(master) = link_get_master(m, link) {
        master
            .slaves
            .borrow_mut()
            .entry(link.ifindex)
            .or_insert_with(|| Rc::clone(link));
    }
}

fn link_drop_from_master(m: &Manager, link: &Rc<Link>) {
    if let Ok(master) = link_get_master(m, link) {
        master.slaves.borrow_mut().shift_remove(&link.ifindex);
    }
}

pub fn link_drop_requests(
    m: &mut Manager,
    link: &Rc<Link>,
    source: Option<NetworkConfigSource>,
) -> Result {
    // If the interface is gone, all of them are dropped at once.
    if source.is_some() && link.state.get() == LinkState::Linger {
        return Ok(());
    }
    let other_source =
        |s: &Cell<NetworkConfigSource>| source.is_some_and(|source| s.get() != source);

    let mut ret = Ok(());
    for req in m.request_queue.list() {
        if !req.link().is_some_and(|l| Rc::ptr_eq(l, link)) {
            continue;
        }
        // The kernel was asked already, but has not replied: what it is configuring has to be removed. What we know that it
        // has is dropped later, by link_drop_unmanaged_addresses() and the like.
        let remove = req.waiting_reply() && link.state.get() != LinkState::Linger;

        match &req.object {
            RequestObject::Address(address) => {
                if other_source(&address.source) {
                    continue;
                }
                if address_get(link, address).is_none() {
                    if remove {
                        gather(&mut ret, address_remove(m, address, link));
                    } else {
                        ipv4acd_detach(m, link, address);
                    }
                }
            }
            RequestObject::Neighbor(neighbor) => {
                if other_source(&neighbor.source) {
                    continue;
                }
                if remove && neighbor_get(link, neighbor).is_none() {
                    gather(&mut ret, neighbor_remove(m, neighbor, link));
                }
            }
            RequestObject::NextHop(nexthop) => {
                if other_source(&nexthop.source) {
                    continue;
                }
                if remove && nexthop_get_by_id(m, nexthop.id).is_none() {
                    gather(&mut ret, nexthop_remove(m, nexthop));
                }
            }
            RequestObject::Route(route) => {
                if other_source(&route.source) {
                    continue;
                }
                if remove && route_get(m, route).is_none() {
                    gather(&mut ret, route_remove(m, route));
                }
            }
            _ if source.is_some() => continue,
            _ => {}
        }
        request_detach(m, &req);
    }
    ret
}

/// Forgets about the link. Callbacks of requests that are under way may still have it, they see that it is in the state `Linger`.
fn link_drop(m: &mut Manager, link: &Rc<Link>) {
    let notify = link_has_local_lease_domain(link);

    link_set_state(m, link, LinkState::Linger);

    let _ = link_drop_requests(m, link, None);
    link_free_bound_to_list(m, link);
    link_free_bound_by_list(m, link);
    link_clear_sr_iov_ifindices(m, link);
    link_drop_from_master(m, link);

    if !link.state_file.is_empty() {
        let _ = std::fs::remove_file(&link.state_file);
    }
    link_clean(m, link);

    let is_this = |l: &Rc<Link>| Rc::ptr_eq(l, link);
    let names = link.alternative_names.borrow().clone();
    for name in names.iter().map(String::as_str).chain([&*link.ifname()]) {
        if m.links_by_name.get(name).is_some_and(is_this) {
            m.links_by_name.remove(name);
        }
    }
    // The master of a bond and its slaves have the same address.
    let hw_addr = link.hw_addr.borrow().clone();
    if m.links_by_hw_addr.get(&hw_addr).is_some_and(is_this) {
        m.links_by_hw_addr.remove(&hw_addr);
    }
    m.links_by_index.shift_remove(&link.ifindex);

    if notify {
        let _ = manager_notify_hook_filters(m);
    }
    link_free(m, link);
}

/// `link_free()`. The engines have callbacks that hold the link, which would keep each other forever.
pub fn link_free(m: &mut Manager, link: &Rc<Link>) {
    link_clear_sysctl_shadows(m, link);

    // First these, so that freeing the engines removes nothing from the interface.
    link.neighbors_set.take();
    link.addresses_set.take();
    link.qdiscs_set.take();
    link.tclasses_set.take();
    link.dhcp_pd_prefixes.take();
    link_free_engines(m, link);

    link.bound_to_links.take();
    link.bound_by_links.take();
    link.slaves.take();
    link.dev.take();
    link.network_cell.take();
    link.netdev_cell.take();
    event_source_disable_unref(m.event_loop(), &link.carrier_lost_timer);
    event_source_disable_unref(m.event_loop(), &link.ipv6_mtu_wait_synced_event_source);
}

fn link_drop_unmanaged_config(m: &mut Manager, link: &Rc<Link>) -> Result {
    let mut r = link_drop_unmanaged_routes(m, link);
    gather(&mut r, link_drop_unmanaged_nexthops(m, link));
    gather(&mut r, link_drop_unmanaged_addresses(m, link));
    gather(&mut r, link_drop_unmanaged_neighbors(m, link));
    gather(&mut r, link_drop_unmanaged_routing_policy_rules(m, link));
    r
}

fn link_drop_static_config(m: &mut Manager, link: &Rc<Link>) -> Result {
    let mut r = link_drop_static_routes(m, link);
    gather(&mut r, link_drop_static_nexthops(m, link));
    gather(&mut r, link_drop_static_addresses(m, link));
    gather(&mut r, link_drop_static_neighbors(m, link));
    gather(&mut r, link_drop_static_routing_policy_rules(m, link));
    r
}

/// Drops what the new .network file does not want anymore, e.g. the DHCP lease if DHCP= is off now, and keeps the rest.
fn link_drop_dynamic_config(m: &mut Manager, link: &Rc<Link>, old: Option<&Rc<Network>>) -> Result {
    let mut r = link_drop_ndisc_config(m, link, old);
    // Before the prefixes of DHCP-PD.
    gather(&mut r, link_drop_radv_config(m, link, old));
    // Before the DHCPv4 client.
    gather(&mut r, link_drop_ipv4ll_config(m, link, old));
    gather(&mut r, link_drop_dhcp4_config(m, link, old));
    gather(&mut r, link_drop_dhcp6_config(m, link, old));
    gather(&mut r, link_drop_dhcp_pd_config(m, link, old));
    link_free_servers(m, link);

    // Something else may be wanted from a lease that is kept, e.g. its DNS servers. That is not there yet.
    link.ipv4ll_address_configured.set(false);
    link.dhcp4_configured.set(false);
    link.dhcp6_configured.set(false);
    link.dhcp_pd_configured.set(false);
    link.ndisc_configured.set(false);
    r
}

fn link_configure(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_set_state(m, link, LinkState::Configuring);

    link_drop_unmanaged_config(m, link)?;
    link_new_bound_to_list(m, link);
    link_request_traffic_control(m, link)?;
    link_configure_mtu(m, link)?;

    if link.iftype == ARPHRD_CAN {
        link_request_to_set_can(m, link)?;
        return link_request_to_activate(m, link);
    }

    link_request_sr_iov_vfs(m, link)?;
    link_set_sysctl(m, link)?;
    link_request_to_set_mac(m, link, true)?;
    link_request_to_set_ipoib(m, link)?;
    link_request_to_set_flags(m, link)?;
    link_request_to_set_group(m, link)?;
    link_request_to_set_addrgen_mode(m, link)?;
    link_request_to_set_master(m, link)?;
    link_request_stacked_netdevs(m, link, None)?;
    link_request_to_set_bond(m, link)?;
    link_request_to_set_bridge(m, link)?;
    link_request_to_set_bridge_vlan(m, link)?;
    link_request_to_activate(m, link)?;

    ipv4ll_configure(m, link)?;
    link_request_dhcp4_client(m, link)?;
    link_request_dhcp6_client(m, link)?;
    link_request_ndisc(m, link)?;
    link_request_dhcp_relay(m, link)?;
    link_request_dhcp_server(m, link)?;
    link_request_radv(m, link)?;
    link_lldp_rx_configure(m, link)?;
    link_lldp_tx_configure(m, link)?;
    link_request_static_configs(m, link)?;
    link_modem_reconfigure(m, link)?;

    if link_has_carrier(link) {
        link_acquire_dynamic_conf(m, link)
    } else {
        Ok(())
    }
}

/// `ENOENT` if no file matches, or the interface shall not be managed.
fn link_get_network(m: &Manager, link: &Rc<Link>) -> Result<Rc<Network>> {
    let dev = link.dev.borrow().clone();
    let (hw_addr, permanent_hw_addr) = (
        link.hw_addr.borrow().clone(),
        link.permanent_hw_addr.borrow().clone(),
    );
    let (driver, ssid, bssid) = (
        link.driver.borrow().clone(),
        link.ssid.borrow().clone(),
        link.bssid.get(),
    );
    let (ifname, alternative_names) = (link.ifname(), link.alternative_names.borrow().clone());
    let target = NetMatchTarget {
        device: dev.as_ref(),
        hw_addr: Some(&hw_addr),
        permanent_hw_addr: Some(&permanent_hw_addr),
        driver: driver.as_deref(),
        iftype: link.iftype,
        kind: link.kind.as_deref(),
        ifname: Some(&ifname),
        alternative_names: &alternative_names,
        wlan_iftype: Some(link.wlan_iftype.get()),
        ssid: ssid.as_deref(),
        bssid: Some(&bssid),
    };

    for network in m.networks.values() {
        if !net_match_config(&network.match_, &target) {
            continue;
        }
        let warn = !network.match_.ifname.is_empty()
            && dev
                .as_ref()
                .is_some_and(|d| d.sysattr_u8("name_assign_type", 0) == Ok(NET_NAME_ENUM));
        log_link_full!(
            link,
            if warn { LOG_WARNING } else { LOG_DEBUG },
            "Found matching .network file{}: {}",
            if warn {
                ", based on potentially unpredictable interface name"
            } else {
                ""
            },
            network.filename
        );
        return if network.unmanaged {
            Err(Errno::ENOENT)
        } else {
            Ok(Rc::clone(network))
        };
    }
    log_link_debug!(link, "No matching .network found.");
    Err(Errno::ENOENT)
}

fn link_enter_unmanaged(m: &mut Manager, link: &Rc<Link>) {
    if link.state.get() == LinkState::Unmanaged {
        return;
    }
    let notify = link_has_local_lease_domain(link);
    log_link_full!(
        link,
        if link.state.get() == LinkState::Initialized {
            LOG_DEBUG
        } else {
            LOG_INFO
        },
        "Unmanaging interface."
    );

    let _ = link_stop_engines(m, link, false);
    let _ = link_drop_requests(m, link, None);
    let _ = link_drop_static_config(m, link);

    // This depends on the .network file. bound_by does on those of others, which still have to be told about the carrier.
    link_free_bound_to_list(m, link);
    link_free_engines(m, link);

    link.network_cell.take();
    link_set_state(m, link, LinkState::Unmanaged);

    if notify {
        let _ = manager_notify_hook_filters(m);
    }
}

fn link_managed_by_us(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    let Some(dev) = link.dev.borrow().clone() else {
        return Ok(true);
    };
    let s = match dev.property_value("ID_NET_MANAGED_BY") {
        Err(Errno::ENOENT) => return Ok(true),
        Err(e) => {
            return Err(log_link_warning_errno!(
                link,
                e,
                "Failed to get ID_NET_MANAGED_BY udev property"
            ));
        }
        Ok(s) => s,
    };
    if s == "io.systemd.Network" {
        return Ok(true);
    }
    if link.state.get() != LinkState::Unmanaged {
        log_link_debug!(
            link,
            "Interface is requested to be managed by '{s}', unmanaging the interface."
        );
        link_set_state(m, link, LinkState::Unmanaged);
    }
    Ok(false)
}

pub fn link_reconfigure_impl(
    m: &mut Manager,
    link: &Rc<Link>,
    flags: LinkReconfigurationFlag,
) -> Result<bool> {
    link_assign_netdev(m, link);

    if m.state.get() != ManagerState::Running
        || matches!(link.state.get(), LinkState::Pending | LinkState::Linger)
        || !link_managed_by_us(m, link)?
    {
        return Ok(false);
    }

    let network = match link_get_network(m, link) {
        Err(Errno::ENOENT) => {
            link_enter_unmanaged(m, link);
            return Ok(false);
        }
        r => r?,
    };
    let old = link.network();
    if old.as_ref().is_some_and(|o| Rc::ptr_eq(o, &network))
        && !flags.contains(LinkReconfigurationFlag::UNCONDITIONALLY)
    {
        return Ok(false);
    }

    let dropins = match network.dropins.join(", ") {
        s if s.is_empty() => s,
        s => format!(" (dropins: {s})"),
    };
    let verb = if old.is_some() {
        "Reconfiguring"
    } else {
        "Configuring"
    };
    log_link_info!(link, "{verb} with {}{dropins}.", network.filename);

    link_drop_requests(m, link, None)?;

    // See link_enter_unmanaged().
    link_free_bound_to_list(m, link);

    *link.network_cell.borrow_mut() = Some(Rc::clone(&network));

    if network
        .keep_configuration
        .contains(KeepConfiguration::DYNAMIC)
        || !flags.contains(LinkReconfigurationFlag::CLEANLY)
    {
        // `networkctl reconfigure` has to be safe if the file says to keep what is dynamic, even when it asks for a clean start.
        link_drop_dynamic_config(m, link, old.as_ref())?;
    } else {
        link_stop_engines(m, link, false)?;
        link_free_engines(m, link);
    }

    link_update_operstate(m, link, true);
    link_dirty(m, link);

    link_set_state(m, link, LinkState::Initialized);
    link.activated.set(false);

    link_configure(m, link)?;
    Ok(true)
}

pub fn link_reconfigure_full(
    m: &mut Manager,
    link: &Rc<Link>,
    flags: LinkReconfigurationFlag,
    reply: Option<ReloadReply>,
    counter: Option<&Counter>,
) -> Result<bool> {
    // In the first two states link_reconfigure_impl() is going to be called anyway.
    if matches!(
        link.state.get(),
        LinkState::Pending | LinkState::Initialized | LinkState::Linger
    ) {
        return Ok(false);
    }

    let (l, c) = (Rc::clone(link), counter.cloned());
    let handler = move |m: &mut Manager, message: &mut Message| {
        let r = link_reconfigure_handler(m, message, &l, flags);
        if let Some(c) = &c {
            c.decrement();
        }
        if c.as_ref().is_none_or(|c| c.get() == 0) {
            // First the state files: systemd-networkd-wait-online might take an old one for the new state otherwise, if it
            // is run right after `networkctl reload`.
            let _ = manager_clean_all(m);
            if let Some(reply) = &reply {
                reply(m, Ok(()));
            }
        }
        r
    };
    let sent = m.rtnl().and_then(|rtnl| {
        let mut req = Message::new_link(&rtnl, RTM_GETLINK, link.ifindex)?;
        rtnl.call_async(&mut req, Rc::new(handler), 0, "link_reconfigure_full")
    });
    if let Err(e) = sent {
        log_link_warning_errno!(link, e, "Failed to reconfigure interface");
        link_enter_failed(m, link);
        return Err(e);
    }
    if let Some(c) = counter {
        c.increment();
    }
    if link.state.get() == LinkState::Failed {
        link_set_state(m, link, LinkState::Initialized);
    }
    Ok(true)
}

fn link_reconfigure_handler(
    m: &mut Manager,
    message: &mut Message,
    link: &Rc<Link>,
    flags: LinkReconfigurationFlag,
) -> Result {
    if link_getlink_handler_internal(m, message, link, "Failed to update link state")?
        && link_reconfigure_impl(m, link, flags).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

pub fn link_reconfigure(
    m: &mut Manager,
    link: &Rc<Link>,
    flags: LinkReconfigurationFlag,
) -> Result<bool> {
    link_reconfigure_full(m, link, flags, None, None)
}

fn link_initialized_and_synced(m: &mut Manager, link: &Rc<Link>) -> Result {
    if link.state.get() == LinkState::Pending {
        log_link_debug!(link, "Link state is up-to-date");
        link_set_state(m, link, LinkState::Initialized);
        link_new_bound_by_list(m, link);
        link_handle_bound_by_list(m, link)?;
    }
    link_reconfigure_impl(m, link, LinkReconfigurationFlag::empty()).map(drop)
}

fn link_initialized_handler(m: &mut Manager, message: &mut Message, link: &Rc<Link>) -> Result {
    if link_getlink_handler_internal(
        m,
        message,
        link,
        "Failed to wait for the interface to be initialized",
    )? && link_initialized_and_synced(m, link).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

fn link_initialized(m: &mut Manager, link: &Rc<Link>, device: &Device) -> Result {
    // The new object may have another name and other properties.
    *link.dev.borrow_mut() = Some(device.clone());

    if !link_managed_by_us(m, link)? {
        return Ok(());
    }

    if let Some(c) = &*link.dhcp_client.borrow() {
        c.attach_device(Some(device.clone()));
    }
    if let Some(c) = &*link.dhcp6_client.borrow() {
        c.attach_device(Some(device.clone()));
    }
    if let Err(e) = link_set_sr_iov_ifindices(m, link) {
        log_link_warning_errno!(link, e, "Failed to manage SR-IOV PF and VF ports, ignoring");
    }

    if link.state.get() != LinkState::Pending {
        return link_reconfigure(m, link, LinkReconfigurationFlag::empty()).map(drop);
    }
    log_link_debug!(link, "udev initialized link");

    // There may be notifications about the link that were not processed yet. Once there is a reply, there are none.
    link_call_getlink(m, link, link_initialized_handler)
}

pub fn link_check_initialized(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !udev_available() {
        return link_initialized_and_synced(m, link);
    }
    let device = match Device::new_from_ifindex(link.ifindex) {
        Ok(d) => d,
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "Could not find device, waiting for device initialization"
            );
            return Ok(());
        }
    };
    let processed = device.is_processed().map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Could not determine whether the device is processed by udevd"
        )
    })?;
    if !processed {
        log_link_debug!(link, "link pending udev initialization...");
        return Ok(());
    }
    let renaming = device.is_renaming().map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to determine the device is being renamed")
    })?;
    if renaming {
        log_link_debug!(link, "Interface is being renamed, pending initialization.");
        return Ok(());
    }
    link_initialized(m, link, &device)
}

pub fn manager_udev_process_link(m: &mut Manager, device: &Device, action: DeviceAction) -> Result {
    let ifindex = device
        .ifindex()
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to get ifindex"))?;
    let link = match link_get_by_index(m, ifindex) {
        Ok(link) => link,
        Err(e) => {
            // The kernel's notification may come later.
            log_device_debug_errno!(
                device,
                e,
                "Failed to get link from ifindex {ifindex}, ignoring"
            );
            return Ok(());
        }
    };

    if action == DeviceAction::Remove {
        // The link itself goes when rtnetlink says so.
        *link.dev.borrow_mut() = None;
        return Ok(());
    }

    let renaming = device.is_renaming().map_err(|e| {
        log_device_debug_errno!(
            device,
            e,
            "Failed to determine if the device is renaming or not"
        )
    })?;
    if renaming {
        log_device_debug!(
            device,
            "Device is renaming, waiting for the interface to be renamed."
        );
        return Ok(());
    }

    if link_initialized(m, &link, device).is_err() {
        link_enter_failed(m, &link);
    }
    Ok(())
}

fn link_carrier_gained(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_info!(link, "Gained carrier");
    event_source_disable(m.event_loop(), &link.carrier_lost_timer);

    // This is about the files of others, not about that of this link.
    link_handle_bound_by_list(m, link)?;

    // Another SSID may be another network, so the DHCP client and so on have to begin anew. If there was none before, the
    // file that applies may be known already. For other interfaces there is no way to tell, both are missing then.
    let mut flags = LinkReconfigurationFlag::empty();
    let previous_ssid = link.previous_ssid.take();
    if previous_ssid.is_some() && previous_ssid != *link.ssid.borrow() {
        flags = LinkReconfigurationFlag::UNCONDITIONALLY | LinkReconfigurationFlag::CLEANLY;
    }

    // An access point has its SSID only now, and there may be a file that matches on it.
    if matches!(
        link.wlan_iftype.get(),
        Nl80211Iftype::Ap | Nl80211Iftype::P2pGo
    ) {
        link_get_wlan_interface(m, link)?;
    }

    if link_reconfigure_impl(m, link, flags)? || link.iftype == ARPHRD_CAN {
        return Ok(());
    }
    if matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        link_acquire_dynamic_conf(m, link)?;
        link_request_static_configs(m, link)?;
    }
    Ok(())
}

fn link_carrier_lost_impl(m: &mut Manager, link: &Rc<Link>) -> Result {
    link.previous_ssid.take();

    let mut ret = link_handle_bound_by_list(m, link);
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) || link.network().is_none()
    {
        return ret;
    }
    gather(&mut ret, link_stop_engines(m, link, false));
    gather(&mut ret, link_drop_static_config(m, link));
    ret
}

fn link_carrier_lost_handler(link: &Rc<Link>, m: &mut Manager) -> Result {
    if let Err(e) = link_carrier_lost_impl(m, link) {
        log_link_warning_errno!(link, e, "Failed to process carrier lost event");
        link_enter_failed(m, link);
    }
    Ok(())
}

/// How long the loss is ignored.
fn ignore_carrier_loss_usec(link: &Link) -> Usec {
    let Some(network) = link.network().filter(|_| link.iftype != ARPHRD_CAN) else {
        return 0;
    };
    if network.ignore_carrier_loss_set {
        return network.ignore_carrier_loss_usec;
    }
    if network.bond.is_some() && link.wlan_iftype.get() != Nl80211Iftype::Unspecified {
        // Enslaving a wlan interface to a bond disconnects it from the access point.
        // https://github.com/systemd/systemd/issues/19832
        return 3 * USEC_PER_SEC;
    }
    if network.dhcp_use_mtu
        && let Some(lease) = &*link.dhcp_lease.borrow()
        && lease
            .get_mtu()
            .is_ok_and(|mtu| u32::from(mtu) != link.original_mtu.get())
    {
        // Some drivers reset the interface when the MTU is changed. With the one from the lease this would never end.
        // https://github.com/systemd/systemd/issues/18738
        return 5 * USEC_PER_SEC;
    }
    network.ignore_carrier_loss_usec
}

fn link_carrier_lost(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_info!(link, "Lost carrier");
    match ignore_carrier_loss_usec(link) {
        USEC_INFINITY => Ok(()),
        0 => link_carrier_lost_impl(m, link),
        usec => event_reset_time_relative(
            m.event_loop(),
            &link.carrier_lost_timer,
            libc::CLOCK_BOOTTIME,
            usec,
            0,
            weak_handler(link, link_carrier_lost_handler),
            0,
            "link-carrier-loss",
        )
        .map(drop),
    }
}

fn link_admin_state_up(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_info!(link, "Link UP");
    let Some(network) = link.network() else {
        return Ok(());
    };

    if link.activated.get() && network.activation_policy == Some(ActivationPolicy::AlwaysDown) {
        log_link_info!(
            link,
            "Activation policy is \"always-down\", forcing link down."
        );
        return link_request_to_bring_up_or_down(m, link, false);
    }
    // The kernel resets it when the interface goes up.
    let _ = link_set_ipv6_mtu(m, link, LOG_INFO);
    Ok(())
}

fn link_admin_state_down(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_info!(link, "Link DOWN");
    link_forget_nexthops(m, link);
    link_forget_routes(m, link);

    let Some(network) = link.network() else {
        return Ok(());
    };
    if link.activated.get() && network.activation_policy == Some(ActivationPolicy::AlwaysUp) {
        log_link_info!(link, "Activation policy is \"always-up\", forcing link up.");
        return link_request_to_bring_up_or_down(m, link, true);
    }
    Ok(())
}

fn link_is_enslaved(link: &Link) -> bool {
    link.flags.get() & IFF_SLAVE != 0 || link.master_ifindex.get() > 0
}

/// carrier state: off, no-carrier, dormant, degraded-carrier, carrier, enslaved. The first four and address state "off" give the
/// operational state of the same name, except that a degraded carrier is outranked by an address.
fn operational_state(carrier: LinkCarrierState, address: LinkAddressState) -> LinkOperationalState {
    use {LinkAddressState as A, LinkCarrierState as C, LinkOperationalState as O};
    match (carrier, address) {
        (C::DegradedCarrier | C::Carrier | C::Enslaved, A::Routable) => O::Routable,
        (C::DegradedCarrier | C::Carrier, A::Degraded) => O::Degraded,
        (carrier, _) => carrier.into(),
    }
}

fn online_state(
    link: &Link,
    operstate: LinkOperationalState,
    ipv4: LinkAddressState,
    ipv6: LinkAddressState,
) -> Option<LinkOnlineState> {
    if link.network()?.required_for_online == Some(false) {
        return None;
    }
    let range = link_required_operstate_for_online(link);
    if !range.contains(operstate) {
        return Some(LinkOnlineState::Offline);
    }

    let family = link_required_family_for_online(link);
    let below = |state| {
        (family.contains(AddressFamily::IPV4) && ipv4 < state)
            || (family.contains(AddressFamily::IPV6) && ipv6 < state)
    };
    let offline = (range.min >= LinkOperationalState::Degraded
        && below(LinkAddressState::Degraded))
        || (range.min >= LinkOperationalState::Routable && below(LinkAddressState::Routable));
    Some(if offline {
        LinkOnlineState::Offline
    } else {
        LinkOnlineState::Online
    })
}

pub fn link_update_operstate(m: &mut Manager, link: &Rc<Link>, also_update_master: bool) {
    let mut carrier_state = if link.kernel_operstate.get() == IF_OPER_DORMANT {
        LinkCarrierState::Dormant
    } else if link_has_carrier(link) {
        if link_is_enslaved(link) {
            LinkCarrierState::Enslaved
        } else {
            LinkCarrierState::Carrier
        }
    } else if link_is_up(link) {
        LinkCarrierState::NoCarrier
    } else {
        LinkCarrierState::Off
    };
    if carrier_state >= LinkCarrierState::Carrier {
        for slave in values(&link.slaves) {
            link_update_operstate(m, &slave, false);
            if slave.carrier_state.get() < Some(LinkCarrierState::Carrier) {
                carrier_state = LinkCarrierState::DegradedCarrier;
            }
        }
    }

    let (ipv4_address_state, ipv6_address_state, address_state) = link_get_address_states(link);
    let operstate = operational_state(carrier_state, address_state);
    let online_state = online_state(link, operstate, ipv4_address_state, ipv6_address_state);

    fn update<T>(cell: &Cell<T>, new: T, name: &'static str, changed: &mut Vec<&'static str>)
    where
        T: Copy + PartialEq,
    {
        if cell.get() != new {
            cell.set(new);
            changed.push(name);
        }
    }
    let mut changed = Vec::new();
    update(
        &link.carrier_state,
        Some(carrier_state),
        "CarrierState",
        &mut changed,
    );
    update(
        &link.address_state,
        address_state,
        "AddressState",
        &mut changed,
    );
    update(
        &link.ipv4_address_state,
        ipv4_address_state,
        "IPv4AddressState",
        &mut changed,
    );
    update(
        &link.ipv6_address_state,
        ipv6_address_state,
        "IPv6AddressState",
        &mut changed,
    );
    update(&link.operstate, operstate, "OperationalState", &mut changed);
    update(
        &link.online_state,
        online_state,
        "OnlineState",
        &mut changed,
    );
    if !changed.is_empty() {
        let _ = link_send_changed(m, link, &changed);
        link_dirty(m, link);
    }

    if also_update_master && let Ok(master) = link_get_master(m, link) {
        link_update_operstate(m, &master, true);
    }
}

pub fn link_has_carrier(link: &Link) -> bool {
    netif_has_carrier(link.kernel_operstate.get(), link.flags.get())
}

pub fn link_is_up(link: &Link) -> bool {
    link.flags.get() & IFF_UP != 0
}

pub fn link_multicast_enabled(link: &Link) -> bool {
    link.network()
        .and_then(|n| n.multicast)
        .unwrap_or(link.flags.get() & IFF_MULTICAST != 0)
}

/// The flags with C's name, for debugging, and what we call them.
const FLAGS: [(u32, &str, &str); 19] = [
    (IFF_UP, "UP", "up"),
    (IFF_BROADCAST, "BROADCAST", "broadcast"),
    (IFF_DEBUG, "DEBUG", "debug"),
    (IFF_LOOPBACK, "LOOPBACK", "loopback"),
    (IFF_POINTOPOINT, "POINTOPOINT", "point-to-point"),
    (IFF_NOTRAILERS, "NOTRAILERS", "no-trailers"),
    (IFF_RUNNING, "RUNNING", "running"),
    (IFF_NOARP, "NOARP", "no-arp"),
    (IFF_PROMISC, "PROMISC", "promiscuous"),
    (IFF_ALLMULTI, "ALLMULTI", "all-multicast"),
    (IFF_MASTER, "MASTER", "master"),
    (IFF_SLAVE, "SLAVE", "slave"),
    (IFF_MULTICAST, "MULTICAST", "multicast"),
    (IFF_PORTSEL, "PORTSEL", "portsel"),
    (IFF_AUTOMEDIA, "AUTOMEDIA", "auto-media"),
    (IFF_DYNAMIC, "DYNAMIC", "dynamic"),
    (IFF_LOWER_UP, "LOWER_UP", "lower-up"),
    (IFF_DORMANT, "DORMANT", "dormant"),
    (IFF_ECHO, "ECHO", "echo"),
];

pub fn link_flags_to_string(flags: u32) -> String {
    let names: Vec<&str> = FLAGS
        .iter()
        .filter(|(f, ..)| flags & f != 0)
        .map(|(.., name)| *name)
        .collect();
    names.join(",")
}

fn link_log_flags_change(link: &Link, flags: u32) {
    let old = link.flags.get();
    let changed = old ^ flags;
    let text: String = FLAGS
        .iter()
        .filter(|(f, ..)| changed & f != 0)
        .map(|(f, name, _)| format!(" {}{name}", if old & f != 0 { '-' } else { '+' }))
        .collect();
    log_link_debug!(link, "Flags change:{text}");

    let unknown = changed & !FLAGS.iter().fold(0, |all, (f, ..)| all | f);
    if unknown & flags != 0 {
        log_link_debug!(
            link,
            "Unknown link flags gained, ignoring: {:#07x}",
            unknown & flags
        );
    }
    if unknown & old != 0 {
        log_link_debug!(
            link,
            "Unknown link flags lost, ignoring: {:#07x}",
            unknown & old
        );
    }
}

/// `ENODATA` is not an error for attributes that the kernel leaves out.
fn optional<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::ENODATA) => Ok(None),
        r => r.map(Some),
    }
}

fn link_update_flags(m: &mut Manager, link: &Rc<Link>, message: &mut Message) -> Result {
    let flags = message
        .link_get_flags()
        .map_err(|e| log_link_debug_errno!(link, e, "rtnl: failed to read link flags"))?;
    let operstate = optional(message.read_u8(IFLA_OPERSTATE))
        .map_err(|e| log_link_debug_errno!(link, e, "rtnl: failed to read operational state"))?
        .unwrap_or(link.kernel_operstate.get());

    if link.flags.get() == flags && link.kernel_operstate.get() == operstate {
        return Ok(());
    }
    if link.flags.get() != flags {
        link_log_flags_change(link, flags);
    }

    let (was_up, had_carrier) = (link_is_up(link), link_has_carrier(link));
    link.flags.set(flags);
    link.kernel_operstate.set(operstate);
    link_update_operstate(m, link, true);

    match (was_up, link_is_up(link)) {
        (false, true) => link_admin_state_up(m, link)?,
        (true, false) => link_admin_state_down(m, link)?,
        _ => {}
    }
    match (had_carrier, link_has_carrier(link)) {
        (false, true) => link_carrier_gained(m, link),
        (true, false) => link_carrier_lost(m, link),
        _ => Ok(()),
    }
}

fn link_update_master(m: &mut Manager, link: &Rc<Link>, message: &mut Message) -> Result {
    let master = optional(message.read_u32(IFLA_MASTER))
        .map_err(|e| log_link_debug_errno!(link, e, "rtnl: failed to read master ifindex"))?;
    let master = master.map_or(0, |i| i as i32);
    let master = if master == link.ifindex { 0 } else { master };

    let old = link.master_ifindex.get();
    if master != old {
        if old == 0 {
            log_link_debug!(link, "Attached to master interface: {master}");
        } else if master == 0 {
            log_link_debug!(link, "Detached from master interface: {old}");
        } else {
            log_link_debug!(
                link,
                "Master interface changed: {old} {} {master}",
                glyph(Glyph::ArrowRight)
            );
        }
        link_drop_from_master(m, link);
        link.master_ifindex.set(master);
        // This may change the operational state.
        link_dirty(m, link);
    }
    link_append_to_master(m, link);
    Ok(())
}

/// Like the following ones this returns whether another .network file may apply now.
fn link_update_driver(m: &mut Manager, link: &Rc<Link>, message: &mut Message) -> Result<bool> {
    if link.ethtool_driver_read.get() {
        return Ok(false);
    }
    // ethtool may not work before udevd is done with the interface. https://github.com/systemd/systemd/issues/22538
    if udev_available() && link.dev.borrow().is_none() {
        return Ok(false);
    }
    link.ethtool_driver_read.set(true);

    let driver = match ethtool_get_driver(&mut m.ethtool_fd, &link.ifname()) {
        Ok(d) => d,
        Err(e) => {
            log_link_debug_errno!(link, e, "Failed to get driver, continuing without");
            return Ok(false);
        }
    };
    log_link_debug!(link, "Found driver: {driver}");

    if driver == "dsa" {
        let master = optional(message.read_u32(IFLA_LINK)).map_err(|e| {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: failed to read ifindex of the DSA master interface"
            )
        })?;
        let master = i32::try_from(master.unwrap_or(0)).unwrap_or_else(|_| {
            log_link_debug!(
                link,
                "rtnl: received too large DSA master ifindex ({} > INT_MAX), ignoring.",
                master.unwrap_or(0)
            );
            0
        });
        link.dsa_master_ifindex.set(master);
    }
    *link.driver.borrow_mut() = Some(driver);
    Ok(true)
}

fn link_update_permanent_hardware_address(link: &Rc<Link>, message: &mut Message) -> Result<bool> {
    if !link.permanent_hw_addr.borrow().bytes().is_empty() {
        return Ok(false);
    }
    let addr = optional(message.read_hw_addr(IFLA_PERM_ADDRESS)).map_err(|e| {
        log_link_debug_errno!(link, e, "Failed to read IFLA_PERM_ADDRESS attribute")
    })?;
    let Some(addr) = addr else { return Ok(false) };
    if !addr.bytes().is_empty() {
        log_link_debug!(
            link,
            "Saved permanent hardware address: {}",
            hw_addr_to_string(&addr)
        );
    }
    *link.permanent_hw_addr.borrow_mut() = addr;
    Ok(true)
}

fn link_update_hardware_address(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &mut Message,
) -> Result<bool> {
    let read = |attribute| optional(message.read_hw_addr(attribute));
    if let Some(bcast) = read(IFLA_BROADCAST)
        .map_err(|e| log_link_debug_errno!(link, e, "rtnl: failed to read broadcast address"))?
    {
        *link.bcast_addr.borrow_mut() = bcast;
    }
    let addr = read(IFLA_ADDRESS)
        .map_err(|e| log_link_debug_errno!(link, e, "rtnl: failed to read hardware address"))?;
    let old = link.hw_addr.borrow().clone();
    let Some(addr) = addr.filter(|a| *a != old) else {
        return Ok(false);
    };

    if old.bytes().is_empty() {
        log_link_debug!(link, "Saved hardware address: {}", hw_addr_to_string(&addr));
    } else {
        log_link_debug!(
            link,
            "Hardware address is changed: {} {} {}",
            hw_addr_to_string(&old),
            glyph(Glyph::ArrowRight),
            hw_addr_to_string(&addr)
        );
        if m.links_by_hw_addr
            .get(&old)
            .is_some_and(|l| Rc::ptr_eq(l, link))
        {
            m.links_by_hw_addr.remove(&old);
        }
    }
    *link.hw_addr.borrow_mut() = addr.clone();

    if !hw_addr_is_null(&addr) {
        // The master of a bond and its slaves have the same address. The master is what is wanted then.
        if !m.links_by_hw_addr.contains_key(&addr) || link.kind.as_deref() == Some("bond") {
            m.links_by_hw_addr.insert(addr.clone(), Rc::clone(link));
        } else {
            log_link_debug_errno!(
                link,
                Errno::EEXIST,
                "Failed to manage link by its new hardware address, ignoring"
            );
        }
    }

    let failed = |what: &'static str| {
        move |e: Errno| log_link_debug_errno!(link, e, "Could not update MAC address {what}")
    };
    ipv4acd_update_mac(m, link).map_err(failed("in IPv4 ACD client"))?;
    ipv4ll_update_mac(m, link).map_err(failed("in IPv4LL client"))?;
    dhcp4_update_mac(m, link).map_err(failed("in DHCP client"))?;
    dhcp6_update_mac(m, link).map_err(failed("in DHCPv6 client"))?;
    radv_update_mac(m, link).map_err(failed("for Router Advertisement"))?;
    if let Some(ether) = addr.ether() {
        if let Some(l) = link.lldp_rx.borrow().clone() {
            l.set_filter_address(Some(ether));
        }
        if let Some(l) = link.lldp_tx.borrow().clone() {
            l.set_hwaddr(ether).map_err(failed("for LLDP Tx"))?;
        }
    }

    // At the end, so that the link fails if NDisc cannot be started again.
    ndisc_update_mac(m, link).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Could not restart IPv6 Router Discovery after MAC change"
        )
    })?;
    Ok(true)
}

fn link_update_mtu(m: &mut Manager, link: &Rc<Link>, message: &mut Message) -> Result {
    let read = |attribute, what: &str| {
        optional(message.read_u32(attribute)).map_err(|e| {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: failed to read {what} in RTM_NEWLINK message"
            )
        })
    };
    let Some(mtu) = read(IFLA_MTU, "MTU")?.filter(|mtu| *mtu != 0) else {
        return Ok(());
    };
    let min_mtu = read(IFLA_MIN_MTU, "minimum MTU")?.unwrap_or(0);
    let max_mtu = read(IFLA_MAX_MTU, "maximum MTU")?
        .filter(|mtu| *mtu != 0)
        .unwrap_or(u32::MAX);
    link.min_mtu.set(min_mtu);
    link.max_mtu.set(max_mtu);

    if link.original_mtu.get() == 0 {
        link.original_mtu.set(mtu);
        log_link_debug!(
            link,
            "Saved original MTU {mtu} (min: {min_mtu}, max: {max_mtu})"
        );
    }
    let old = link.mtu.get();
    if old == mtu {
        return Ok(());
    }
    if old != 0 {
        log_link_debug!(
            link,
            "MTU is changed: {old} {} {mtu} (min: {min_mtu}, max: {max_mtu})",
            glyph(Glyph::ArrowRight)
        );
    }
    link.mtu.set(mtu);

    if matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        // The kernel resets it together with the MTU of the device.
        let _ = link_set_ipv6_mtu_async(m, link);
    }
    if let Some(c) = link.dhcp_client.borrow().clone() {
        c.set_mtu(mtu)
            .map_err(|e| log_link_debug_errno!(link, e, "Could not update MTU in DHCP client"))?;
    }
    if let Some(r) = link.radv.borrow().clone() {
        r.set_mtu(mtu).map_err(|e| {
            log_link_debug_errno!(link, e, "Could not set MTU for Router Advertisement")
        })?;
    }
    Ok(())
}

fn link_update_alternative_names(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &mut Message,
) -> Result<bool> {
    let altnames = optional(message.read_strv(IFLA_PROP_LIST, IFLA_ALT_IFNAME))
        .map_err(|e| log_link_debug_errno!(link, e, "rtnl: failed to read alternative names"))?;
    // If the message has no list, this does not mean that there are none.
    let Some(altnames) = altnames.filter(|a| *a != *link.alternative_names.borrow()) else {
        return Ok(false);
    };

    // See link_update_name().
    for n in &altnames {
        if let Some(existing) = m
            .links_by_name
            .get(n.as_str())
            .filter(|l| !Rc::ptr_eq(l, link))
        {
            log_link_debug!(
                link,
                "Alternative interface name update detected, but the new name '{n}' is already in use by another \
                 interface (ifindex={}), ignoring the update as it may be stale.",
                existing.ifindex
            );
            return Ok(false);
        }
    }

    for n in &*link.alternative_names.borrow() {
        if m.links_by_name
            .get(n.as_str())
            .is_some_and(|l| Rc::ptr_eq(l, link))
        {
            m.links_by_name.remove(n.as_str());
        }
    }
    for n in &altnames {
        m.links_by_name.insert(n.as_str().into(), Rc::clone(link));
    }
    *link.alternative_names.borrow_mut() = altnames;
    Ok(true)
}

fn link_update_name(m: &mut Manager, link: &Rc<Link>, message: &mut Message) -> Result<bool> {
    let ifname = optional(message.read_string(IFLA_IFNAME)).map_err(|e| {
        log_link_debug_errno!(
            link,
            e,
            "Failed to read interface name in RTM_NEWLINK message"
        )
    })?;
    let Some(ifname) = ifname.filter(|n| **n != *link.ifname()) else {
        return Ok(false);
    };

    // The message may be older than the enumeration of links. Say, "eth0" was renamed to "enp0" and another interface got the name
    // "eth0" since. Then this is not a change back to "eth0", which would be in use. The current name comes with a later message.
    // https://github.com/systemd/systemd/issues/20203
    if let Some(existing) = m
        .links_by_name
        .get(ifname.as_str())
        .filter(|l| !Rc::ptr_eq(l, link))
    {
        log_link_debug!(
            link,
            "Interface name change detected, but the new interface name '{ifname}' is already in use by another \
             interface (ifindex={}), ignoring the rename as it may be stale.",
            existing.ifindex
        );
        return Ok(false);
    }

    log_link_info!(link, "Interface name change detected, renamed to {ifname}.");

    // ethtool takes names. Between the rename and this message another interface may have been asked.
    link.ethtool_driver_read.set(false);
    link.driver.take();
    link.dsa_master_ifindex.set(0);

    if m.links_by_name
        .get(&*link.ifname())
        .is_some_and(|l| Rc::ptr_eq(l, link))
    {
        m.links_by_name.remove(&*link.ifname());
    }
    let ifname: Rc<str> = ifname.into();
    *link.ifname_cell.borrow_mut() = Rc::clone(&ifname);
    m.links_by_name.insert(Rc::clone(&ifname), Rc::clone(link));

    macro_rules! set_ifname {
        ($($field:ident: $what:literal,)*) => {
            $(if let Some(o) = link.$field.borrow().clone() {
                o.set_ifname(&ifname).map_err(|e| {
                    log_link_debug_errno!(link, e, concat!("Failed to update interface name in ", $what))
                })?;
            })*
        };
    }
    set_ifname! {
        dhcp_client: "DHCP client",
        dhcp6_client: "DHCPv6 client",
        ndisc: "NDisc",
        dhcp_server: "DHCP server",
        radv: "Router Advertisement",
        lldp_rx: "LLDP Rx",
        lldp_tx: "LLDP Tx",
        ipv4ll: "IPv4LL client",
    }
    if let Some(i) = &*link.dhcp_relay_interface.borrow() {
        i.set_ifname(&ifname);
    }
    ipv4acd_set_ifname(link).map_err(|e| {
        log_link_debug_errno!(link, e, "Failed to update interface name in IPv4ACD client")
    })?;
    Ok(true)
}

/// Returns whether another .network file may apply now.
fn link_update(m: &mut Manager, link: &Rc<Link>, message: &mut Message) -> Result<bool> {
    let mut needs_reconfigure = link_update_name(m, link, message)?;
    needs_reconfigure |= link_update_alternative_names(m, link, message)?;
    link_update_mtu(m, link, message)?;
    needs_reconfigure |= link_update_driver(m, link, message)?;
    needs_reconfigure |= link_update_permanent_hardware_address(link, message)?;
    needs_reconfigure |= link_update_hardware_address(m, link, message)?;
    link_update_master(m, link, message)?;
    link_update_ipv6ll_addrgen_mode(link, message)?;
    link_update_flags(m, link, message)?;
    link_update_bridge_vlan(link, message)?;
    Ok(needs_reconfigure)
}

fn link_new(m: &mut Manager, message: &mut Message) -> Result<Rc<Link>> {
    let ifindex = message
        .link_get_ifindex()
        .map_err(|e| log_debug_errno!(e, "rtnl: failed to read ifindex from link message"))?;
    if ifindex <= 0 {
        log_debug!("rtnl: received link message without valid ifindex.");
        return Err(Errno::EINVAL);
    }
    let iftype = message.link_get_type().map_err(|e| {
        log_debug_errno!(e, "rtnl: failed to read interface type from link message")
    })?;
    let ifname = message.read_string(IFLA_IFNAME).map_err(|e| {
        log_debug_errno!(e, "rtnl: failed to read interface name from link message")
    })?;

    let mut kind = None;
    if message.enter_container(IFLA_LINKINFO).is_ok() {
        kind = optional(message.read_string(IFLA_INFO_KIND)).map_err(|e| {
            log_debug_errno!(e, "rtnl: failed to read interface kind from link message")
        })?;
        message
            .exit_container()
            .map_err(|e| log_debug_errno!(e, "rtnl: failed to exit IFLA_LINKINFO container"))?;
    }

    let state_file = if m.test_mode {
        String::new()
    } else {
        format!("/run/systemd/netif/links/{ifindex}")
    };

    let link = Rc::new(link_alloc(ifindex, iftype, &ifname, kind, state_file));
    if m.links_by_name.contains_key(ifname.as_str()) {
        log_link_debug_errno!(
            link,
            Errno::EEXIST,
            "Failed to manage link by its interface name"
        );
        return Err(Errno::EEXIST);
    }
    m.links_by_index.insert(ifindex, Rc::clone(&link));
    m.links_by_name.insert(link.ifname(), Rc::clone(&link));

    log_link_debug!(
        link,
        "Saved new link: ifindex={ifindex}, iftype={}({iftype}), kind={}",
        arphrd_to_name(iftype).unwrap_or("n/a"),
        link.kind.as_deref().unwrap_or("n/a")
    );

    // The message about the wireless interface came too early.
    if m.new_wlan_ifindices.remove(&ifindex)
        && let Err(e) = link_get_wlan_interface(m, &link)
    {
        log_link_warning_errno!(link, e, "Failed to get wireless interface, ignoring");
    }
    Ok(link)
}

/// Updates the link, or adds it if it is new, and does what follows from that.
fn manager_process_newlink(m: &mut Manager, link: Option<Rc<Link>>, message: &mut Message) {
    let is_new = link.is_none();
    let link = match link.map_or_else(|| link_new(m, message), Ok) {
        Ok(link) => link,
        Err(e) => {
            log_warning_errno!(e, "Could not process new link message");
            return;
        }
    };
    match link_update(m, &link, message) {
        Err(e) => {
            log_link_warning_errno!(link, e, "Could not process link message");
            link_enter_failed(m, &link);
            return;
        }
        Ok(false) if !is_new => return,
        Ok(_) => {}
    }

    if m.test_mode {
        let what = if is_new {
            "enter initialized state"
        } else {
            "configure interface"
        };
        log_link_debug!(link, "Running in test mode, refusing to {what}.");
        link_set_state(m, &link, LinkState::Unmanaged);
        return;
    }
    if m.enumerating {
        return;
    }

    let (r, what) = if is_new {
        (
            link_check_initialized(m, &link),
            "check link is initialized",
        )
    } else {
        (
            link_reconfigure_impl(m, &link, LinkReconfigurationFlag::empty()).map(drop),
            "reconfigure interface",
        )
    };
    if let Err(e) = r {
        log_link_warning_errno!(link, e, "Failed to {what}");
        link_enter_failed(m, &link);
    }
}

pub fn manager_rtnl_process_link(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: Could not receive link message, ignoring"
            );
        }
        return Ok(false);
    }
    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWLINK | RTM_DELLINK) {
        log_warning!(
            "rtnl: Received unexpected message type {message_type} when processing link, ignoring."
        );
        return Ok(false);
    }
    let ifindex = match message.link_get_ifindex() {
        Ok(i) if i > 0 => i,
        Ok(i) => {
            log_warning!("rtnl: received link message with invalid ifindex {i}, ignoring.");
            return Ok(false);
        }
        Err(e) => {
            log_warning_errno!(e, "rtnl: Could not get ifindex from link message, ignoring");
            return Ok(false);
        }
    };
    let name = match message.read_string(IFLA_IFNAME) {
        Ok(name) => name,
        Err(e) => {
            log_warning_errno!(e, "rtnl: Received link message without ifname, ignoring");
            return Ok(false);
        }
    };

    let link = link_get_by_index(m, ifindex).ok();
    let netdev = netdev_get(m, &name);

    if message_type == RTM_DELLINK {
        if let Some(link) = link {
            link_drop(m, &link);
        }
        if let Some(netdev) = netdev {
            netdev_drop(m, &netdev);
        }
        return Ok(true);
    }

    if let Some(netdev) = netdev
        && let Err(e) = netdev_set_ifindex(m, &netdev, message)
    {
        log_link_warning_errno!(
            netdev,
            e,
            "Could not process new link message for netdev, ignoring"
        );
        netdev_enter_failed(&netdev);
        return Ok(false);
    }
    manager_process_newlink(m, link, message);
    Ok(true)
}

pub fn link_getlink_handler_internal(
    m: &mut Manager,
    message: &mut Message,
    link: &Rc<Link>,
    error_msg: &str,
) -> Result<bool> {
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return Ok(false);
    }
    if let Err(e) = message.errno() {
        log_link_message_warning_errno!(link, message, e, "{error_msg}");
        link_enter_failed(m, link);
        return Ok(false);
    }
    if message.message_type() != RTM_NEWLINK {
        log_link_debug!(link, "rtnl: received invalid link message type, ignoring.");
        return Ok(false);
    }
    if link_update(m, link, message).is_err() {
        link_enter_failed(m, link);
        return Ok(false);
    }
    Ok(true)
}

pub fn link_call_getlink(
    m: &mut Manager,
    link: &Rc<Link>,
    callback: fn(&mut Manager, &mut Message, &Rc<Link>) -> Result,
) -> Result {
    let rtnl = m.rtnl()?;
    let mut req = Message::new_link(&rtnl, RTM_GETLINK, link.ifindex)?;
    let link = Rc::clone(link);
    rtnl.call_async(
        &mut req,
        Rc::new(move |m, message| callback(m, message, &link)),
        0,
        "link_call_getlink",
    )
    .map(drop)
}

pub fn kernel_operstate_to_string(operstate: i32) -> Option<&'static str> {
    const NAMES: [&str; 7] = [
        "unknown",
        "not-present",
        "down",
        "lower-layer-down",
        "testing",
        "dormant",
        "up",
    ];
    NAMES.get(usize::try_from(operstate).ok()?).copied()
}

pub fn link_has_local_lease_domain(link: &Link) -> bool {
    link.dhcp_server.borrow().is_some()
        && link
            .network()
            .and_then(|n| n.dhcp_server_local_lease_domain.clone())
            .is_some_and(|domain| !dns_name_is_root(&domain))
}
