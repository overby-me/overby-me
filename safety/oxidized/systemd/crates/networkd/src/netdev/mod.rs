//! `netdev/netdev.c`: virtual interfaces, made as .netdev files say.

use libsystemd_network::network_util::network_dirs;
use sd_basic::condition::{Condition, condition_test_list_net, condition_type_to_string};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{
    ConfigParseFlags, ParsedFiles, StatsByPath, config_item_perf_lookup, config_parse_hw_addr,
    config_parse_many, stats_by_path_equal,
};
use sd_basic::ether_addr_util::{ether_addr_is_broadcast, ether_addr_is_null, hw_addr_to_string};
use sd_basic::id128::Id128;
use sd_basic::log::SyntaxLocation;
use sd_basic::path_util::path_extract_filename;
use sd_basic::stat_util::null_or_empty_path;
use sd_basic::string_table;
use sd_net_shared::arphrd_util::arphrd_to_hw_addr_len;
use sd_net_shared::netif_util::{
    net_get_unique_predictable_data_from_name, net_verify_hardware_address,
};
use sd_netlink::linux::{
    ARPHRD_ETHER, ARPHRD_INFINIBAND, IF_OPER_DOWN, IFF_DORMANT, IFF_LOWER_UP, IFF_RUNNING,
    NET_ADDR_SET,
};
use sd_netlink::netlink_types_rtnl::{
    IFLA_ADDRESS, IFLA_IFNAME, IFLA_INFO_DATA, IFLA_INFO_KIND, IFLA_LINK, IFLA_LINKINFO, IFLA_MTU,
    RTM_NEWLINK,
};

use crate::log_macros::HasIfname;
use crate::networkd_link::{link_check_ready, link_enter_failed, link_get_by_index};
use crate::networkd_queue::{ByAddress, netdev_queue_request};
use crate::networkd_sriov::check_ready_for_all_sr_iov_ports;
use crate::networkd_state_file::link_dirty;
use crate::prelude::*;

/// Logs without describing the error, C's `SYNTHETIC_ERRNO()`, and evaluates to it.
macro_rules! log_netdev_synthetic {
    ($netdev:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        log_link_full!($netdev, $level, $($arg)+);
        $error
    }};
}

pub mod bareudp;
pub mod batadv;
pub mod bond;
pub mod bond_util;
pub mod bridge;
pub mod dummy;
pub mod fou_tunnel;
pub mod geneve;
pub mod hsr;
pub mod ifb;
pub mod ipoib;
pub mod ipvlan;
pub mod ipvlan_util;
pub mod l2tp_tunnel;
pub mod macsec;
pub mod macvlan;
pub mod macvlan_util;
mod netdev_gperf;
mod netdev_util;
pub mod nlmon;
pub mod tunnel;
pub mod tuntap;
pub mod vcan;
pub mod veth;
pub mod vlan;
pub mod vrf;
pub mod vxcan;
pub mod vxlan;
pub mod wireguard;
pub mod wlan;
pub mod xfrm;

pub use netdev_util::{NetDevLocalAddressType, config_parse_bounded, link_get_local_address};

string_table! {
    pub enum NetDevKind {
        BareUdp = "bareudp",
        Batadv = "batadv",
        Bond = "bond",
        Bridge = "bridge",
        Dummy = "dummy",
        Erspan = "erspan",
        Fou = "fou",
        Geneve = "geneve",
        Gre = "gre",
        Gretap = "gretap",
        Hsr = "hsr",
        Ifb = "ifb",
        Ip6Gre = "ip6gre",
        Ip6Gretap = "ip6gretap",
        Ip6Tnl = "ip6tnl",
        Ipip = "ipip",
        Ipoib = "ipoib",
        Ipvlan = "ipvlan",
        Ipvtap = "ipvtap",
        L2tp = "l2tp",
        Macsec = "macsec",
        Macvlan = "macvlan",
        Macvtap = "macvtap",
        Nlmon = "nlmon",
        Sit = "sit",
        Tap = "tap",
        Tun = "tun",
        Vcan = "vcan",
        Veth = "veth",
        Vlan = "vlan",
        Vrf = "vrf",
        Vti = "vti",
        Vti6 = "vti6",
        Vxcan = "vxcan",
        Vxlan = "vxlan",
        Wireguard = "wireguard",
        Wlan = "wlan",
        Xfrm = "xfrm",
    }
}

