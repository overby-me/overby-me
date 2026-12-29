//! The state of the daemon, and connecting it to the kernel, udev, the bus and the service manager.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use libsystemd_network::sd_dhcp_duid::{SD_DUID_TYPE_EN, SD_DUID_TYPE_UUID};
use libsystemd_network::socket_util::{bpf_jump, bpf_stmt};
use libsystemd_network::tlv_util::TlvFlags;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::capability_util::{CAP_BPF, CAP_SYS_ADMIN, drop_capability};
use sd_basic::daemon_util::{
    NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_reloading, notify_remove_fd_warn,
};
use sd_basic::env_util::getenv_bool;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log_warning_errno_field;
use sd_basic::mount_util::path_is_network_fs_harder;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_is_socket, sd_listen_fds_with_names, sd_notify};
use sd_basic::stat_util::fd_is_read_only_fs;
use sd_bus::bus_util::bus_open_system_watch_bind_with_description;
use sd_bus_shared::bus_locator::{BUS_HOSTNAME, BUS_LOGIN_MGR, BUS_TIMEDATE, BusLocator};
use sd_daemon_shared::bus_event::{
    bus_attach_event, bus_call_async_floating, bus_match_signal_async_floating,
    bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::event_source::{
    SignalHandler, add_memory_pressure, add_signal, add_sigrtmin18,
};
use sd_daemon_shared::{BusMatchHandler, BusReplyHandler, Daemon};
use sd_device::{Device, DeviceMonitor, log_device_warning_errno, udev_available};
use sd_event::Handler;
use sd_net_shared::wifi_util::Nl80211Iftype;
use sd_netlink::NetlinkSlot;
use sd_netlink::linux::*;
use sd_netlink::netlink_types_genl::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::forward::*;
use crate::netdev::tuntap::{manager_add_tuntap_fd, manager_clear_unmanaged_tuntap_fds};
use crate::netdev::{NetDev, netdev_load, netdev_reload};
use crate::networkd_address::manager_rtnl_process_address;
use crate::networkd_address_label::{AddressLabel, manager_request_static_address_labels};
use crate::networkd_address_pool::{AddressPool, address_pool_setup_default};
use crate::networkd_dhcp_common::{Duid, manager_request_product_uuid};
use crate::networkd_dhcp_server::DhcpServerPersistLeases;
use crate::networkd_dhcp4::DhcpClientIdentifier;
use crate::networkd_dns::UseDomains;
use crate::networkd_link::{
    LinkReconfigurationFlag, link_append_to_master, link_check_initialized, link_enter_failed,
    link_free, link_reconfigure, link_reconfigure_full, link_stop_engines,
    manager_rtnl_process_link, manager_udev_process_link,
};
use crate::networkd_manager_bus::MANAGER_OBJECT;
use crate::networkd_manager_varlink::manager_varlink_init;
use crate::networkd_neighbor::manager_rtnl_process_neighbor;
use crate::networkd_network::{
    KeepConfiguration, manager_build_dhcp_pd_subnet_ids, network_load, network_reload,
};
use crate::networkd_nexthop::{NextHop, manager_build_nexthop_ids, manager_rtnl_process_nexthop};
use crate::networkd_queue::{
    RemoveRequestQueue, RequestQueue, manager_process_remove_requests, manager_process_requests,
};
use crate::networkd_resolve_hook::manager_varlink_init_resolve_hook;
use crate::networkd_route::{Route, manager_rtnl_process_route};
use crate::networkd_routing_policy_rule::{RoutingPolicyRule, manager_rtnl_process_rule};
use crate::networkd_serialize::{manager_serialize, manager_set_serialization_fd};
use crate::networkd_speed_meter::{SPEED_METER_DEFAULT_TIME_INTERVAL, manager_start_speed_meter};
use crate::networkd_state_file::{link_save_and_clean, manager_clean_all, manager_save};
use crate::networkd_sysctl::{
    Ipv6PrivacyExtensions, SysctlMonitor, manager_install_sysctl_monitor,
    manager_remove_sysctl_monitor, manager_set_sysctl,
};
use crate::networkd_varlink_metrics::manager_varlink_metrics_init;
use crate::networkd_wifi::{
    manager_genl_process_nl80211_config, manager_genl_process_nl80211_mlme,
};
use crate::networkd_wiphy::{
    Wiphy, manager_genl_process_nl80211_wiphy, manager_udev_process_rfkill,
    manager_udev_process_wiphy,
};
use crate::networkd_wwan::Modem;
use crate::networkd_wwan_bus::{manager_match_mm_signals, manager_notify_mm_bus_connected};
use crate::prelude::*;
use crate::tc::qdisc::manager_rtnl_process_qdisc;
use crate::tc::tclass::{link_enumerate_tclass, manager_rtnl_process_tclass};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagerState {
    Running,
    Terminating,
    Restarting,
    Stopped,
}

/// What a handler of a bus method or property is about.
#[derive(Clone)]
pub enum BusObject {
    Manager,
    Link(Rc<Link>),
    Network(Rc<Network>),
}

/// For the handlers of a table, which know what its objects are.
impl BusObject {
    pub fn link(&self) -> Result<&Rc<Link>> {
        if let Self::Link(link) = self {
            Ok(link)
        } else {
            Err(Errno::EINVAL)
        }
    }

    pub fn network(&self) -> Result<&Rc<Network>> {
        if let Self::Network(network) = self {
            Ok(network)
        } else {
            Err(Errno::EINVAL)
        }
    }
}

pub struct Manager {
    /// The event loop, the connections to the bus (`m.daemon.bus()`) and polkit.
    pub daemon: sd_daemon_shared::Daemon<Manager>,
    /// Missing only while configuration files are tested.
    pub rtnl: Option<EventNetlink<Manager>>,
    /// Opened when needed.
    pub genl: Option<EventNetlink<Manager>>,
    pub nfnl: Option<EventNetlink<Manager>>,
    pub varlink_server: Option<sd_daemon_shared::AttachedServer<Manager>>,
    pub varlink_resolve_hook_server: Option<sd_daemon_shared::AttachedServer<Manager>>,
    pub varlink_metrics_server: Option<sd_daemon_shared::AttachedServer<Manager>>,
    pub query_filter_subscriptions: Vec<sd_daemon_shared::VarlinkLink<Manager>>,
    pub device_monitor: Option<sd_device::DeviceMonitor>,
    pub ethtool_fd: Option<OwnedFd>,
    pub persistent_storage_fd: Option<OwnedFd>,

    pub keep_configuration: Option<KeepConfiguration>,
    pub ipv6_privacy_extensions: Ipv6PrivacyExtensions,

    pub state: Cell<ManagerState>,
    pub test_mode: bool,
    pub enumerating: bool,
    pub dirty: bool,
    pub manage_foreign_routes: bool,
    pub manage_foreign_rules: bool,
    pub manage_foreign_nexthops: bool,
    pub dhcp_server_persist_leases: DhcpServerPersistLeases,

    /// By interface index.
    pub dirty_links: IndexMap<i32, Rc<Link>>,
    pub new_wlan_ifindices: HashSet<i32>,

    pub state_file: String,
    pub operational_state: LinkOperationalState,
    /// `None` before it was determined for the first time.
    pub carrier_state: Option<LinkCarrierState>,
    pub address_state: LinkAddressState,
    pub ipv4_address_state: LinkAddressState,
    pub ipv6_address_state: LinkAddressState,
    pub online_state: Option<LinkOnlineState>,

    pub links_by_index: IndexMap<i32, Rc<Link>>,
    pub links_by_name: HashMap<Rc<str>, Rc<Link>>,
    pub links_by_hw_addr: HashMap<HwAddrData, Rc<Link>>,
    pub links_by_dhcp_pd_subnet_prefix: HashMap<Ipv6Addr, Rc<Link>>,
    pub netdevs: IndexMap<String, Rc<NetDev>>,
    /// By name, in the order of the files.
    pub networks: IndexMap<String, Rc<Network>>,
    pub address_pools: Vec<AddressPool>,
    pub dhcp_pd_subnet_ids: HashSet<u64>,

    /// The default for all protocols.
    pub use_domains: Option<UseDomains>,
    pub dhcp_use_domains: Option<UseDomains>,
    pub dhcp6_use_domains: Option<UseDomains>,
    pub ndisc_use_domains: Option<UseDomains>,

    pub dhcp_client_identifier: Option<DhcpClientIdentifier>,
    pub dhcp_duid: Duid,
    pub dhcp6_duid: Duid,
    pub duid_product_uuid: Duid,
    pub has_product_uuid: bool,
    pub product_uuid_requested: bool,

    pub dhcp_relay: Option<Rc<DhcpRelay>>,
    pub dhcp_relay_server_address: Option<IpAddr>,
    pub dhcp_relay_override_server_id: bool,
    pub dhcp_relay_remote_id: Vec<u8>,
    pub dhcp_relay_extra_options: Tlv,

    pub dynamic_hostname: Option<String>,
    pub dynamic_timezone: Option<String>,

    pub rules: IndexSet<Rc<RoutingPolicyRule>>,
    pub nexthops_by_id: IndexMap<u32, Rc<NextHop>>,
    /// Those that .network files ask for.
    pub nexthop_ids: HashSet<u32>,
    pub routes: IndexSet<Rc<Route>>,
    pub address_labels_by_section: IndexMap<ConfigSection, Rc<AddressLabel>>,
    pub static_address_label_messages: Counter,
    pub static_address_labels_configured: bool,

    pub route_table_numbers_by_name: HashMap<String, u32>,
    pub route_table_names_by_number: HashMap<u32, String>,

    pub wiphy_by_index: HashMap<u32, Rc<Wiphy>>,
    pub wiphy_by_name: HashMap<String, Rc<Wiphy>>,

    pub slot_mm: Option<sd_daemon_shared::BusSlot<Manager>>,
    pub modems_by_path: HashMap<String, Rc<Modem>>,

    pub use_speed_meter: bool,
    pub speed_meter_event_source: Option<sd_event::SourceId>,
    pub speed_meter_interval_usec: Usec,
    pub speed_meter_usec_new: Usec,
    pub speed_meter_usec_old: Usec,

    pub request_queued: bool,
    pub request_queue: RequestQueue,
    pub remove_request_queue: RemoveRequestQueue,

    pub tuntap_fds_by_name: HashMap<String, OwnedFd>,

    /// The links that are still to be reconfigured before the last request to reload is answered.
    pub reloading: Counter,
    pub serialization_fd: Option<OwnedFd>,

    /// IPv4 and IPv6.
    pub ip_forwarding: [Option<bool>; 2],

    /// What we wrote to sysctls, by path, to notice when somebody else changes them.
    pub sysctl_shadow: HashMap<String, String>,
    pub sysctl_monitor: Option<SysctlMonitor>,
}

sd_daemon_shared::application!(Manager, daemon, Object = BusObject, LinkData = ());

impl Manager {
    /// ENOTCONN while configuration files are tested.
    pub fn rtnl(&self) -> Result<EventNetlink<Manager>> {
        self.rtnl.clone().ok_or(Errno::ENOTCONN)
    }

    /// A copy, so that the list can change meanwhile.
    pub fn links(&self) -> Vec<Rc<Link>> {
        self.links_by_index.values().cloned().collect()
    }

    pub fn routes(&self) -> Vec<Rc<Route>> {
        self.routes.iter().cloned().collect()
    }

    pub fn nexthops(&self) -> Vec<Rc<NextHop>> {
        self.nexthops_by_id.values().cloned().collect()
    }

    pub fn rules(&self) -> Vec<Rc<RoutingPolicyRule>> {
        self.rules.iter().cloned().collect()
    }
}

/// The size of the queues of the netlink sockets.
const RCVBUF_SIZE: usize = 128 * 1024 * 1024;

const NL80211_MULTICAST_GROUP_CONFIG: &str = "config";
const NL80211_MULTICAST_GROUP_MLME: &str = "mlme";

pub static BUS_OBJECTS: [BusObjectImplementation<Manager, BusObject>; 2] =
    [MANAGER_OBJECT, log_control_object()];

fn match_prepare_for_sleep(m: &mut Manager, message: &sd_bus::Message) {
    match message.read::<bool>() {
        Err(e) => {
            log_error_errno!(e, "Failed to parse bus message");
        }
        Ok(true) => {}
        Ok(false) => {
            log_debug!("Coming back from suspend, reconfiguring all connections...");
            for link in m.links() {
                let _ = link_reconfigure(m, &link, LinkReconfigurationFlag::UNCONDITIONALLY);
            }
        }
    }
}

fn on_connected(m: &mut Manager) {
    // These may have come from DHCP before there was a bus.
    if let Some(hostname) = m.dynamic_hostname.clone() {
        let _ = manager_set_hostname(m, Some(&hostname));
    }
    if let Some(tz) = m.dynamic_timezone.clone() {
        let _ = manager_set_timezone(m, &tz);
    }
    if m.product_uuid_requested {
        let _ = manager_request_product_uuid(m);
    }
    let _ = manager_notify_mm_bus_connected(m);
}

fn manager_connect_bus(m: &mut Manager) -> Result {
    let bus = bus_open_system_watch_bind_with_description(Some("bus-api-network"))
        .map_err(|e| log_error_errno!(e, "Failed to connect to bus"))?;

    let objects = m.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &BusObject::Manager))?;

    bus_attach_event(m, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(m, &bus, "org.freedesktop.network1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;

    let local = Some("org.freedesktop.DBus.Local");
    let connected: BusMatchHandler<Manager> = Rc::new(|m, _| {
        on_connected(m);
        false
    });
    bus_match_signal_async_floating(m, &bus, local, None, local, Some("Connected"), connected)
        .map_err(|e| log_error_errno!(e, "Failed to request match on Connected signal"))?;

    let sleep: BusMatchHandler<Manager> = Rc::new(|m, message| {
        match_prepare_for_sleep(m, message);
        false
    });
    let BusLocator {
        destination,
        path,
        interface,
    } = BUS_LOGIN_MGR;
    if let Err(e) = bus_match_signal_async_floating(
        m,
        &bus,
        Some(destination),
        Some(path),
        Some(interface),
        Some("PrepareForSleep"),
        sleep,
    ) {
        log_warning_errno!(e, "Failed to request match for PrepareForSleep, ignoring");
    }

    let _ = manager_match_mm_signals(m);
    Ok(())
}

fn manager_process_uevent(m: &mut Manager, device: &Device) {
    let action = match device.action() {
        Ok(action) => action,
        Err(e) => {
            log_device_warning_errno!(device, e, "Failed to get udev action, ignoring");
            return;
        }
    };
    let r = match device.subsystem().as_deref() {
        Ok("net") => manager_udev_process_link(m, device, action),
        Ok("ieee80211") => manager_udev_process_wiphy(m, device, action),
        Ok("rfkill") => manager_udev_process_rfkill(m, device, action),
        _ => Ok(()),
    };
    if let Err(e) = r {
        log_device_warning_errno!(device, e, "Failed to process \"{action}\" uevent, ignoring");
    }
}

fn manager_connect_udev(m: &mut Manager) -> Result {
    // In containers there is no udev. The devices are initialized before they are moved there.
    if !udev_available() {
        return Ok(());
    }
    let mut monitor = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to initialize device monitor"))?;
    for subsystem in ["net", "ieee80211", "rfkill"] {
        monitor.filter_add_match_subsystem_devtype(subsystem, None);
    }
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;

    let handler: Handler<Manager> = Rc::new(|m, _, _| {
        let Some(monitor) = &mut m.device_monitor else {
            return Ok(());
        };
        if let Ok(Some(device)) = monitor.receive() {
            manager_process_uevent(m, &device);
        }
        Ok(())
    });
    let source = m
        .daemon
        .event
        .add_io(monitor.fd().as_raw_fd(), libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to attach event to device monitor"))?;
    m.daemon.event.set_description(source, "sd-device-monitor");
    m.device_monitor = Some(monitor);
    Ok(())
}

/// What the service manager passed.
#[derive(Default)]
struct ListenFds {
    rtnl: Option<OwnedFd>,
    varlink: Option<OwnedFd>,
    varlink_metrics: Option<OwnedFd>,
    resolve_hook: Option<OwnedFd>,
}

fn manager_listen_fds(m: &mut Manager) -> Result<ListenFds> {
    let mut found = ListenFds::default();
    for (raw, name) in (SD_LISTEN_FDS_START..).zip(sd_listen_fds_with_names(true)?) {
        // SAFETY: the service manager opened it for us, and the environment that says so was unset.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        let mut multiple_rtnl = false;
        if sd_is_socket(fd.as_fd(), libc::AF_NETLINK, libc::SOCK_RAW, None) == Ok(true) {
            if found.rtnl.is_none() {
                found.rtnl = Some(fd);
                continue;
            }
            log_debug!("Received multiple netlink sockets, ignoring.");
            multiple_rtnl = true;
        }
        let known = match name.as_str() {
            _ if multiple_rtnl => None,
            "varlink" => Some(&mut found.varlink),
            "varlink-metrics" => Some(&mut found.varlink_metrics),
            "resolve-hook" => Some(&mut found.resolve_hook),
            _ => None,
        };
        if let Some(slot) = known {
            *slot = Some(fd);
            continue;
        }

        let unused = if multiple_rtnl {
            Err(fd)
        } else {
            manager_set_serialization_fd(m, fd, &name)
                .or_else(|fd| manager_add_tuntap_fd(m, fd, &name))
        };
        if let Err(fd) = unused {
            drop(fd);
            if !m.test_mode {
                let _ = notify_remove_fd_warn(&name);
            }
        }
    }
    Ok(found)
}

fn manager_connect_genl(m: &mut Manager) -> Result {
    let genl = EventNetlink::new(Netlink::open_genl()?);
    m.genl = Some(genl.clone());

    if let Err(e) = genl.increase_rxbuf(RCVBUF_SIZE) {
        log_warning_errno!(
            e,
            "Failed to increase receive buffer size for general netlink socket, ignoring"
        );
    }
    genl.attach_event(m, 0)?;

    // A kernel without support for wireless networks does not have the family.
    let ignore_missing = |r: Result<NetlinkSlot>| match r {
        Err(Errno::EOPNOTSUPP) => Ok(()),
        r => r.map(drop),
    };
    ignore_missing(genl.genl_add_match(
        NL80211_GENL_NAME,
        NL80211_MULTICAST_GROUP_CONFIG,
        0,
        Rc::new(manager_genl_process_nl80211_config),
        "network-genl_process_nl80211_config",
    ))?;
    ignore_missing(genl.genl_add_match(
        NL80211_GENL_NAME,
        NL80211_MULTICAST_GROUP_MLME,
        0,
        Rc::new(manager_genl_process_nl80211_mlme),
        "network-genl_process_nl80211_mlme",
    ))
}

fn manager_connect_nfnl(m: &mut Manager) -> Result {
    let nfnl = match Netlink::open_nfnl() {
        Ok(nl) => EventNetlink::new(nl),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to open nftables netlink socket. IPMasquerade= and NFTSet= settings will not be applied. Ignoring"
            );
            return Ok(());
        }
    };
    m.nfnl = Some(nfnl.clone());
    if let Err(e) = nfnl.increase_rxbuf(RCVBUF_SIZE) {
        log_warning_errno!(
            e,
            "Failed to increase receive buffer size for nftables netlink socket, ignoring"
        );
    }
    nfnl.attach_event(m, 0)
}