impl NetDevKind {
    /// The kernel does not distinguish between tun and tap.
    fn kernel_name(self) -> &'static str {
        if self == Self::Tap {
            "tun"
        } else {
            self.as_str()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetDevState {
    Loading,
    Failed,
    Creating,
    Ready,
    Linger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetDevCreateType {
    Independent,
    /// On top of a link whose .network file names it.
    Stacked,
}

const LOOPBACK_IFINDEX: u32 = 1;

macro_rules! netdev_data {
    ($($variant:ident($type:ty), $get:ident, $get_mut:ident;)*) => {
        /// What only one kind, or some similar ones, have.
        pub enum NetDevData {
            None,
            $($variant($type),)*
        }

        impl NetDevData {
            $(pub fn $get(&self) -> Result<&$type> {
                if let Self::$variant(d) = self { Ok(d) } else { Err(Errno::EINVAL) }
            }

            pub fn $get_mut(&mut self) -> Result<&mut $type> {
                if let Self::$variant(d) = self { Ok(d) } else { Err(Errno::EINVAL) }
            })*
        }

        /// C's casts. EINVAL if the netdev is of another kind.
        impl NetDev {
            $(pub fn $get(&self) -> Result<&$type> {
                self.data.$get()
            })*
        }
    };
}

netdev_data! {
    BareUdp(bareudp::BareUdp), bare_udp, bare_udp_mut;
    Batadv(batadv::BatmanAdvanced), batadv, batadv_mut;
    Bond(bond::Bond), bond, bond_mut;
    Bridge(bridge::Bridge), bridge, bridge_mut;
    Fou(fou_tunnel::FouTunnel), fou, fou_mut;
    Geneve(geneve::Geneve), geneve, geneve_mut;
    Hsr(hsr::Hsr), hsr, hsr_mut;
    Ipoib(ipoib::Ipoib), ipoib, ipoib_mut;
    IpVlan(ipvlan::IpVlan), ipvlan, ipvlan_mut;
    L2tp(l2tp_tunnel::L2tpTunnel), l2tp, l2tp_mut;
    Macsec(macsec::Macsec), macsec, macsec_mut;
    MacVlan(macvlan::MacVlan), macvlan, macvlan_mut;
    Tunnel(tunnel::Tunnel), tunnel, tunnel_mut;
    TunTap(tuntap::TunTap), tuntap, tuntap_mut;
    VLan(vlan::VLan), vlan, vlan_mut;
    Veth(veth::Veth), veth, veth_mut;
    Vrf(vrf::Vrf), vrf, vrf_mut;
    VxCan(vxcan::VxCan), vxcan, vxcan_mut;
    VxLan(vxlan::VxLan), vxlan, vxlan_mut;
    WLan(wlan::WLan), wlan, wlan_mut;
    Wireguard(wireguard::Wireguard), wireguard, wireguard_mut;
    Xfrm(xfrm::Xfrm), xfrm, xfrm_mut;
}

/// A .netdev file. Only what is in a Cell changes after it was loaded.
pub struct NetDev {
    pub filename: String,
    pub dropins: Vec<String>,
    pub stats_by_path: StatsByPath,
    /// Only parsed, as in C.
    #[allow(dead_code)]
    pub description: Option<String>,
    pub ifname: Rc<str>,
    pub kind: NetDevKind,
    /// [`hw_addr_none()`] if no address shall be generated either.
    pub hw_addr: Option<HwAddrData>,
    pub mtu: u32,

    pub state: Cell<NetDevState>,
    pub ifindex: Cell<i32>,

    pub data: NetDevData,
}

impl HasIfname for NetDev {
    fn log_ifname(&self) -> Option<Rc<str>> {
        Some(Rc::clone(&self.ifname))
    }
}

impl<T: HasIfname + ?Sized> HasIfname for &mut T {
    fn log_ifname(&self) -> Option<Rc<str>> {
        (**self).log_ifname()
    }
}

/// For messages about a netdev whose data is borrowed mutably: they take `netdev.ifname`.
impl HasIfname for str {
    fn log_ifname(&self) -> Option<Rc<str>> {
        Some(self.into())
    }
}

/// `HW_ADDR_NONE`: no address that an interface can have, but not the same as no setting.
pub fn hw_addr_none() -> HwAddrData {
    HwAddrData::new(&[0]).unwrap_or_default()
}

/// What a file is parsed into. The manager is for the names of route tables.
pub struct NetDevParser<'a> {
    pub m: &'a Manager,
    pub conditions: Vec<Condition>,
    /// Only parsed, as in C.
    #[allow(dead_code)]
    pub description: Option<String>,
    pub ifname: Option<String>,
    pub kind: Option<NetDevKind>,
    pub hw_addr: Option<HwAddrData>,
    pub mtu: u32,
    pub data: NetDevData,
}

impl<'a> NetDevParser<'a> {
    fn new(m: &'a Manager, kind: Option<NetDevKind>, data: NetDevData) -> Self {
        Self {
            m,
            conditions: Vec::new(),
            description: None,
            ifname: None,
            kind,
            hw_addr: None,
            mtu: 0,
            data,
        }
    }

    /// Drop-ins are looked for in `dirs`.
    fn parse(&mut self, filename: &str, dirs: &[String], sections: &[&str]) -> Result<ParsedFiles> {
        let file_basename = path_extract_filename(filename)
            .map_err(|e| log_warning_errno!(e, "Failed to extract file name of '{filename}'"))?;
        config_parse_many(
            &[filename.into()],
            &dirs.iter().map(String::as_str).collect::<Vec<_>>(),
            &format!("{file_basename}.d"),
            Some(sections),
            &config_item_perf_lookup(netdev_gperf::network_netdev_gperf_lookup),
            ConfigParseFlags::WARN,
            self,
        )
    }
}

type FillMessageFunc = fn(&Manager, &NetDev, Option<&Rc<Link>>, &mut Message) -> Result;
type IsReadyFunc = fn(&Manager, &NetDev, Option<&Rc<Link>>) -> bool;
type SetIfindexFunc = fn(&mut Manager, &Rc<NetDev>, &str, i32) -> Result;

/// What the kinds do differently.
pub struct NetDevVTable {
    /// That a file of this kind can have.
    pub sections: &'static [&'static str],
    /// The defaults of the settings of the kind.
    pub init: fn(NetDevKind) -> NetDevData,
    /// Called when the interface is removed.
    pub drop: Option<fn(&mut Manager, &Rc<NetDev>)>,
    /// Fills in the message to create the netdev.
    pub fill_message_create: Option<FillMessageFunc>,
    pub create_type: NetDevCreateType,
    /// Whether what it depends on is there.
    pub is_ready_to_create: Option<IsReadyFunc>,
    /// Creates the netdev, if that is not done via rtnl.
    pub create: Option<fn(&mut Manager, &Rc<NetDev>) -> Result>,
    /// Additional configuration after the netdev has been created.
    pub post_create: Option<fn(&mut Manager, &Rc<NetDev>) -> Result>,
    /// Checks that compulsory settings were specified, and completes others.
    pub config_verify: Option<fn(&Manager, &mut NetDev, &str) -> Result>,
    /// For additional interfaces, e.g. veth peer or L2TP sessions.
    pub attach: Option<fn(&mut Manager, &Rc<NetDev>) -> Result>,
    pub detach: Option<fn(&mut Manager, &Rc<NetDev>)>,
    /// With the name and the index of the interface.
    pub set_ifindex: Option<SetIfindexFunc>,
    /// Of the interface with this name.
    pub get_ifindex: Option<fn(&NetDev, &str) -> Option<i32>>,
    /// Whether these can be set for an existing interface. If there is no function, the address can be if the interface
    /// is down, and the MTU always.
    pub can_set_mac: Option<fn(&NetDev) -> bool>,
    pub can_set_mtu: Option<fn(&NetDev) -> bool>,
    /// Whether the netdev needs to be reconfigured when an address of this type on the underlying interface is updated.
    pub needs_reconfigure: Option<fn(&NetDev, NetDevLocalAddressType) -> bool>,
    /// `ARPHRD_*`
    pub iftype: u16,
    /// Generate a MAC address when MACAddress= is not specified.
    pub generate_mac: bool,
    /// The kernel calls it something else.
    pub skip_netdev_kind_check: bool,
    /// Whether RTM_NEWLINK for an existing interface is not supported.
    pub keep_existing: bool,
}

impl NetDevVTable {
    const DEFAULT: Self = Self {
        sections: &["Match", "NetDev"],
        init: |_| NetDevData::None,
        drop: None,
        fill_message_create: None,
        create_type: NetDevCreateType::Independent,
        is_ready_to_create: None,
        create: None,
        post_create: None,
        config_verify: None,
        attach: None,
        detach: None,
        set_ifindex: None,
        get_ifindex: None,
        can_set_mac: None,
        can_set_mtu: None,
        needs_reconfigure: None,
        iftype: 0,
        generate_mac: false,
        skip_netdev_kind_check: false,
        keep_existing: false,
    };
}

fn netdev_vtable(kind: NetDevKind) -> &'static NetDevVTable {
    match kind {
        NetDevKind::BareUdp => &bareudp::BARE_UDP_VTABLE,
        NetDevKind::Batadv => &batadv::BATADV_VTABLE,
        NetDevKind::Bond => &bond::BOND_VTABLE,
        NetDevKind::Bridge => &bridge::BRIDGE_VTABLE,
        NetDevKind::Dummy => &dummy::DUMMY_VTABLE,
        NetDevKind::Erspan => &tunnel::ERSPAN_VTABLE,
        NetDevKind::Fou => &fou_tunnel::FOUTNL_VTABLE,
        NetDevKind::Geneve => &geneve::GENEVE_VTABLE,
        NetDevKind::Gre => &tunnel::GRE_VTABLE,
        NetDevKind::Gretap => &tunnel::GRETAP_VTABLE,
        NetDevKind::Hsr => &hsr::HSR_VTABLE,
        NetDevKind::Ifb => &ifb::IFB_VTABLE,
        NetDevKind::Ip6Gre => &tunnel::IP6GRE_VTABLE,
        NetDevKind::Ip6Gretap => &tunnel::IP6GRETAP_VTABLE,
        NetDevKind::Ip6Tnl => &tunnel::IP6TNL_VTABLE,
        NetDevKind::Ipip => &tunnel::IPIP_VTABLE,
        NetDevKind::Ipoib => &ipoib::IPOIB_VTABLE,
        NetDevKind::Ipvlan => &ipvlan::IPVLAN_VTABLE,
        NetDevKind::Ipvtap => &ipvlan::IPVTAP_VTABLE,
        NetDevKind::L2tp => &l2tp_tunnel::L2TPTNL_VTABLE,
        NetDevKind::Macsec => &macsec::MACSEC_VTABLE,
        NetDevKind::Macvlan => &macvlan::MACVLAN_VTABLE,
        NetDevKind::Macvtap => &macvlan::MACVTAP_VTABLE,
        NetDevKind::Nlmon => &nlmon::NLMON_VTABLE,
        NetDevKind::Sit => &tunnel::SIT_VTABLE,
        NetDevKind::Tap => &tuntap::TAP_VTABLE,
        NetDevKind::Tun => &tuntap::TUN_VTABLE,
        NetDevKind::Vcan => &vcan::VCAN_VTABLE,
        NetDevKind::Veth => &veth::VETH_VTABLE,
        NetDevKind::Vlan => &vlan::VLAN_VTABLE,
        NetDevKind::Vrf => &vrf::VRF_VTABLE,
        NetDevKind::Vti => &tunnel::VTI_VTABLE,
        NetDevKind::Vti6 => &tunnel::VTI6_VTABLE,
        NetDevKind::Vxcan => &vxcan::VXCAN_VTABLE,
        NetDevKind::Vxlan => &vxlan::VXLAN_VTABLE,
        NetDevKind::Wireguard => &wireguard::WIREGUARD_VTABLE,
        NetDevKind::Wlan => &wlan::WLAN_VTABLE,
        NetDevKind::Xfrm => &xfrm::XFRM_VTABLE,
    }
}