/// Keeps notifications about neighbors that the kernel found by itself away, of which there can be very many: a classic BPF
/// program that only lets those pass that are permanent, besides everything that is not about neighbors.
fn manager_setup_rtnl_filter(rtnl: &Netlink) -> Result {
    const NLMSG_HDRLEN: u32 = 16;
    const NLMSG_TYPE: u32 = 4;
    const NLMSG_FLAGS: u32 = 6;
    const NDMSG_SIZE: u32 = 12;
    const NDM_STATE: u32 = 8;
    let load_length = bpf_stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_LEN, 0);
    let load_u16 = |offset| bpf_stmt(libc::BPF_LD | libc::BPF_H | libc::BPF_ABS, offset);
    let at_least = |k| bpf_jump(libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K, k, 1, 0);
    let equal = |k: u16, jt| {
        bpf_jump(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            k.to_be().into(),
            jt,
            0,
        )
    };
    let has_bit = |k: u16, jt, jf| {
        bpf_jump(
            libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
            k.to_be().into(),
            jt,
            jf,
        )
    };
    let reject = bpf_stmt(libc::BPF_RET | libc::BPF_K, 0);
    let accept = bpf_stmt(libc::BPF_RET | libc::BPF_K, u32::MAX);

    rtnl.attach_filter(&[
        load_length,
        at_least(NLMSG_HDRLEN),
        reject,
        load_u16(NLMSG_FLAGS),
        has_bit(libc::NLM_F_MULTI as u16, 0, 1),
        accept,
        load_u16(NLMSG_TYPE),
        equal(RTM_NEWNEIGH, 2),
        equal(RTM_DELNEIGH, 1),
        accept,
        load_length,
        at_least(NLMSG_HDRLEN + NDMSG_SIZE),
        reject,
        load_u16(NLMSG_HDRLEN + NDM_STATE),
        has_bit(NUD_PERMANENT, 1, 0),
        reject,
        accept,
    ])
}