impl NetDev {
    /// `NETDEV_VTABLE()`
    fn vtable(&self) -> &'static NetDevVTable {
        netdev_vtable(self.kind)
    }

    /// The interface, if it exists.
    fn link(&self, m: &Manager) -> Option<Rc<Link>> {
        link_get_by_index(m, self.ifindex.get()).ok()
    }
}

/// The connection for generic netlink, which there is unless configuration files are tested.
fn manager_genl(m: &Manager) -> Result<EventNetlink<Manager>> {
    m.genl.clone().ok_or(Errno::ENOTCONN)
}

pub fn netdev_is_managed(m: &Manager, netdev: &Rc<NetDev>) -> bool {
    m.netdevs
        .get(&*netdev.ifname)
        .is_some_and(|n| Rc::ptr_eq(n, netdev))
}

fn netdev_is_stacked_and_independent(netdev: &NetDev) -> bool {
    match &netdev.data {
        NetDevData::Tunnel(t) => t.independent,
        NetDevData::VxLan(v) => v.independent,
        NetDevData::Xfrm(x) => x.independent,
        _ => false,
    }
}

fn netdev_is_stacked(netdev: &NetDev) -> bool {
    netdev.vtable().create_type == NetDevCreateType::Stacked
        && !netdev_is_stacked_and_independent(netdev)
}

/// Nothing if the name belongs to another netdev.
fn netdev_detach_name(m: &mut Manager, netdev: &Rc<NetDev>, name: &str) {
    if m.netdevs.get(name).is_some_and(|n| Rc::ptr_eq(n, netdev)) {
        m.netdevs.swap_remove(name);
    }
}

/// Afterwards it is not managed anymore.
pub fn netdev_detach(m: &mut Manager, netdev: &Rc<NetDev>) {
    if let Some(detach) = netdev.vtable().detach {
        detach(m, netdev);
    }
    netdev_detach_name(m, netdev, &netdev.ifname);
}

pub fn netdev_drop(m: &mut Manager, netdev: &Rc<NetDev>) {
    if netdev_is_stacked(netdev) {
        // The netdev may be removed due to the underlying device removal, and the device may be re-added later.
        netdev.state.set(NetDevState::Loading);
        netdev.ifindex.set(0);
        log_link_debug!(netdev, "netdev removed");
        return;
    }

    if let Some(drop) = netdev.vtable().drop {
        drop(m, netdev);
    }
    netdev.state.set(NetDevState::Linger);
    log_link_debug!(netdev, "netdev removed");
    netdev_detach(m, netdev);
}

fn netdev_attach_name_full(
    netdev: &Rc<NetDev>,
    name: &str,
    netdevs: &mut IndexMap<String, Rc<NetDev>>,
) -> Result {
    if let Some(n) = netdevs.get(name) {
        if netdev.filename != n.filename {
            log_link_warning_errno_field!(
                netdev,
                Errno::EEXIST,
                "Device \"{name}\" was already configured by \"{}\", ignoring {}.",
                n.filename,
                netdev.filename
            );
        }
        return Err(Errno::EEXIST);
    }
    netdevs.insert(name.into(), Rc::clone(netdev));
    Ok(())
}

fn netdev_attach_name(m: &mut Manager, netdev: &Rc<NetDev>, name: &str) -> Result {
    netdev_attach_name_full(netdev, name, &mut m.netdevs)
}

fn netdev_attach(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    netdev_attach_name(m, netdev, &netdev.ifname)?;
    match netdev.vtable().attach {
        Some(attach) => attach(m, netdev),
        None => Ok(()),
    }
}

/// `None` if there is no .netdev file for this name.
pub fn netdev_get(m: &Manager, name: &str) -> Option<Rc<NetDev>> {
    m.netdevs.get(name).cloned()
}

fn link_find_netdev(m: &Manager, link: &Link) -> Option<Rc<NetDev>> {
    let ifname = link.ifname();
    let netdev = netdev_get(m, &ifname)?;
    let vtable = netdev.vtable();
    let ifindex = match vtable.get_ifindex {
        Some(get_ifindex) => get_ifindex(&netdev, &ifname)?,
        None => netdev.ifindex.get(),
    };
    let matches = ifindex == link.ifindex
        && vtable.iftype == link.iftype
        && (vtable.skip_netdev_kind_check
            || link.kind.as_deref() == Some(netdev.kind.kernel_name()));
    matches.then_some(netdev)
}

pub fn link_assign_netdev(m: &mut Manager, link: &Rc<Link>) {
    let old = link.netdev_cell.take();
    let Some(netdev) = link_find_netdev(m, link) else {
        if old.is_some() {
            // The previously assigned one is detached from the manager. Update the state file.
            link_dirty(m, link);
        }
        return;
    };
    link.netdev_cell.replace(Some(Rc::clone(&netdev)));
    if old.is_some_and(|old| Rc::ptr_eq(&old, &netdev)) {
        return;
    }
    log_link_debug!(link, "Found matching .netdev file: {}", netdev.filename);
    link_dirty(m, link);
}

pub fn netdev_enter_failed(netdev: &NetDev) {
    netdev.state.set(NetDevState::Failed);
}

fn netdev_enter_ready(m: &mut Manager, netdev: &Rc<NetDev>) {
    if !matches!(
        netdev.state.get(),
        NetDevState::Loading | NetDevState::Creating
    ) {
        return;
    }
    netdev.state.set(NetDevState::Ready);
    log_link_info!(netdev, "netdev ready");
    if let Some(post_create) = netdev.vtable().post_create {
        let _ = post_create(m, netdev);
    }
}

/// `None` stands for any type of address.
pub fn netdev_needs_reconfigure(
    netdev: &NetDev,
    address_type: Option<NetDevLocalAddressType>,
) -> bool {
    let Some(t) = address_type else { return true };
    netdev
        .vtable()
        .needs_reconfigure
        .is_some_and(|needs_reconfigure| needs_reconfigure(netdev, t))
}

/// Returns whether it was, or now is, created.
fn netdev_handle_reply(netdev: &NetDev, message: &Message) -> bool {
    match message.errno() {
        Ok(()) => log_link_debug!(netdev, "Created."),
        Err(Errno::EEXIST) if netdev.ifindex.get() > 0 => {
            log_link_debug!(netdev, "Already exists.")
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "Failed to create netdev");
            netdev_enter_failed(netdev);
            return false;
        }
    }
    true
}

fn netdev_create_handler(m: &mut Manager, message: &mut Message, netdev: &Rc<NetDev>) {
    if netdev_handle_reply(netdev, message) {
        netdev_enter_ready(m, netdev);
    }
}

/// Returns whether it is new.
fn netdev_set_ifindex_internal(netdev: &NetDev, ifindex: i32) -> Result<bool> {
    let current = netdev.ifindex.get();
    if current == ifindex {
        return Ok(false);
    }
    if current > 0 {
        return Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EEXIST,
            "Could not set ifindex to {ifindex}, already set to {current}."
        ));
    }
    netdev.ifindex.set(ifindex);
    log_link_debug!(netdev, "Gained index {ifindex}.");
    Ok(true)
}