fn manager_connect_rtnl(m: &mut Manager, fd: Option<OwnedFd>) -> Result {
    let is_ours = fd.is_none();
    let rtnl = EventNetlink::new(fd.map_or_else(Netlink::open, Netlink::open_fd)?);
    m.rtnl = Some(rtnl.clone());

    // The .socket unit has a setting for the size, too.
    if is_ours && let Err(e) = rtnl.increase_rxbuf(RCVBUF_SIZE) {
        log_warning_errno!(
            e,
            "Failed to increase receive buffer size for rtnl socket, ignoring"
        );
    }
    rtnl.attach_event(m, 0)?;

    type Process = fn(&mut Manager, &mut Message) -> Result<bool>;
    let matches: [(u16, u16, Process, &'static str); 8] = [
        (
            RTM_NEWLINK,
            RTM_DELLINK,
            manager_rtnl_process_link,
            "network-rtnl_process_link",
        ),
        (
            RTM_NEWQDISC,
            RTM_DELQDISC,
            manager_rtnl_process_qdisc,
            "network-rtnl_process_qdisc",
        ),
        (
            RTM_NEWTCLASS,
            RTM_DELTCLASS,
            manager_rtnl_process_tclass,
            "network-rtnl_process_tclass",
        ),
        (
            RTM_NEWADDR,
            RTM_DELADDR,
            manager_rtnl_process_address,
            "network-rtnl_process_address",
        ),
        (
            RTM_NEWNEIGH,
            RTM_DELNEIGH,
            manager_rtnl_process_neighbor,
            "network-rtnl_process_neighbor",
        ),
        (
            RTM_NEWROUTE,
            RTM_DELROUTE,
            manager_rtnl_process_route,
            "network-rtnl_process_route",
        ),
        (
            RTM_NEWRULE,
            RTM_DELRULE,
            manager_rtnl_process_rule,
            "network-rtnl_process_rule",
        ),
        (
            RTM_NEWNEXTHOP,
            RTM_DELNEXTHOP,
            manager_rtnl_process_nexthop,
            "network-rtnl_process_nexthop",
        ),
    ];
    for (new, del, process, description) in matches {
        rtnl.add_match(new, Rc::new(process), description)?;
        rtnl.add_match(del, Rc::new(process), description)?;
    }
    manager_setup_rtnl_filter(&rtnl)
}

fn has_replies_pending(m: &Manager) -> bool {
    [&m.rtnl, &m.genl, &m.nfnl]
        .into_iter()
        .flatten()
        .any(|nl| nl.reply_callback_count() > 0)
}

/// Runs after everything else.
fn manager_post_handler(m: &mut Manager) {
    // Before stopping, too: leases that are given up have to be removed. https://github.com/systemd/systemd/issues/34837
    let _ = manager_process_remove_requests(m);

    match m.state.get() {
        ManagerState::Running => {
            let _ = manager_process_requests(m);
            let _ = manager_clean_all(m);
        }
        ManagerState::Terminating | ManagerState::Restarting => {
            if m.remove_request_queue.is_empty() && !has_replies_pending(m) {
                let _ = manager_serialize(m);
                m.state.set(ManagerState::Stopped);
                m.daemon.exit(0);
            }
        }
        ManagerState::Stopped => {}
    }
}

fn manager_stop(m: &mut Manager, state: ManagerState) {
    if m.state.get() != ManagerState::Running {
        log_debug!(
            "Already terminating or restarting systemd-networkd, refusing further operation request."
        );
        return;
    }
    let what = if state == ManagerState::Restarting {
        "Restart"
    } else {
        "Terminate"
    };
    log_debug!("{what} operation initiated.");
    let _ = sd_notify(false, NOTIFY_STOPPING_MESSAGE);
    m.state.set(state);

    for link in m.links() {
        let _ = link_stop_engines(m, &link, true);
    }
}

fn manager_set_keep_configuration(m: &mut Manager) {
    if in_initrd() {
        log_debug!(
            "Running in initrd, keep dynamically assigned configurations on stopping networkd by default."
        );
        m.keep_configuration = Some(KeepConfiguration::DYNAMIC_ON_STOP);
        return;
    }
    match path_is_network_fs_harder("/") {
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to detect if root is network filesystem, assuming not"
            );
        }
        Ok(false) => m.keep_configuration = None,
        Ok(true) => {
            log_debug!("Running on network filesystem, enabling KeepConfiguration= by default.");
            m.keep_configuration = Some(KeepConfiguration::YES);
        }
    }
}