fn netdev_set_ifindex_impl(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    name: &str,
    ifindex: i32,
) -> Result {
    if let Some(set_ifindex) = netdev.vtable().set_ifindex {
        return set_ifindex(m, netdev, name, ifindex);
    }
    if *netdev.ifname != *name {
        return Err(log_unexpected_name(netdev, name, ifindex));
    }
    netdev_set_ifindex_internal(netdev, ifindex).map(drop)
}

fn log_unexpected_name(netdev: &NetDev, name: &str, ifindex: i32) -> Errno {
    log_netdev_synthetic!(
        netdev,
        LOG_WARNING,
        Errno::EINVAL,
        "Received netlink message with unexpected interface name {name} (ifindex={ifindex})."
    )
}

/// For kinds that make a pair of interfaces. The netdev is ready once both are there.
fn netdev_set_ifindex_pair(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    ifname_peer: &str,
    ifindex_peer: &Cell<i32>,
    name: &str,
    ifindex: i32,
) -> Result {
    if *netdev.ifname == *name {
        if !netdev_set_ifindex_internal(netdev, ifindex)? {
            return Ok(());
        }
    } else if ifname_peer == name {
        let current = ifindex_peer.get();
        if current == ifindex {
            return Ok(());
        }
        if current > 0 {
            return Err(log_netdev_synthetic!(
                netdev,
                LOG_WARNING,
                Errno::EEXIST,
                "Could not set ifindex {ifindex} for peer {ifname_peer}, already set to {current}."
            ));
        }
        ifindex_peer.set(ifindex);
        log_link_debug!(
            netdev,
            "Peer interface {ifname_peer} gained index {ifindex}."
        );
    } else {
        return Err(log_unexpected_name(netdev, name, ifindex));
    }

    if netdev.ifindex.get() > 0 && ifindex_peer.get() > 0 {
        netdev_enter_ready(m, netdev);
    }
    Ok(())
}

/// The counterpart of [`netdev_set_ifindex_pair`].
fn netdev_get_ifindex_pair(
    netdev: &NetDev,
    ifname_peer: &str,
    ifindex_peer: &Cell<i32>,
    name: &str,
) -> Option<i32> {
    if *netdev.ifname == *name {
        Some(netdev.ifindex.get())
    } else if ifname_peer == name {
        Some(ifindex_peer.get())
    } else {
        None
    }
}

pub fn netdev_set_ifindex(m: &mut Manager, netdev: &Rc<NetDev>, message: &mut Message) -> Result {
    macro_rules! refuse {
        ($($arg:tt)+) => { return Err(log_netdev_synthetic!(netdev, LOG_WARNING, Errno::EINVAL, $($arg)+)) };
    }
    if message.message_type() != RTM_NEWLINK {
        refuse!("Cannot set ifindex from unexpected rtnl message type.");
    }
    let family = message.rtnl_get_family().map_err(|e| {
        log_link_warning_errno!(netdev, e, "Failed to get family from received rtnl message")
    })?;
    if family != AF_UNSPEC {
        // IFLA_LINKINFO is only contained in the message with AF_UNSPEC.
        return Ok(());
    }
    let ifindex = message
        .link_get_ifindex()
        .map_err(|e| log_link_warning_errno!(netdev, e, "Could not get ifindex"))?;
    if ifindex <= 0 {
        refuse!("Got invalid ifindex: {ifindex}");
    }
    let received_name = message
        .read_string(IFLA_IFNAME)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Could not get IFNAME"))?;

    if !netdev.vtable().skip_netdev_kind_check {
        message
            .enter_container(IFLA_LINKINFO)
            .map_err(|e| log_link_warning_errno!(netdev, e, "Could not get LINKINFO"))?;
        let received_kind = message
            .read_string(IFLA_INFO_KIND)
            .map_err(|e| log_link_warning_errno!(netdev, e, "Could not get KIND"))?;
        message
            .exit_container()
            .map_err(|e| log_link_warning_errno!(netdev, e, "Could not exit container"))?;
        let kind = netdev.kind.kernel_name();
        if received_kind != kind {
            refuse!("Received newlink with wrong KIND {received_kind}, expected {kind}");
        }
    }
    netdev_set_ifindex_impl(m, netdev, &received_name, ifindex)
}

const HASH_KEY: Id128 = Id128::make("52e145bd006f299621c6306d83710448");

/// The same one for this name on this machine every time. `None` if the kernel shall choose, or somebody else did.
fn netdev_generate_persistent_hw_addr(
    m: &Manager,
    netdev: &NetDev,
    name: &str,
) -> Option<HwAddrData> {
    let vtable = netdev.vtable();
    if !vtable.generate_mac || !matches!(vtable.iftype, ARPHRD_ETHER | ARPHRD_INFINIBAND) {
        return None;
    }

    // If the interface already exists and its MAC address has been set by userspace (e.g. through MACAddress= in the matching
    // .network file, or manually), a generated one would be applied in turns with that on every reload.
    let assigned = netdev.link(m).and_then(|link| {
        link.dev
            .borrow()
            .as_ref()?
            .sysattr_unsigned("addr_assign_type")
            .ok()
    });
    if assigned == Some(NET_ADDR_SET.into()) {
        log_link_debug!(
            netdev,
            "MAC address is already set by userspace, not generating a new one."
        );
        return None;
    }

    let result = net_get_unique_predictable_data_from_name(name, HASH_KEY)
        .map_err(|e| {
            log_link_warning_errno!(
                netdev,
                e,
                "Failed to generate persistent MAC address, ignoring"
            )
        })
        .ok()?
        .to_ne_bytes();

    let length = arphrd_to_hw_addr_len(vtable.iftype);
    let bytes = match length.checked_sub(result.len()) {
        Some(padding) => [&vec![0; padding], result.as_slice()].concat(),
        None => result[..length].to_vec(),
    };
    let a = HwAddrData::new(&bytes).ok()?;
    let unusable = match a.ether() {
        Some(ether) => ether_addr_is_null(&ether) || ether_addr_is_broadcast(&ether),
        None => result == [0; 8],
    };
    if unusable {
        log_link_warning!(
            netdev,
            "Failed to generate persistent MAC address, ignoring."
        );
        return None;
    }
    Some(a)
}