fn add_signals(m: &mut Manager) {
    let event = &mut m.daemon.event;
    for (signo, state) in [
        (libc::SIGTERM, ManagerState::Terminating),
        (libc::SIGINT, ManagerState::Terminating),
        (libc::SIGUSR2, ManagerState::Restarting),
    ] {
        let _ = add_signal(event, signo, Rc::new(move |m, _| manager_stop(m, state)));
    }
    let reload: SignalHandler<Manager> = Rc::new(|m, _| {
        let _ = manager_reload(m, None, true);
    });
    let _ = add_signal(event, libc::SIGHUP, reload);
    let _ = add_sigrtmin18(event);
    if let Err(e) = add_memory_pressure(event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
}

pub fn manager_setup(m: &mut Manager) -> Result {
    m.daemon.set_watchdog();
    add_signals(m);
    m.daemon.event.add_post(Rc::new(|m, _, _| {
        manager_post_handler(m);
        Ok(())
    }))?;

    let fds = manager_listen_fds(m)?;
    manager_connect_rtnl(m, fds.rtnl)?;
    manager_connect_genl(m)?;
    manager_connect_nfnl(m)?;
    if m.test_mode {
        return Ok(());
    }

    manager_varlink_init(m, fds.varlink)?;
    manager_varlink_metrics_init(m, fds.varlink_metrics)?;
    manager_varlink_init_resolve_hook(m, fds.resolve_hook)?;
    manager_connect_bus(m)?;
    manager_connect_udev(m)?;
    address_pool_setup_default(m);
    manager_set_keep_configuration(m);
    m.state_file = "/run/systemd/netif/state".into();
    Ok(())
}

fn persistent_storage_open() -> Option<OwnedFd> {
    const PATH: &str = "/var/lib/systemd/network/";
    match getenv_bool("SYSTEMD_NETWORK_PERSISTENT_STORAGE_READY") {
        Ok(true) => {}
        Ok(false) | Err(Errno::ENXIO) => return None,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to parse $SYSTEMD_NETWORK_PERSISTENT_STORAGE_READY environment variable, ignoring"
            );
            return None;
        }
    }
    let fd = open(PATH, OFlag::O_CLOEXEC | OFlag::O_DIRECTORY, Mode::empty())
        .inspect_err(|e| {
            log_debug_errno!(*e, "Failed to open {PATH}, ignoring");
        })
        .ok()?;
    match fd_is_read_only_fs(fd.as_fd()) {
        Ok(false) => Some(fd),
        Ok(true) => {
            log_debug!("The directory {PATH} is on read-only filesystem.");
            None
        }
        Err(e) => {
            log_debug_errno!(e, "Failed to check if {PATH} is writable");
            None
        }
    }
}