/// The address for an interface called `name`, which is empty if the kernel shall choose. `hw_addr` is what was configured.
pub fn netdev_generate_hw_addr(
    m: &Manager,
    netdev: &NetDev,
    parent: Option<&Link>,
    name: &str,
    hw_addr: Option<&HwAddrData>,
) -> Result<HwAddrData> {
    let mut a = match hw_addr {
        Some(a) if *a == hw_addr_none() => return Ok(HwAddrData::default()),
        Some(a) => a.clone(),
        None => match netdev_generate_persistent_hw_addr(m, netdev, name) {
            Some(a) => a,
            None => return Ok(HwAddrData::default()),
        },
    };
    let parent = parent
        .map(|p| p.hw_addr.borrow().clone())
        .unwrap_or_default();
    net_verify_hardware_address(
        name,
        hw_addr.is_some(),
        netdev.vtable().iftype,
        &parent,
        &mut a,
    )?;
    Ok(a)
}

fn netdev_can_set_mac(m: &Manager, netdev: &NetDev, hw_addr: &HwAddrData) -> bool {
    if hw_addr.bytes().is_empty() {
        return false;
    }
    let Some(link) = netdev.link(m) else {
        return true;
    };
    if *link.hw_addr.borrow() == *hw_addr {
        return false;
    }

    // Some netdevs refuse to update the MAC address even if the interface is not running, e.g. ipvlan. Some others have the
    // IFF_LIVE_ADDR_CHANGE flag and can update it even if the interface is running, e.g. dummy.
    if let Some(can_set_mac) = netdev.vtable().can_set_mac {
        return can_set_mac(netdev);
    }

    // Before v6.5 the kernel refuses to set the MAC address of a running interface even if it is unchanged. The result of
    // netif_running() is mapped to operstate and flags, see rtnl_fill_ifinfo() and dev_get_flags().
    link.kernel_operstate.get() == IF_OPER_DOWN
        && link.flags.get() & (IFF_RUNNING | IFF_LOWER_UP | IFF_DORMANT) == 0
}

fn netdev_can_set_mtu(m: &Manager, netdev: &NetDev, mtu: u32) -> bool {
    if mtu == 0 {
        return false;
    }
    let Some(link) = netdev.link(m) else {
        return true;
    };
    if mtu < link.min_mtu.get() || link.max_mtu.get() < mtu || link.mtu.get() == mtu {
        return false;
    }
    netdev
        .vtable()
        .can_set_mtu
        .is_none_or(|can_set_mtu| can_set_mtu(netdev))
}

fn netdev_create_message(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    if netdev.ifindex.get() <= 0 {
        // Before v6.2 the kernel refuses the message for an existing interface even if the name is unchanged.
        message.append_string(IFLA_IFNAME, &netdev.ifname)?;
    }

    let hw_addr = netdev_generate_hw_addr(
        m,
        netdev,
        link.map(|l| &**l),
        &netdev.ifname,
        netdev.hw_addr.as_ref(),
    )?;
    if netdev_can_set_mac(m, netdev, &hw_addr) {
        log_link_debug!(netdev, "Using MAC address: {}", hw_addr_to_string(&hw_addr));
        message.append_hw_addr(IFLA_ADDRESS, &hw_addr)?;
    }

    if netdev_can_set_mtu(m, netdev, netdev.mtu) {
        message.append_u32(IFLA_MTU, netdev.mtu)?;
    }

    if let Some(link) = link {
        message.append_u32(IFLA_LINK, link.ifindex as u32)?;
    }

    message.open_container(IFLA_LINKINFO)?;
    match netdev.vtable().fill_message_create {
        Some(fill_message_create) => {
            message.open_container_union(IFLA_INFO_DATA, netdev.kind.as_str())?;
            fill_message_create(m, netdev, link, message)?;
            message.close_container()?;
        }
        None => message.append_string(IFLA_INFO_KIND, netdev.kind.as_str())?,
    }
    message.close_container()
}

fn independent_netdev_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    if let Some(create) = netdev.vtable().create {
        create(m, netdev)?;
        log_link_debug!(netdev, "Created");
        return Ok(());
    }

    let rtnl = m.rtnl()?;
    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, netdev.ifindex.get())?;
    netdev_create_message(m, netdev, None, &mut message)?;
    netdev_call_async(&rtnl, &mut message, netdev, netdev_create_handler)?;

    netdev.state.set(NetDevState::Creating);
    log_link_debug!(netdev, "Creating");
    Ok(())
}

/// Sends the message and calls `handler` with the reply.
fn netdev_call_async(
    nl: &EventNetlink<Manager>,
    message: &mut Message,
    netdev: &Rc<NetDev>,
    handler: impl Fn(&mut Manager, &mut Message, &Rc<NetDev>) + 'static,
) -> Result {
    let n = Rc::clone(netdev);
    let handler = Rc::new(move |m: &mut Manager, message: &mut Message| {
        handler(m, message, &n);
        Ok(())
    });
    nl.call_async(message, handler, 0, "").map(drop)
}

fn stacked_netdev_create(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    link: &Rc<Link>,
    req: &Rc<Request>,
) -> Result {
    let rtnl = m.rtnl()?;
    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, netdev.ifindex.get())?;
    netdev_create_message(m, netdev, Some(link), &mut message)?;
    request_call_netlink_async(&rtnl, &mut message, req)?;

    netdev.state.set(NetDevState::Creating);
    log_link_debug!(netdev, "Creating");
    Ok(())
}