pub fn manager_new(test_mode: bool) -> Result<Manager> {
    let duid = |duid_type| Duid {
        duid_type: Some(duid_type),
        ..Default::default()
    };
    Ok(Manager {
        daemon: Daemon::new()?,
        rtnl: None,
        genl: None,
        nfnl: None,
        varlink_server: None,
        varlink_resolve_hook_server: None,
        varlink_metrics_server: None,
        query_filter_subscriptions: Vec::new(),
        device_monitor: None,
        ethtool_fd: None,
        persistent_storage_fd: persistent_storage_open(),
        keep_configuration: None,
        ipv6_privacy_extensions: Ipv6PrivacyExtensions::No,
        state: Cell::new(ManagerState::Running),
        test_mode,
        enumerating: false,
        dirty: false,
        manage_foreign_routes: true,
        manage_foreign_rules: true,
        manage_foreign_nexthops: true,
        dhcp_server_persist_leases: DhcpServerPersistLeases::Yes,
        dirty_links: IndexMap::new(),
        new_wlan_ifindices: HashSet::new(),
        state_file: String::new(),
        operational_state: LinkOperationalState::Missing,
        carrier_state: None,
        address_state: LinkAddressState::Off,
        ipv4_address_state: LinkAddressState::Off,
        ipv6_address_state: LinkAddressState::Off,
        online_state: None,
        links_by_index: IndexMap::new(),
        links_by_name: HashMap::new(),
        links_by_hw_addr: HashMap::new(),
        links_by_dhcp_pd_subnet_prefix: HashMap::new(),
        netdevs: IndexMap::new(),
        networks: IndexMap::new(),
        address_pools: Vec::new(),
        dhcp_pd_subnet_ids: HashSet::new(),
        // C leaves this one at 0, unlike the others.
        use_domains: Some(UseDomains::No),
        dhcp_use_domains: None,
        dhcp6_use_domains: None,
        ndisc_use_domains: None,
        dhcp_client_identifier: Some(DhcpClientIdentifier::Duid),
        dhcp_duid: duid(SD_DUID_TYPE_EN),
        dhcp6_duid: duid(SD_DUID_TYPE_EN),
        duid_product_uuid: duid(SD_DUID_TYPE_UUID),
        has_product_uuid: false,
        product_uuid_requested: false,
        dhcp_relay: None,
        dhcp_relay_server_address: None,
        dhcp_relay_override_server_id: false,
        dhcp_relay_remote_id: Vec::new(),
        dhcp_relay_extra_options: Tlv::new(TlvFlags::DHCP4_SUBOPTION),
        dynamic_hostname: None,
        dynamic_timezone: None,
        rules: IndexSet::new(),
        nexthops_by_id: IndexMap::new(),
        nexthop_ids: HashSet::new(),
        routes: IndexSet::new(),
        address_labels_by_section: IndexMap::new(),
        static_address_label_messages: Counter::default(),
        static_address_labels_configured: false,
        route_table_numbers_by_name: HashMap::new(),
        route_table_names_by_number: HashMap::new(),
        wiphy_by_index: HashMap::new(),
        wiphy_by_name: HashMap::new(),
        slot_mm: None,
        modems_by_path: HashMap::new(),
        use_speed_meter: false,
        speed_meter_event_source: None,
        speed_meter_interval_usec: SPEED_METER_DEFAULT_TIME_INTERVAL,
        speed_meter_usec_new: 0,
        speed_meter_usec_old: 0,
        request_queued: false,
        request_queue: RequestQueue::default(),
        remove_request_queue: RemoveRequestQueue::default(),
        tuntap_fds_by_name: HashMap::new(),
        reloading: Counter::default(),
        serialization_fd: None,
        ip_forwarding: [None; 2],
        sysctl_shadow: HashMap::new(),
        sysctl_monitor: None,
    })
}

pub fn manager_free(m: &mut Manager) {
    // sd-varlink closes the connections when the event loop ends, as sd-bus does: nothing of what follows is to be sent.
    for server in [
        m.varlink_server.take(),
        m.varlink_resolve_hook_server.take(),
        m.varlink_metrics_server.take(),
    ]
    .into_iter()
    .flatten()
    {
        for link in server.server.links() {
            let _ = link.flush();
        }
        server.free(m);
    }

    manager_remove_sysctl_monitor(m);

    // Requests and callbacks have links, links have engines, and engines have callbacks that have links.
    for req in m.request_queue.list() {
        request_detach(m, &req);
    }
    m.remove_request_queue.clear();
    m.dirty_links.clear();
    m.links_by_name.clear();
    m.links_by_hw_addr.clear();
    m.links_by_dhcp_pd_subnet_prefix.clear();
    for (_, link) in std::mem::take(&mut m.links_by_index) {
        if !link.state_file.is_empty() {
            let _ = std::fs::remove_file(&link.state_file);
        }
        link_free(m, &link);
    }
    for nl in [m.rtnl.take(), m.genl.take(), m.nfnl.take()]
        .into_iter()
        .flatten()
    {
        nl.detach_event(m);
    }
    m.dhcp_relay = None;
    m.routes.clear();
    m.nexthops_by_id.clear();
}