fn link_is_ready_to_create_stacked_netdev_one(link: &Rc<Link>, allow_unmanaged: bool) -> bool {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured | LinkState::Unmanaged
    ) {
        return false;
    }
    if link.network().is_none() {
        return allow_unmanaged;
    }
    // If stacked netdevs are created before the underlying interface is activated, then the activation policy for the netdevs
    // is ignored. See https://github.com/systemd/systemd/issues/22593.
    link.set_link_messages.get() == 0 && link.activated.get()
}

fn link_is_ready_to_create_stacked_netdev(m: &Manager, link: &Rc<Link>) -> bool {
    check_ready_for_all_sr_iov_ports(m, link, false, link_is_ready_to_create_stacked_netdev_one)
}

fn netdev_is_ready_to_create(m: &Manager, netdev: &NetDev, link: Option<&Rc<Link>>) -> bool {
    link.is_none_or(|link| link_is_ready_to_create_stacked_netdev(m, link))
        && netdev
            .vtable()
            .is_ready_to_create
            .is_none_or(|is_ready_to_create| is_ready_to_create(m, netdev, link))
}

fn link_check_stacked_netdevs(m: &mut Manager, link: &Rc<Link>) {
    if link.create_stacked_netdev_messages.get() == 0 {
        link.stacked_netdevs_created.set(true);
        log_link_debug!(link, "Stacked netdevs created.");
        link_check_ready(m, link);
    }
}

fn stacked_netdev_process_request(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    netdev: &Rc<NetDev>,
) -> Result<bool> {
    let managed = netdev_is_managed(m, netdev);
    let exists = netdev.vtable().keep_existing && netdev.ifindex.get() > 0;
    if managed && exists {
        // It does not support updating.
        netdev_enter_ready(m, netdev);
    }
    if !managed || exists {
        req.count_down();
        link_check_stacked_netdevs(m, link);
        return Ok(true);
    }

    if !netdev_is_ready_to_create(m, netdev, Some(link)) {
        return Ok(false);
    }
    stacked_netdev_create(m, netdev, link, req)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Failed to create netdev"))?;
    Ok(true)
}

fn create_stacked_netdev_handler(
    m: &mut Manager,
    message: &mut Message,
    link: &Rc<Link>,
    netdev: &Rc<NetDev>,
) {
    if !netdev_handle_reply(netdev, message) {
        link_enter_failed(m, link);
        return;
    }
    netdev_enter_ready(m, netdev);
    link_check_stacked_netdevs(m, link);
}

pub fn link_request_stacked_netdev(
    m: &mut Manager,
    link: &Rc<Link>,
    netdev: &Rc<NetDev>,
) -> Result {
    if !netdev_is_stacked(netdev) {
        return Err(Errno::EINVAL);
    }
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }

    link.stacked_netdevs_created.set(false);
    let n = Rc::clone(netdev);
    let process = move |m: &mut Manager, req: &Rc<Request>, link: &Rc<Link>| {
        stacked_netdev_process_request(m, req, link, &n)
    };
    let n = Rc::clone(netdev);
    let handler = move |m: &mut Manager, message: &mut Message, req: &Rc<Request>| {
        if let Some(link) = req.link().cloned() {
            create_stacked_netdev_handler(m, message, &link, &n);
        }
        Ok(())
    };
    let (new, _) = link_queue_request_full(
        m,
        link,
        RequestType::NetDevStacked,
        RequestObject::NetDev(ByAddress(Rc::clone(netdev))),
        process,
        Some(&link.create_stacked_netdev_messages),
        Some(Rc::new(handler)),
    )
    .map_err(|e| {
        log_link_error_errno!(
            link,
            e,
            "Failed to request stacked netdev '{}'",
            netdev.ifname
        )
    })?;
    if new {
        log_link_debug!(link, "Requested stacked netdev '{}'", netdev.ifname);
    }
    Ok(())
}

fn independent_netdev_process_request(
    m: &mut Manager,
    _req: &Rc<Request>,
    netdev: &Rc<NetDev>,
) -> Result<bool> {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(true);
    }
    if netdev.vtable().keep_existing && netdev.ifindex.get() > 0 {
        // It does not support updating.
        netdev_enter_ready(m, netdev);
        return Ok(true);
    }

    // Either udevd still processes it, or it is removed and the stale information not cleared yet.
    if netdev
        .link(m)
        .is_some_and(|l| matches!(l.state.get(), LinkState::Pending | LinkState::Linger))
    {
        return Ok(false);
    }

    if !netdev_is_ready_to_create(m, netdev, None) {
        return Ok(false);
    }
    independent_netdev_create(m, netdev)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Failed to create netdev"))?;
    Ok(true)
}

fn netdev_request_to_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    // If the state is not the initial one, it was at least tried to configure it before.
    if m.test_mode
        || netdev_is_stacked(netdev)
        || !netdev_is_managed(m, netdev)
        || netdev.state.get() != NetDevState::Loading
    {
        return Ok(());
    }
    netdev_queue_request(m, netdev, independent_netdev_process_request)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Failed to request to create netdev"))?;
    Ok(())
}

/// The sections of all kinds, which are ignored until the kind is known.
const NETDEV_ALL_SECTIONS: &[&str] = &[
    "Match",
    "NetDev",
    "-BareUDP",
    "-BatmanAdvanced",
    "-Bond",
    "-Bridge",
    "-FooOverUDP",
    "-GENEVE",
    "-HSR",
    "-IPoIB",
    "-IPVLAN",
    "-IPVTAP",
    "-L2TP",
    "-L2TPSession",
    "-MACsec",
    "-MACsecReceiveAssociation",
    "-MACsecReceiveChannel",
    "-MACsecTransmitAssociation",
    "-MACVLAN",
    "-MACVTAP",
    "-Peer",
    "-Tap",
    "-Tun",
    "-Tunnel",
    "-VLAN",
    "-VRF",
    "-VXCAN",
    "-VXLAN",
    "-WLAN",
    "-WireGuard",
    "-WireGuardPeer",
    "-Xfrm",
];