pub fn manager_start(m: &mut Manager) -> Result {
    log_debug!("Starting...");
    let _ = manager_install_sysctl_monitor(m);

    // These are needed to load BPF programs only.
    for (capability, name) in [(CAP_SYS_ADMIN, "CAP_SYS_ADMIN"), (CAP_BPF, "CAP_BPF")] {
        if let Err(e) = drop_capability(capability) {
            log_warning_errno!(e, "Failed to drop {name}, ignoring");
        }
    }

    manager_set_sysctl(m);
    manager_request_static_address_labels(m)?;
    manager_start_speed_meter(m)
        .map_err(|e| log_error_errno!(e, "Failed to initialize speed meter"))?;

    for link in m.links() {
        if link.state.get() != LinkState::Pending {
            continue;
        }
        if let Err(e) = link_check_initialized(m, &link) {
            log_link_warning_errno!(link, e, "Failed to check if link is initialized");
            link_enter_failed(m, &link);
        }
    }

    // From now on they are written after everything that makes them dirty.
    if let Err(e) = manager_save(m) {
        log_warning_errno!(e, "Failed to update state file {}, ignoring", m.state_file);
    }
    for link in m.links() {
        if let Err(e) = link_save_and_clean(m, &link) {
            log_link_warning_errno!(
                link,
                e,
                "Failed to update link state file {}, ignoring",
                link.state_file
            );
        }
    }

    log_debug!("Started.");
    Ok(())
}

pub fn manager_load_config(m: &mut Manager) -> Result {
    log_debug!("Loading...");
    netdev_load(m).map_err(|e| log_debug_errno!(e, "Failed to load .netdev files"))?;
    manager_clear_unmanaged_tuntap_fds(m);
    m.networks =
        network_load(m).map_err(|e| log_debug_errno!(e, "Failed to load .network files"))?;
    manager_build_dhcp_pd_subnet_ids(m)
        .map_err(|e| log_debug_errno!(e, "Failed to build DHCP-PD subnet ID map"))?;
    manager_build_nexthop_ids(m)
        .map_err(|e| log_debug_errno!(e, "Failed to build nexthop ID map"))?;
    log_debug!("Loaded.");
    Ok(())
}

pub fn manager_enumerate_internal(
    m: &mut Manager,
    nl: &Netlink,
    req: &mut Message,
    process: fn(&mut Manager, &mut Message) -> Result<bool>,
) -> Result {
    req.set_request_dump(true)?;
    let mut reply = nl.call_dump(req, 0)?;

    let mut ret = Ok(());
    m.enumerating = true;
    for one in &mut reply {
        let r = process(m, one).map(drop);
        ret = ret.and(r);
    }
    m.enumerating = false;
    ret
}

fn manager_enumerate_links(m: &mut Manager) -> Result {
    let rtnl = m.rtnl()?;
    let mut req = Message::new_link(&rtnl, RTM_GETLINK, 0)?;
    manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_link)?;

    let mut req = Message::new_link(&rtnl, RTM_GETLINK, 0)?;
    req.link_set_family(libc::AF_BRIDGE)?;
    manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_link)?;

    // Slaves that came before their master could not register with it.
    for link in m.links() {
        link_append_to_master(m, &link);
    }
    Ok(())
}

/// TC classes can be enumerated only per link, see tc_dump_tclass() in the kernel's net/sched/sched_api.c.
fn manager_enumerate_tclass(m: &mut Manager) -> Result {
    let mut ret = Ok(());
    for link in m.links() {
        let r = link_enumerate_tclass(m, &link, 0);
        ret = ret.and(r);
    }
    ret
}

fn manager_enumerate_nl80211(
    m: &mut Manager,
    command: u8,
    process: fn(&mut Manager, &mut Message) -> Result<bool>,
) -> Result {
    let genl = m.genl.clone().ok_or(Errno::ENOTCONN)?;
    let mut req = genl.genl_message_new(NL80211_GENL_NAME, command)?;
    manager_enumerate_internal(m, &genl, &mut req, process)
}

fn manager_enumerate_nl80211_mlme(m: &mut Manager) -> Result {
    let genl = m.genl.clone().ok_or(Errno::ENOTCONN)?;
    for link in m.links() {
        if link.wlan_iftype.get() != Nl80211Iftype::Station {
            continue;
        }
        let mut req = genl.genl_message_new(NL80211_GENL_NAME, NL80211_CMD_GET_STATION)?;
        req.append_u32(NL80211_ATTR_IFINDEX, link.ifindex as u32)?;
        manager_enumerate_internal(m, &genl, &mut req, manager_genl_process_nl80211_mlme)?;
    }
    Ok(())
}

pub fn manager_enumerate(m: &mut Manager) -> Result {
    log_debug!("Enumerating...");
    let failed =
        |what: &'static str| move |e: Errno| log_error_errno!(e, "Could not enumerate {what}");
    /// For what the kernel can be built without.
    fn optional(r: Result, what: &str, what_failed: &str) -> Result {
        match r {
            Err(Errno::EOPNOTSUPP) => {
                log_debug_errno!(Errno::EOPNOTSUPP, "Could not enumerate {what}, ignoring");
                Ok(())
            }
            r => r.map_err(|e| log_error_errno!(e, "Could not enumerate {what_failed}")),
        }
    }

    let rtnl = m.rtnl()?;
    manager_enumerate_links(m).map_err(failed("links"))?;

    let r = Message::new_traffic_control(&rtnl, RTM_GETQDISC, 0, 0, 0).and_then(|mut req| {
        manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_qdisc)
    });
    optional(r, "QDiscs", "QDisc")?;
    optional(manager_enumerate_tclass(m), "TClasses", "TClass")?;

    Message::new_addr(&rtnl, RTM_GETADDR, 0, 0)
        .and_then(|mut req| {
            manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_address)
        })
        .map_err(failed("addresses"))?;
    Message::new_neigh(&rtnl, RTM_GETNEIGH, 0, AF_UNSPEC)
        .and_then(|mut req| {
            manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_neighbor)
        })
        .map_err(failed("neighbors"))?;
    if m.manage_foreign_nexthops {
        Message::new_nexthop(&rtnl, RTM_GETNEXTHOP, 0, 0)
            .and_then(|mut req| {
                manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_nexthop)
            })
            .map_err(failed("nexthops"))?;
    }
    if m.manage_foreign_routes {
        Message::new_route(&rtnl, RTM_GETROUTE, 0, 0)
            .and_then(|mut req| {
                manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_route)
            })
            .map_err(failed("routes"))?;
    }
    if m.manage_foreign_rules {
        let r = Message::new_routing_policy_rule(&rtnl, RTM_GETRULE, 0).and_then(|mut req| {
            manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_rule)
        });
        optional(r, "routing policy rules", "routing policy rules")?;
    }

    let r = manager_enumerate_nl80211(m, NL80211_CMD_GET_WIPHY, manager_genl_process_nl80211_wiphy);
    optional(r, "wireless LAN phy", "wireless LAN phy")?;
    let r = manager_enumerate_nl80211(
        m,
        NL80211_CMD_GET_INTERFACE,
        manager_genl_process_nl80211_config,
    );
    optional(r, "wireless LAN interfaces", "wireless LAN interfaces")?;
    optional(
        manager_enumerate_nl80211_mlme(m),
        "wireless LAN stations",
        "wireless LAN stations",
    )?;

    log_debug!("Enumeration completed.");
    Ok(())
}

/// Calls a method that sets something to a string, without asking the user for permission. Returns false if there is no bus yet.
fn set_by_bus(
    m: &mut Manager,
    locator: &BusLocator<'_>,
    method: &str,
    value: &str,
    what: &'static str,
) -> Result<bool> {
    let Some(bus) = m.daemon.bus().filter(|bus| bus.is_ready()) else {
        return Ok(false);
    };
    let handler: BusReplyHandler<Manager> = Rc::new(move |_, reply| {
        if let Some(e) = reply.error() {
            log_warning_errno_field!(e, "Could not set {what}: {}", e.bus_error_message());
        }
    });
    let mut message = bus.new_method_call(
        Some(locator.destination),
        locator.path,
        Some(locator.interface),
        method,
    )?;
    message.append_args(&(value, false))?;
    bus_call_async_floating(m, &bus, message, 0, handler)?;
    Ok(true)
}

pub fn manager_set_hostname(m: &mut Manager, hostname: Option<&str>) -> Result {
    log_debug!(
        "Setting transient hostname: '{}'",
        hostname.unwrap_or("n/a")
    );
    m.dynamic_hostname = hostname.map(str::to_owned);

    let sent = set_by_bus(
        m,
        &BUS_HOSTNAME,
        "SetHostname",
        hostname.unwrap_or_default(),
        "hostname",
    )
    .map_err(|e| log_error_errno!(e, "Could not set transient hostname"))?;
    if !sent {
        log_debug!("Not connected to system bus, setting system hostname later.");
    }
    Ok(())
}

pub fn manager_set_timezone(m: &mut Manager, tz: &str) -> Result {
    log_debug!("Setting system timezone: '{tz}'");
    m.dynamic_timezone = Some(tz.to_owned());

    let sent = set_by_bus(m, &BUS_TIMEDATE, "SetTimezone", tz, "timezone")
        .map_err(|e| log_error_errno!(e, "Could not set timezone"))?;
    if !sent {
        log_debug!("Not connected to system bus, setting system timezone later.");
    }
    Ok(())
}

fn manager_reload_files(m: &mut Manager) -> Result {
    netdev_reload(m).map_err(|e| log_debug_errno!(e, "Failed to reload .netdev files"))?;
    network_reload(m).map_err(|e| log_debug_errno!(e, "Failed to reload .network files"))
}

/// Refused with ESHUTDOWN while stopping.
pub fn manager_reload(
    m: &mut Manager,
    reply: Option<&ReloadReply>,
    reconfigure_links: bool,
) -> Result {
    if m.state.get() != ManagerState::Running {
        return Err(Errno::ESHUTDOWN);
    }
    log_debug!("Reloading...");
    let _ = notify_reloading();

    let r = manager_reload_files(m);
    if r.is_ok() {
        if reconfigure_links {
            let counter = reply.is_some().then(|| m.reloading.clone());
            for link in m.links() {
                let flags = LinkReconfigurationFlag::empty();
                let _ = link_reconfigure_full(m, &link, flags, reply.cloned(), counter.as_ref());
            }
        }
        log_debug!("Reloaded.");
    }
    let _ = sd_notify(false, NOTIFY_READY_MESSAGE);
    r
}