/// `dirs` are those for drop-ins. ENOENT if the file is empty, ESTALE if its conditions do not apply.
fn netdev_load_one(m: &Manager, filename: &str, dirs: &[String]) -> Result<NetDev> {
    let empty = null_or_empty_path(filename)
        .map_err(|e| log_warning_errno!(e, "Failed to check if \"{filename}\" is empty"))?;
    if empty {
        log_debug!("Skipping empty file: {filename}");
        return Err(Errno::ENOENT);
    }

    let mut raw = NetDevParser::new(m, None, NetDevData::None);
    raw.parse(filename, dirs, NETDEV_ALL_SECTIONS)?;

    if !condition_test_list_net(&mut raw.conditions, &[], condition_type_to_string, None) {
        log_debug!(
            "{filename}: Conditions in the file do not match the system environment, skipping."
        );
        return Err(Errno::ESTALE);
    }
    let Some(kind) = raw.kind else {
        log_warning!("NetDev has no Kind= configured in \"{filename}\", ignoring.");
        return Err(Errno::EINVAL);
    };
    let without_name = || {
        log_warning!("NetDev without Name= configured in \"{filename}\", ignoring.");
        Errno::EINVAL
    };
    if raw.ifname.is_none() {
        return Err(without_name());
    }

    let vtable = netdev_vtable(kind);
    let mut p = NetDevParser::new(m, Some(kind), (vtable.init)(kind));
    let parsed = p.parse(filename, dirs, vtable.sections)?;

    let mut netdev = NetDev {
        filename: filename.into(),
        dropins: parsed.dropin_files,
        stats_by_path: parsed.stats_by_path,
        description: p.description,
        // The file may have changed in between.
        ifname: p.ifname.ok_or_else(without_name)?.into(),
        kind,
        hw_addr: p.hw_addr,
        mtu: p.mtu,
        state: Cell::new(NetDevState::Loading),
        ifindex: Cell::new(0),
        data: p.data,
    };
    if let Some(config_verify) = vtable.config_verify {
        config_verify(m, &mut netdev, filename)?;
    }

    let at = SyntaxLocation {
        unit: None,
        config_file: Some(filename),
        config_line: 0,
    };
    conf_log!(at, LOG_DEBUG, "Successfully loaded.");
    Ok(netdev)
}

fn netdev_list_files(dirs: &[String]) -> Result<Vec<String>> {
    conf_files_list_strv(Some(".netdev"), None, ConfFilesFlags::WARN, dirs)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate netdev files"))
}

fn netdev_attach_and_request(m: &mut Manager, netdev: &Rc<NetDev>) {
    if netdev_attach(m, netdev)
        .and_then(|()| netdev_request_to_create(m, netdev))
        .is_err()
    {
        netdev_detach(m, netdev);
    }
}

pub fn netdev_load(m: &mut Manager) -> Result {
    let dirs = network_dirs();
    for f in netdev_list_files(&dirs)? {
        if let Ok(netdev) = netdev_load_one(m, &f, &dirs) {
            netdev_attach_and_request(m, &Rc::new(netdev));
        }
    }
    Ok(())
}

pub fn netdev_reload(m: &mut Manager) -> Result {
    let dirs = network_dirs();
    let mut new_netdevs = IndexMap::new();
    for f in netdev_list_files(&dirs)? {
        let Ok(netdev) = netdev_load_one(m, &f, &dirs) else {
            continue;
        };
        let netdev = match netdev_get(m, &netdev.ifname) {
            None => {
                log_link_debug!(netdev, "Found new .netdev file: {}", netdev.filename);
                Rc::new(netdev)
            }
            Some(old) if !stats_by_path_equal(&netdev.stats_by_path, &old.stats_by_path) => {
                log_link_debug!(netdev, "Found updated .netdev file: {}", netdev.filename);
                netdev.ifindex.set(old.ifindex.get());
                Rc::new(netdev)
            }
            Some(old) => old,
        };
        let _ = netdev_attach_name_full(&netdev, &netdev.ifname, &mut new_netdevs);
    }

    netdev_detach_all(m);
    for netdev in new_netdevs.values() {
        netdev_attach_and_request(m, netdev);
    }
    for link in m.links() {
        link_assign_netdev(m, &link);
    }
    Ok(())
}

/// The same netdev may be registered with multiple names.
pub fn netdev_detach_all(m: &mut Manager) {
    while let Some((_, netdev)) = m.netdevs.pop() {
        netdev_detach(m, &netdev);
    }
}

fn config_parse_netdev_kind(c: &ParseContext<'_>, kind: &mut Option<NetDevKind>) -> Result<bool> {
    let rvalue = c.rvalue;
    match (NetDevKind::from_string(rvalue), *kind) {
        (None, _) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Failed to parse netdev kind, ignoring assignment: {rvalue}"
            );
        }
        (Some(k), Some(previous)) if k != previous => conf_log!(
            c,
            LOG_WARNING,
            "Specified netdev kind is different from the previous value '{previous}', ignoring assignment: {rvalue}"
        ),
        (k, _) => *kind = k,
    }
    Ok(false)
}

fn config_parse_netdev_hw_addr(
    c: &ParseContext<'_>,
    hw_addr: &mut Option<HwAddrData>,
) -> Result<bool> {
    if c.rvalue == "none" {
        *hw_addr = Some(hw_addr_none());
        return Ok(false);
    }
    config_parse_hw_addr(c, hw_addr)
}

#[cfg(test)]
#[path = "../tests/netdev.rs"]
mod tests;
