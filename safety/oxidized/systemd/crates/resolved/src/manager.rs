//! The state of the daemon.

use std::collections::HashMap;
use std::io::IoSlice;
use std::net::{SocketAddrV4, SocketAddrV6};

use nix::fcntl::{OFlag, open};
use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrIn, SockaddrIn6, sendmsg};
use nix::sys::stat::{FileStat, Mode};
use sd_basic::af_list::af_to_name;
use sd_basic::common_signal::{MEMORY_PRESSURE, SignalInfo, sigrtmin18_handler, trim_memory};
use sd_basic::config::{DEFAULT_DNSSEC, DEFAULT_LLMNR, DEFAULT_MDNS};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, notify_reloading};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege, errno_is_transient, errno_of};
use sd_basic::hostname_setup::get_default_hostname_or_fallback;
use sd_basic::hostname_util::is_localhost;
use sd_basic::in_addr_util::{in_addr_family, in_addr_to_string};
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::parse_util::{parse_ifindex, safe_atou64};
use sd_basic::process_util::pid_get_comm;
use sd_basic::random_util::random_u64;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::signal_util::signal_to_string;
use sd_basic::socket_address::{Sockaddr, setsockopt_int};
use sd_basic::socket_util::{cmsg_space, next_datagram_size_fd, recvmsg_safe, socket_get_family};
use sd_basic::stat_util::InodeUnmodifiedKey;
use sd_basic::string_util::strna;
use sd_basic::time::{now, time_change_fd, usec_add};
use sd_basic::{log_full, log_full_errno};
use sd_daemon_shared::daemon::set_signal_exit;
use sd_daemon_shared::event_source::{SignalHandler, add_signal};
use sd_daemon_shared::{AttachedServer, Daemon};
use sd_dns::dns_domain::{
    DnsLabelFlags, dns_label_escape, dns_label_unescape, dns_name_compare_func, dns_name_concat,
    dns_name_equal,
};
use sd_dns::dns_packet::{
    DNS_PACKET_HEADER_SIZE, DNS_PACKET_SIZE_MAX, UDP4_PACKET_HEADER_SIZE, UDP6_PACKET_HEADER_SIZE,
    dns_packet_new_from_data,
};
use sd_dns::dns_question::dns_question_merge;
use sd_dns::dns_rr::{
    dns_resource_key_to_json, dns_resource_record_to_json, dns_resource_record_to_wire_format,
};
use sd_dns::resolve_util::INADDR_DNS_STUB;
use sd_event::Handler;
use sd_event::pressure::PressureWatch;
use sd_netlink::netlink_types_rtnl::{
    IFA_ADDRESS, IFA_BROADCAST, IFA_LOCAL, RTA_OIF, RTM_DELADDR, RTM_DELLINK, RTM_DELROUTE,
    RTM_GETADDR, RTM_GETLINK, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE,
};
use sd_netlink::{EventNetlink, Message, Netlink};
use sd_shared::sd_network::NetworkMonitor;
use sd_varlink::LinkId;
use sd_varlink::json::{self, Builder, Value};
use sd_varlink::varlink_util::varlink_many_notify;

use crate::bus::{manager_connect_bus, manager_send_changed};
use crate::conf::manager_parse_config_file;
use crate::dns_browse_services::{
    DnsServiceBrowser, dns_browse_services_purge, dns_browse_services_restart,
    dns_service_browser_detach,
};
use crate::dns_cache::{DEFAULT_CACHE_MAX, dns_cache_flush, dns_cache_size};
use crate::dns_delegate::{dns_delegate_free, dns_delegate_get_dns_server, manager_load_delegates};
use crate::dns_query::dns_query_free;
use crate::dns_scope::{
    DnsScopeOrigin, dns_scope_dump, dns_scope_free, dns_scope_new, dns_scope_to_json,
};
use crate::dns_search_domain::{dns_search_domain_dump_to_json, dns_search_domain_unlink_all};
use crate::dns_server::{
    dns_server_dnssec_supported, dns_server_dump, dns_server_dump_configuration_to_json,
    dns_server_port, dns_server_reset_accessible_all, dns_server_reset_features_all,
    dns_server_unlink_all, dns_server_unlink_on_reload, manager_get_dns_server,
};
use crate::dns_stream::{dns_stream_disconnect_all, dns_stream_unref};
use crate::dns_stub::{
    DnsStubListenerExtra, DnsStubListenerMode, StubPacket, dns_stub_listener_extra_free,
    dns_stub_listener_extra_port, manager_dns_stub_start, manager_dns_stub_stop,
};
use crate::dns_trust_anchor::{DnsTrustAnchor, dns_trust_anchor_flush, dns_trust_anchor_load};
use crate::dns_zone::dns_zone_verify_all;
use crate::dnssd::{
    DnssdRegisteredService, dnssd_load, dnssd_registered_service_clear_on_reload,
    dnssd_registered_service_free, dnssd_update_rrs,
};
use crate::dnstls::{DnsTlsManagerData, dnstls_manager_free};
use crate::etc_hosts::{EtcHosts, manager_etc_hosts_flush};
use crate::hook::{Hook, hook_unlink};
use crate::link::{
    link_add_rrs, link_address_free, link_address_new, link_address_update_rtnl,
    link_dnssec_supported, link_find_address, link_free, link_get_default_route,
    link_get_dns_over_tls_mode, link_get_dns_server, link_get_dnssec_mode, link_get_llmnr_support,
    link_get_mdns_support, link_new, link_process_rtnl, link_relevant, link_remove_user,
    link_update,
};
use crate::llmnr::{manager_llmnr_maybe_stop, manager_llmnr_stop};
use crate::mdns::{manager_mdns_maybe_stop, manager_mdns_stop};
use crate::prelude::*;
use crate::resolv_conf::{ResolvConfMode, manager_write_resolv_conf, resolv_conf_mode};
use crate::socket_graveyard::{SocketGraveyard, manager_socket_graveyard_clear};
use crate::static_records::manager_static_records_flush;
use crate::util::resolve_system_hostname;
use crate::varlink::{manager_varlink_done, manager_varlink_init};

pub const MANAGER_SEARCH_DOMAINS_MAX: usize = 1024;
pub const MANAGER_DNS_SERVERS_MAX: usize = 256;

/// Some kernels want more space for control messages than what is asked of them needs.
pub const EXTRA_CMSG_SPACE: usize = 1024;

/// What a handler of a bus method or property is about.
#[derive(Clone)]
pub enum BusObject {
    Manager,
    Link(Rc<Link>),
    Dnssd(Rc<DnssdRegisteredService>),
    Delegate(Rc<DnsDelegate>),
}

/// For the handlers of a table, which know what its objects are.
impl BusObject {
    pub fn link(&self) -> Result<&Rc<Link>> {
        match self {
            Self::Link(l) => Ok(l),
            _ => Err(Errno::EINVAL),
        }
    }

    pub fn dnssd(&self) -> Result<&Rc<DnssdRegisteredService>> {
        match self {
            Self::Dnssd(s) => Ok(s),
            _ => Err(Errno::EINVAL),
        }
    }

    pub fn delegate(&self) -> Result<&Rc<DnsDelegate>> {
        match self {
            Self::Delegate(d) => Ok(d),
            _ => Err(Errno::EINVAL),
        }
    }
}

/// `sd_varlink_set_userdata()` of the connections to clients: the query that the client waits for, which also is the one of a
/// service browser. It holds the connection in turn, until `dns_query_free()`.
#[derive(Default)]
pub struct VarlinkUserdata {
    pub query: Option<Rc<DnsQuery>>,
}

pub struct Manager {
    /// The event loop, the connections to the bus (`m.daemon.bus()`) and polkit.
    pub daemon: Daemon<Manager>,

    pub llmnr_support: ResolveSupport,
    pub mdns_support: ResolveSupport,
    pub dnssec_mode: Option<DnssecMode>,
    pub dns_over_tls_mode: Option<DnsOverTlsMode>,
    pub enable_cache: DnsCacheMode,
    /// By protocol.
    pub cache_max: [u32; DnsProtocol::COUNT],
    pub cache_from_localhost: bool,
    pub dns_stub_listener_mode: DnsStubListenerMode,
    pub stale_retention_usec: Usec,

    pub dnstls_data: DnsTlsManagerData,

    /// By interface index.
    pub links: IndexMap<i32, Rc<Link>>,

    /// Missing in unit tests.
    pub rtnl: Option<EventNetlink<Manager>>,

    pub network_monitor: Option<NetworkMonitor>,
    pub network_event_source: Option<SourceId>,

    /// By ID.
    pub dns_transactions: HashMap<u16, Rc<DnsTransaction>>,
    pub dns_queries: List<DnsQuery>,
    pub stub_queries_by_packet: HashMap<StubPacket, Rc<DnsQuery>>,

    pub dns_streams: List<DnsStream>,
    /// By [`DnsStreamType`](crate::dns_stream::DnsStreamType).
    pub n_dns_streams: [u32; 4],

    pub dns_servers: List<DnsServer>,
    pub fallback_dns_servers: List<DnsServer>,
    pub current_dns_server: Option<Rc<DnsServer>>,

    pub search_domains: List<DnsSearchDomain>,

    pub need_builtin_fallbacks: bool,
    pub read_resolv_conf: bool,
    pub resolve_unicast_single_label: bool,

    pub resolv_conf_stat: Option<FileStat>,

    pub trust_anchor: DnsTrustAnchor,

    pub dns_scopes: List<DnsScope>,
    pub unicast_scope: Option<Rc<DnsScope>>,

    /// By their ID.
    pub delegates: IndexMap<String, Rc<DnsDelegate>>,

    pub llmnr_ipv4_udp_fd: Option<Rc<OwnedFd>>,
    pub llmnr_ipv6_udp_fd: Option<Rc<OwnedFd>>,
    pub llmnr_ipv4_tcp_fd: Option<Rc<OwnedFd>>,
    pub llmnr_ipv6_tcp_fd: Option<Rc<OwnedFd>>,
    pub llmnr_ipv4_udp_event_source: Option<SourceId>,
    pub llmnr_ipv6_udp_event_source: Option<SourceId>,
    pub llmnr_ipv4_tcp_event_source: Option<SourceId>,
    pub llmnr_ipv6_tcp_event_source: Option<SourceId>,

    pub mdns_ipv4_fd: Option<Rc<OwnedFd>>,
    pub mdns_ipv6_fd: Option<Rc<OwnedFd>>,
    pub mdns_ipv4_event_source: Option<SourceId>,
    pub mdns_ipv6_event_source: Option<SourceId>,

    /// By their ID.
    pub dnssd_registered_services: IndexMap<String, Rc<DnssdRegisteredService>>,

    /// What we publish by LLMNR and mDNS.
    pub full_hostname: Option<String>,
    pub llmnr_hostname: Option<String>,
    pub mdns_hostname: Option<String>,
    pub llmnr_host_ipv4_key: Option<Rc<DnsResourceKey>>,
    pub llmnr_host_ipv6_key: Option<Rc<DnsResourceKey>>,
    pub mdns_host_ipv4_key: Option<Rc<DnsResourceKey>>,
    pub mdns_host_ipv6_key: Option<Rc<DnsResourceKey>>,

    pub hostname_fd: Option<OwnedFd>,
    pub hostname_event_source: Option<SourceId>,

    pub n_transactions_total: u32,
    pub n_timeouts_total: u32,
    pub n_timeouts_served_stale_total: u32,
    pub n_failure_responses_total: u32,
    pub n_failure_responses_served_stale_total: u32,

    /// By [`DnssecVerdict`].
    pub n_dnssec_verdict: [u32; DnssecVerdict::COUNT],

    pub etc_hosts: EtcHosts,
    pub etc_hosts_last: Usec,
    pub etc_hosts_stat: Option<FileStat>,
    pub read_etc_hosts: bool,

    /// From `systemd/resolve/static.d/`.
    pub static_records: HashMap<DnsName, DnsAnswer>,
    pub static_records_last: Usec,
    pub static_records_stat: IndexSet<InodeUnmodifiedKey>,
    pub read_static_records: bool,

    /// Types that are refused.
    pub refuse_record_types: IndexSet<u16>,

    pub dns_extra_stub_listeners: IndexSet<Rc<DnsStubListenerExtra>>,

    /// 127.0.0.53:53
    pub dns_stub_udp_event_source: Option<SourceId>,
    pub dns_stub_tcp_event_source: Option<SourceId>,

    /// 127.0.0.54:53
    pub dns_proxy_stub_udp_event_source: Option<SourceId>,
    pub dns_proxy_stub_tcp_event_source: Option<SourceId>,

    pub varlink_server: Option<AttachedServer<Manager>>,
    pub varlink_monitor_server: Option<AttachedServer<Manager>>,

    pub varlink_query_results_subscription: Vec<VarlinkLink>,
    pub varlink_dns_configuration_subscription: Vec<VarlinkLink>,

    pub dns_configuration_json: Option<Value>,

    pub netlink_new_route_slot: Option<sd_netlink::NetlinkSlot>,
    pub netlink_del_route_slot: Option<sd_netlink::NetlinkSlot>,

    pub clock_change_event_source: Option<SourceId>,

    /// The oldest is the last one.
    pub socket_graveyard: List<SocketGraveyard>,

    pub dns_service_browsers: IndexMap<LinkId, Rc<DnsServiceBrowser>>,

    /// By the path of the socket.
    pub hooks: IndexMap<String, Rc<Hook>>,
    pub hook_stat: Option<FileStat>,
}

sd_daemon_shared::application!(
    Manager,
    daemon,
    Object = BusObject,
    LinkData = VarlinkUserdata
);

impl Manager {
    fn empty() -> Result<Self> {
        Ok(Self {
            daemon: Daemon::new()?,
            llmnr_support: ResolveSupport::No,
            mdns_support: ResolveSupport::No,
            dnssec_mode: Some(DnssecMode::No),
            dns_over_tls_mode: Some(DnsOverTlsMode::No),
            enable_cache: DnsCacheMode::No,
            cache_max: [0; DnsProtocol::COUNT],
            cache_from_localhost: false,
            dns_stub_listener_mode: DnsStubListenerMode::No,
            stale_retention_usec: 0,
            dnstls_data: DnsTlsManagerData::default(),
            links: IndexMap::new(),
            rtnl: None,
            network_monitor: None,
            network_event_source: None,
            dns_transactions: HashMap::new(),
            dns_queries: List::default(),
            stub_queries_by_packet: HashMap::new(),
            dns_streams: List::default(),
            n_dns_streams: [0; 4],
            dns_servers: List::default(),
            fallback_dns_servers: List::default(),
            current_dns_server: None,
            search_domains: List::default(),
            need_builtin_fallbacks: false,
            read_resolv_conf: false,
            resolve_unicast_single_label: false,
            resolv_conf_stat: None,
            trust_anchor: DnsTrustAnchor::default(),
            dns_scopes: List::default(),
            unicast_scope: None,
            delegates: IndexMap::new(),
            llmnr_ipv4_udp_fd: None,
            llmnr_ipv6_udp_fd: None,
            llmnr_ipv4_tcp_fd: None,
            llmnr_ipv6_tcp_fd: None,
            llmnr_ipv4_udp_event_source: None,
            llmnr_ipv6_udp_event_source: None,
            llmnr_ipv4_tcp_event_source: None,
            llmnr_ipv6_tcp_event_source: None,
            mdns_ipv4_fd: None,
            mdns_ipv6_fd: None,
            mdns_ipv4_event_source: None,
            mdns_ipv6_event_source: None,
            dnssd_registered_services: IndexMap::new(),
            full_hostname: None,
            llmnr_hostname: None,
            mdns_hostname: None,
            llmnr_host_ipv4_key: None,
            llmnr_host_ipv6_key: None,
            mdns_host_ipv4_key: None,
            mdns_host_ipv6_key: None,
            hostname_fd: None,
            hostname_event_source: None,
            n_transactions_total: 0,
            n_timeouts_total: 0,
            n_timeouts_served_stale_total: 0,
            n_failure_responses_total: 0,
            n_failure_responses_served_stale_total: 0,
            n_dnssec_verdict: [0; DnssecVerdict::COUNT],
            etc_hosts: EtcHosts::default(),
            etc_hosts_last: 0,
            etc_hosts_stat: None,
            read_etc_hosts: false,
            static_records: HashMap::new(),
            static_records_last: 0,
            static_records_stat: IndexSet::new(),
            read_static_records: false,
            refuse_record_types: IndexSet::new(),
            dns_extra_stub_listeners: IndexSet::new(),
            dns_stub_udp_event_source: None,
            dns_stub_tcp_event_source: None,
            dns_proxy_stub_udp_event_source: None,
            dns_proxy_stub_tcp_event_source: None,
            varlink_server: None,
            varlink_monitor_server: None,
            varlink_query_results_subscription: Vec::new(),
            varlink_dns_configuration_subscription: Vec::new(),
            dns_configuration_json: None,
            netlink_new_route_slot: None,
            netlink_del_route_slot: None,
            clock_change_event_source: None,
            socket_graveyard: List::default(),
            dns_service_browsers: IndexMap::new(),
            hooks: IndexMap::new(),
            hook_stat: None,
        })
    }

    /// `Manager manager = {}` of C's unit tests, but with an event loop, which nobody runs. As in C it has descriptors in place of the
    /// sockets for LLMNR and mDNS that are none, so that no scope opens the real ones.
    ///
    /// # Panics
    /// If the kernel gives us no descriptors.
    #[expect(
        clippy::expect_used,
        reason = "only tests call this, which cannot go on without a manager"
    )]
    pub fn new_for_test() -> Self {
        let mut m = Self::empty().expect("event loop");
        let null = Rc::new(std::fs::File::open("/dev/null").expect("/dev/null").into());
        for fd in [
            &mut m.llmnr_ipv4_udp_fd,
            &mut m.llmnr_ipv6_udp_fd,
            &mut m.llmnr_ipv4_tcp_fd,
            &mut m.llmnr_ipv6_tcp_fd,
            &mut m.mdns_ipv4_fd,
            &mut m.mdns_ipv6_fd,
        ] {
            *fd = Some(Rc::clone(&null));
        }
        m
    }

    /// `sd_event_now()`
    pub fn now(&self, clock: libc::clockid_t) -> Usec {
        self.daemon.event.now(clock)
    }

    /// The links of this moment.
    pub fn links(&self) -> Vec<Rc<Link>> {
        self.links.values().cloned().collect()
    }

    /// The delegates of this moment.
    pub fn delegates(&self) -> Vec<Rc<DnsDelegate>> {
        self.delegates.values().cloned().collect()
    }

    /// Counts those of the system and the fallback ones, but none of a link or a delegate.
    pub fn n_dns_servers(&self) -> usize {
        self.dns_servers.len() + self.fallback_dns_servers.len()
    }
}

const SEND_TIMEOUT_USEC: Usec = 200 * USEC_PER_MSEC;

/// `SD_EVENT_PRIORITY_IMPORTANT`
const PRIORITY_IMPORTANT: i64 = -100;

pub const LOOPBACK_IFINDEX: i32 = 1;

fn manager_process_link(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if let Err(e) = manager_process_link_internal(m, message) {
        log_warning_errno!(e, "Failed to process RTNL link message");
    }
    Ok(false)
}

fn manager_process_link_internal(m: &mut Manager, message: &Message) -> Result {
    let ifindex = message.link_get_ifindex()?;
    let link = m.links.get(&ifindex).cloned();
    match (message.message_type(), link) {
        (RTM_NEWLINK, link) => {
            let is_new = link.is_none();
            let l = match link {
                Some(l) => l,
                None => link_new(m, ifindex)?,
            };
            link_process_rtnl(m, &l, message)?;
            link_update(m, &l)?;
            if is_new {
                log_debug!("Found new link {ifindex}/{}", l.ifname());
            }
        }
        (RTM_DELLINK, Some(l)) => {
            log_debug!("Removing link {}/{}", l.ifindex, l.ifname());
            link_remove_user(&l);
            link_free(m, &l);

            // The DNS servers of the link have to go from resolv.conf.
            let _ = manager_write_resolv_conf(m);
        }
        _ => {}
    }

    // If mDNS or LLMNR are disabled everywhere, stop them globally too.
    manager_llmnr_maybe_stop(m);
    manager_mdns_maybe_stop(m);

    // link_update() has looked after whether the servers of the link are accessible.
    let _ = manager_send_dns_configuration_changed(m, None, true);
    Ok(())
}

/// What fails inside `Ok` is only logged, other errors are those of the callback.
fn manager_process_address(m: &mut Manager, message: &mut Message) -> Result<bool> {
    match manager_process_address_internal(m, message) {
        Ok(r) => r.map(|()| false),
        Err(e) => {
            log_warning_errno!(e, "Failed to process RTNL address message");
            Ok(false)
        }
    }
}

fn manager_process_address_internal(m: &mut Manager, message: &Message) -> Result<Result> {
    let ifindex = message.addr_get_ifindex()?;
    let Some(l) = m.links.get(&ifindex).cloned() else {
        return Ok(Ok(()));
    };
    let family = message.addr_get_family()?;
    if !matches!(family, AF_INET | AF_INET6) {
        return Ok(Ok(()));
    }
    let broadcast = (family == AF_INET)
        .then(|| message.read_in_addr(IFA_BROADCAST, AF_INET).ok())
        .flatten();
    let address = message
        .read_in_addr(IFA_LOCAL, family)
        .or_else(|_| message.read_in_addr(IFA_ADDRESS, family))?;

    let a = link_find_address(&l, address);
    match (message.message_type(), a) {
        (RTM_NEWADDR, a) => {
            let r = match a {
                Some(a) => Ok(a),
                None => link_address_new(m, &l, address, broadcast),
            };
            if let Err(e) = r.and_then(|a| link_address_update_rtnl(m, &a, message)) {
                return Ok(Err(e));
            }
        }
        (RTM_DELADDR, Some(a)) => link_address_free(m, &a),
        _ => {}
    }
    let _ = manager_send_dns_configuration_changed(m, Some(&l), true);
    Ok(Ok(()))
}

fn manager_process_route(m: &mut Manager, message: &mut Message) -> Result<bool> {
    let type_ = message.message_type();
    if !matches!(type_, RTM_NEWROUTE | RTM_DELROUTE) {
        log_warning!("Unexpected message type {type_} when processing route, ignoring.");
        return Ok(false);
    }
    let l = match message.read_u32(RTA_OIF) {
        Ok(ifindex) => m.links.get(&(ifindex as i32)).cloned(),
        Err(e) => {
            let level = if e == Errno::ENODATA {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to get route ifindex, ignoring");
            None
        }
    };
    let _ = manager_send_dns_configuration_changed(m, l.as_ref(), true);
    Ok(false)
}

fn manager_rtnl_listen(m: &mut Manager) -> Result {
    let rtnl = EventNetlink::new(Netlink::open()?);
    m.rtnl = Some(rtnl.clone());
    rtnl.attach_event(m, PRIORITY_IMPORTANT)?;

    // First subscribe, then enumerate: this way nothing is missed.
    rtnl.add_match(
        RTM_NEWLINK,
        Rc::new(manager_process_link),
        "resolve-NEWLINK",
    )?;
    rtnl.add_match(
        RTM_DELLINK,
        Rc::new(manager_process_link),
        "resolve-DELLINK",
    )?;
    rtnl.add_match(
        RTM_NEWADDR,
        Rc::new(manager_process_address),
        "resolve-NEWADDR",
    )?;
    rtnl.add_match(
        RTM_DELADDR,
        Rc::new(manager_process_address),
        "resolve-DELADDR",
    )?;

    let mut req = Message::new_link(&rtnl, RTM_GETLINK, 0)?;
    req.set_request_dump(true)?;
    for mut message in rtnl.call_dump(&mut req, 0)? {
        manager_process_link(m, &mut message)?;
    }

    let mut req = Message::new_addr(&rtnl, RTM_GETADDR, 0, AF_UNSPEC)?;
    req.set_request_dump(true)?;
    for mut message in rtnl.call_dump(&mut req, 0)? {
        manager_process_address(m, &mut message)?;
    }
    Ok(())
}

/// networkd has news about links.
fn on_network_event(m: &mut Manager) {
    if let Some(monitor) = &m.network_monitor {
        let _ = monitor.flush();
    }

    for l in m.links() {
        if let Err(e) = link_update(m, &l) {
            log_warning_errno!(e, "Failed to update monitor information for {}", l.ifindex);
        }
    }

    let _ = manager_write_resolv_conf(m);
    let _ = manager_send_changed(m, &["DNS"]);
    let _ = manager_send_dns_configuration_changed(m, None, true);

    // If mDNS or LLMNR are disabled everywhere, stop them globally too.
    manager_llmnr_maybe_stop(m);
    manager_mdns_maybe_stop(m);
}

fn manager_network_monitor_listen(m: &mut Manager) -> Result {
    let monitor = NetworkMonitor::new()?;
    let event = m.event_loop();
    let source = event.add_io(
        monitor.as_fd().as_raw_fd(),
        libc::EPOLLIN as u32,
        Rc::new(|m, _, _| {
            on_network_event(m);
            Ok(())
        }),
    )?;
    event.set_priority(source, PRIORITY_IMPORTANT - 5)?;
    event.set_description(source, "network-monitor");
    m.network_event_source = Some(source);
    m.network_monitor = Some(monitor);
    Ok(())
}

/// DNSSEC validation depends on the time, hence all of it has to be redone with the new one. This is triggered after suspend as well,
/// when we might be connected to a different network without having noticed.
fn on_clock_change(m: &mut Manager) -> Result {
    log_info!("Clock change detected. Flushing caches.");
    manager_flush_caches(m, LOG_DEBUG);

    // The timer is unusable after it triggered once.
    manager_clock_change_listen(m)
}

fn manager_clock_change_listen(m: &mut Manager) -> Result {
    if let Some(source) = m.clock_change_event_source.take() {
        m.event_loop().remove(source);
    }
    let source = time_change_fd()
        .and_then(|fd| {
            m.event_loop().add_io_owned(
                fd,
                libc::EPOLLIN as u32,
                Rc::new(|m, _, _| on_clock_change(m)),
            )
        })
        .map_err(|e| log_error_errno!(e, "Failed to create clock change event source"))?;
    m.clock_change_event_source = Some(source);
    Ok(())
}

/// What we call ourselves.
struct Hostnames {
    full: String,
    llmnr: String,
    mdns: String,
}

fn determine_hostnames() -> Result<Hostnames> {
    let (full, llmnr) = resolve_system_hostname()?;
    let mdns = dns_name_concat(Some(&llmnr), Some("local"), DnsLabelFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to determine mDNS hostname"))?;
    Ok(Hostnames { full, llmnr, mdns })
}

/// Not "localhost", even if that's the default hostname: this one is for the outside world.
fn fallback_hostname() -> String {
    let n = get_default_hostname_or_fallback();
    if is_localhost(&n) { "linux".into() } else { n }
}

fn make_fallback_hostnames() -> Result<Hostnames> {
    let full = fallback_hostname();
    let label = dns_label_unescape(&mut &*full, DnsLabelFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to unescape fallback hostname"))?;
    let llmnr = dns_label_escape(&label)
        .map_err(|e| log_error_errno!(e, "Failed to escape fallback hostname"))?;
    let mdns = dns_name_concat(Some(&llmnr), Some("local"), DnsLabelFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to concatenate mDNS hostname"))?;
    Ok(Hostnames { full, llmnr, mdns })
}

fn on_hostname_change(m: &mut Manager) {
    let new = match determine_hostnames() {
        Ok(h) => h,
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to determine the local hostname and LLMNR/mDNS names, ignoring"
            );
            return;
        }
    };
    let same = |old: &Option<String>, new: &str| old.as_deref() == Some(new);
    if same(&m.full_hostname, &new.full)
        && same(&m.llmnr_hostname, &new.llmnr)
        && same(&m.mdns_hostname, &new.mdns)
    {
        return;
    }
    log_info!("System hostname changed to '{}'.", new.full);
    manager_set_hostnames(m, new);

    manager_refresh_rrs(m);
    let _ = manager_send_changed(m, &["LLMNRHostname"]);
}

fn manager_set_hostnames(m: &mut Manager, h: Hostnames) {
    m.full_hostname = Some(h.full);
    m.llmnr_hostname = Some(h.llmnr);
    m.mdns_hostname = Some(h.mdns);
}

fn manager_watch_hostname(m: &mut Manager) -> Result {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = match open("/proc/sys/kernel/hostname", flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            log_warning_errno!(e, "Failed to watch hostname");
            return Ok(());
        }
    };
    // The kernel signals changes as an error, which is always reported.
    let source = m
        .event_loop()
        .add_io(
            fd.as_raw_fd(),
            0,
            Rc::new(|m, _, _| {
                on_hostname_change(m);
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to add hostname event source"))?;
    m.event_loop().set_description(source, "hostname");
    m.hostname_event_source = Some(source);
    m.hostname_fd = Some(fd);

    let names = match determine_hostnames() {
        Ok(names) => {
            log_info!("Using system hostname '{}'.", names.full);
            names
        }
        Err(_) => {
            log_info!("Defaulting to hostname '{}'.", fallback_hostname());
            make_fallback_hostnames()?
        }
    };
    manager_set_hostnames(m, names);
    Ok(())
}

/// All of the system, of links and of delegates.
fn all_dns_servers(m: &Manager) -> Vec<Rc<DnsServer>> {
    let mut all = m.dns_servers.to_vec();
    all.extend(m.fallback_dns_servers.to_vec());
    all.extend(m.links().iter().flat_map(|l| l.dns_servers.to_vec()));
    all.extend(m.delegates().iter().flat_map(|d| d.dns_servers.to_vec()));
    all
}

fn manager_sigusr1(m: &mut Manager) {
    let mut f = Vec::new();
    for scope in m.dns_scopes.to_vec() {
        dns_scope_dump(&scope, &mut f);
    }
    for server in all_dns_servers(m) {
        dns_server_dump(m, &server, &mut f);
    }
    log_info!("{}", String::from_utf8_lossy(&f));
}

fn manager_memory_pressure(m: &mut Manager) {
    log_info!("Under memory pressure, flushing caches.");
    manager_flush_caches(m, LOG_INFO);
    trim_memory();
}

/// The common handler does nothing but trim the heap, if asked to act as if there was memory pressure.
fn manager_sigrtmin18(m: &mut Manager, si: &SignalInfo) {
    if si.code != libc::SI_QUEUE || si.value != MEMORY_PRESSURE {
        return sigrtmin18_handler(si);
    }
    let comm = pid_get_comm(si.pid).ok();
    log_debug!(
        "Received control signal {} from process {} ({}) with command {:#010x}.",
        signal_to_string(si.signo),
        si.pid,
        strna(comm.as_deref()),
        si.value
    );
    manager_memory_pressure(m);
}

fn manager_memory_pressure_listen(m: &mut Manager) {
    let r = PressureWatch::new("memory").and_then(|watch| {
        let handler: Handler<Manager> = Rc::new(|m, _, _| {
            manager_memory_pressure(m);
            Ok(())
        });
        m.event_loop().add_pressure(watch, Some(handler))
    });
    if let Err(e) = r {
        let expected = errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EHOSTDOWN;
        log_full_errno!(
            if expected { LOG_DEBUG } else { LOG_NOTICE },
            e,
            "Failed to install memory pressure event source, ignoring"
        );
    }
}

/// As upstream builds it: `-Ddefault-dnssec=` and so on.
fn manager_set_defaults(m: &mut Manager) {
    m.llmnr_support = ResolveSupport::from_string(DEFAULT_LLMNR).unwrap_or(ResolveSupport::Yes);
    m.mdns_support = ResolveSupport::from_string(DEFAULT_MDNS).unwrap_or(ResolveSupport::Yes);
    m.dnssec_mode = DnssecMode::from_string(DEFAULT_DNSSEC);
    m.dns_over_tls_mode = Some(DnsOverTlsMode::No);
    m.enable_cache = DnsCacheMode::Yes;
    m.dns_stub_listener_mode = DnsStubListenerMode::Yes;
    m.read_etc_hosts = true;
    m.read_static_records = true;
    m.resolve_unicast_single_label = false;
    m.cache_from_localhost = false;
    m.cache_max = [DEFAULT_CACHE_MAX; DnsProtocol::COUNT];
    m.stale_retention_usec = 0;
    m.refuse_record_types.clear();
    m.resolv_conf_stat = None;
}

fn manager_free_unicast_scope(m: &mut Manager) {
    if let Some(s) = m.unicast_scope.clone() {
        dns_scope_free(m, &s);
        m.unicast_scope = None;
    }
}

fn manager_new_unicast_scope(m: &mut Manager) -> Result {
    let scope = dns_scope_new(
        m,
        DnsScopeOrigin::Global,
        None,
        None,
        DnsProtocol::Dns,
        AF_UNSPEC,
    )?;
    m.unicast_scope = Some(scope);
    Ok(())
}

fn manager_free_delegates(m: &mut Manager) {
    for d in m.delegates() {
        dns_delegate_free(m, &d);
    }
}

/// `ordered_set_free(m->dns_extra_stub_listeners)`
pub fn manager_free_extra_stub_listeners(m: &mut Manager) {
    for l in std::mem::take(&mut m.dns_extra_stub_listeners) {
        dns_stub_listener_extra_free(m, &l);
    }
}

/// An error ends the daemon.
fn manager_reload(m: &mut Manager) -> Result {
    let _ = notify_reloading();

    let servers = m.dns_servers.to_vec();
    dns_server_unlink_on_reload(m, servers);
    let servers = m.fallback_dns_servers.to_vec();
    dns_server_unlink_on_reload(m, servers);
    manager_free_extra_stub_listeners(m);
    manager_dns_stub_stop(m);
    dnssd_registered_service_clear_on_reload(m);
    manager_free_unicast_scope(m);
    manager_free_delegates(m);
    dns_trust_anchor_flush(&mut m.trust_anchor);
    manager_etc_hosts_flush(m);
    manager_static_records_flush(m);

    m.etc_hosts_last = USEC_INFINITY;
    m.static_records_last = USEC_INFINITY;

    manager_set_defaults(m);
    dns_trust_anchor_load(&mut m.trust_anchor)?;
    match manager_parse_config_file(m) {
        Ok(()) => log_info!("Config file reloaded."),
        Err(e) => {
            log_warning_errno!(e, "Failed to parse configuration file on reload, ignoring");
        }
    }
    let _ = dnssd_load(m);
    let _ = manager_load_delegates(m);

    // The scopes got DNSSEC= and DNSOverTLS= from the manager when they were made. Those of the links are created again by
    // link_allocate_scopes() below.
    manager_new_unicast_scope(m)?;
    for l in m.links() {
        if let Some(s) = l.unicast_scope.get() {
            dns_scope_free(m, &s);
            l.unicast_scope.set(None);
        }
    }

    // This reads the settings of the links again.
    on_network_event(m);

    // There may be new servers, so start fresh.
    let _ = dns_stream_disconnect_all(m);
    manager_flush_caches(m, LOG_INFO);
    manager_verify_all(m);

    manager_dns_stub_start(m)?;
    let _ = sd_notify(false, NOTIFY_READY_MESSAGE);
    Ok(())
}

fn manager_add_signals(m: &mut Manager) -> Result {
    let handlers: [(i32, &str, SignalHandler<Manager>); 5] = [
        (
            libc::SIGHUP,
            "SIGHUP",
            Rc::new(|m, _| {
                let r = manager_reload(m);
                m.daemon.exit_on_failure(r);
            }),
        ),
        (libc::SIGUSR1, "SIGUSR1", Rc::new(|m, _| manager_sigusr1(m))),
        (
            libc::SIGUSR2,
            "SIGUSR2",
            Rc::new(|m, _| manager_flush_caches(m, LOG_INFO)),
        ),
        (
            libc::SIGRTMIN() + 1,
            "SIGRTMIN+1",
            Rc::new(|m, _| manager_reset_server_features(m)),
        ),
        (
            libc::SIGRTMIN() + 18,
            "SIGRTMIN+18",
            Rc::new(manager_sigrtmin18),
        ),
    ];
    for (signo, name, handler) in handlers {
        add_signal(m.event_loop(), signo, handler)
            .map_err(|e| log_debug_errno!(e, "Failed to install {name} handler"))?;
    }
    Ok(())
}

fn manager_setup(m: &mut Manager) -> Result {
    m.read_resolv_conf = true;
    m.need_builtin_fallbacks = true;
    m.etc_hosts_last = USEC_INFINITY;
    m.static_records_last = USEC_INFINITY;

    manager_set_defaults(m);
    dns_trust_anchor_load(&mut m.trust_anchor)?;
    if let Err(e) = manager_parse_config_file(m) {
        log_warning_errno!(e, "Failed to parse configuration file, ignoring");
    }

    set_signal_exit(m)?;
    m.daemon.set_watchdog();
    manager_watch_hostname(m)?;

    let _ = dnssd_load(m);
    let _ = manager_load_delegates(m);
    manager_new_unicast_scope(m)?;

    manager_network_monitor_listen(m)?;
    manager_rtnl_listen(m)?;
    manager_clock_change_listen(m)?;
    manager_memory_pressure_listen(m);
    manager_connect_bus(m)?;
    manager_add_signals(m)?;

    manager_cleanup_saved_user(m);
    Ok(())
}

pub fn manager_new() -> Result<Manager> {
    let mut m = Manager::empty()?;
    match manager_setup(&mut m) {
        Ok(()) => Ok(m),
        Err(e) => {
            manager_free(m);
            Err(e)
        }
    }
}

pub fn manager_start(m: &mut Manager) -> Result {
    manager_dns_stub_start(m)?;
    manager_varlink_init(m)
}

pub fn manager_free(mut m: Manager) {
    let m = &mut m;
    let servers = m.dns_servers.to_vec();
    dns_server_unlink_all(m, servers);
    let servers = m.fallback_dns_servers.to_vec();
    dns_server_unlink_all(m, servers);
    let domains = m.search_domains.to_vec();
    dns_search_domain_unlink_all(m, domains);

    for l in m.links() {
        link_free(m, &l);
    }
    manager_free_delegates(m);
    while let Some(q) = m.dns_queries.first() {
        dns_query_free(m, &q);
    }
    m.stub_queries_by_packet.clear();
    manager_free_unicast_scope(m);

    // Only orphaned streams remain, all others have been freed by their owners.
    while let Some(s) = m.dns_streams.first() {
        dns_stream_unref(m, s);
    }
    dnstls_manager_free(m);
    m.dns_transactions.clear();

    for source in [
        m.network_event_source.take(),
        m.clock_change_event_source.take(),
        m.hostname_event_source.take(),
    ]
    .into_iter()
    .flatten()
    {
        m.event_loop().remove(source);
    }
    manager_stop_dns_configuration_monitor(m);
    if let Some(rtnl) = m.rtnl.take() {
        rtnl.detach_event(m);
    }

    manager_llmnr_stop(m);
    manager_mdns_stop(m);
    manager_dns_stub_stop(m);
    manager_varlink_done(m);
    m.varlink_query_results_subscription.clear();
    m.varlink_dns_configuration_subscription.clear();

    manager_socket_graveyard_clear(m);
    manager_free_extra_stub_listeners(m);

    for s in m
        .dnssd_registered_services
        .values()
        .cloned()
        .collect::<Vec<_>>()
    {
        dnssd_registered_service_free(m, &s);
    }
    dns_trust_anchor_flush(&mut m.trust_anchor);
    manager_etc_hosts_flush(m);
    manager_static_records_flush(m);

    for (_, sb) in std::mem::take(&mut m.dns_service_browsers) {
        dns_service_browser_detach(m, &sb);
    }
    for h in m.hooks.values().cloned().collect::<Vec<_>>() {
        hook_unlink(m, &h);
    }
}

/// `None` if there is nothing to be read.
pub fn manager_recv(
    m: &Manager,
    fd: BorrowedFd<'_>,
    protocol: DnsProtocol,
) -> Result<Option<Rc<DnsPacket>>> {
    // This verifies the checksum and drops the datagram if it is bad. So there can be nothing left to read even though the event
    // source said otherwise. That is no failure, for which the event loop would turn the source of the socket off for good.
    let size = match next_datagram_size_fd(fd) {
        Err(e) if errno_is_transient(e) => return Ok(None),
        r => r?,
    };
    if size > DNS_PACKET_SIZE_MAX {
        return Err(Errno::EFBIG);
    }

    let mut buf = vec![0; size.max(DNS_PACKET_HEADER_SIZE)];
    let control_size =
        cmsg_space(size_of::<libc::in6_pktinfo>().max(size_of::<libc::in_pktinfo>()))
            + cmsg_space(size_of::<libc::c_int>())
            + EXTRA_CMSG_SPACE;
    let r = match recvmsg_safe(fd, &mut buf, control_size, 0) {
        Err(e) if errno_is_transient(e) => return Ok(None),
        r => r?,
    };
    if r.size == 0 {
        return Ok(None);
    }
    buf.truncate(r.size);

    let mut p = dns_packet_new_from_data(protocol, buf)?;
    p.ipproto = libc::IPPROTO_UDP;
    match &r.sender {
        Some(Sockaddr::Inet(sa)) => {
            p.family = AF_INET;
            p.sender = Some((*sa.ip()).into());
            p.sender_port = sa.port();
        }
        Some(Sockaddr::Inet6(sa)) => {
            p.family = AF_INET6;
            p.sender = Some((*sa.ip()).into());
            p.sender_port = sa.port();
            p.ifindex = sa.scope_id() as i32;
        }
        _ => return Err(Errno::EAFNOSUPPORT),
    }
    p.timestamp = now(CLOCK_BOOTTIME);

    for (level, type_, data) in &r.control {
        manager_recv_control(&mut p, *level, *type_, data);
    }

    // The kernel sets the interface index to the loopback device if the packet came from the local host.
    if p.ifindex == LOOPBACK_IFINDEX {
        p.ifindex = 0;
    }
    // Look for the first local interface with a matching address.
    if protocol != DnsProtocol::Dns
        && p.ifindex <= 0
        && let Some(destination) = p.destination
    {
        p.ifindex = manager_find_ifindex(m, destination);
    }

    let unspecified: IpAddr = if p.family == AF_INET {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    log_debug!(
        "Received {protocol} UDP packet of size {}, ifindex={}, ttl={}, fragsize={}, sender={}, destination={}",
        p.size(),
        p.ifindex,
        p.ttl,
        p.fragsize,
        in_addr_to_string(p.sender.unwrap_or(unspecified)),
        in_addr_to_string(p.destination.unwrap_or(unspecified))
    );
    Ok(Some(Rc::new(p)))
}

/// Plain data from a control message: an integer, or a structure of integers. `None` if it is too short.
pub(crate) fn control_data<T: Copy>(data: &[u8]) -> Option<T> {
    // SAFETY: there are enough bytes, and any of them are valid for what the callers want.
    (data.len() >= size_of::<T>()).then(|| unsafe { data.as_ptr().cast::<T>().read_unaligned() })
}

fn manager_recv_control(p: &mut DnsPacket, level: i32, type_: i32, data: &[u8]) {
    let int = || control_data::<libc::c_int>(data).unwrap_or_default();
    match (level, type_) {
        (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) => {
            if let Some(i) = control_data::<libc::in6_pktinfo>(data) {
                if p.ifindex <= 0 {
                    p.ifindex = i.ipi6_ifindex as i32;
                }
                p.destination = Some(i.ipi6_addr.s6_addr.into());
            }
        }
        (libc::IPPROTO_IP, libc::IP_PKTINFO) => {
            if let Some(i) = control_data::<libc::in_pktinfo>(data) {
                if p.ifindex <= 0 {
                    p.ifindex = i.ipi_ifindex;
                }
                p.destination = Some(i.ipi_addr.s_addr.to_ne_bytes().into());
            }
        }
        (libc::IPPROTO_IPV6, libc::IPV6_HOPLIMIT) | (libc::IPPROTO_IP, libc::IP_TTL) => {
            p.ttl = int() as u32;
        }
        (libc::IPPROTO_IPV6, IPV6_RECVFRAGSIZE) | (libc::IPPROTO_IP, IP_RECVFRAGSIZE) => {
            p.fragsize = int() as usize;
        }
        _ => {}
    }
}

const IP_RECVFRAGSIZE: i32 = 25;
const IPV6_RECVFRAGSIZE: i32 = 77;

/// Waits if the socket is not ready for that, but not forever.
fn send_loop(fd: BorrowedFd<'_>, mut send: impl FnMut() -> Result) -> Result {
    let end = usec_add(now(libc::CLOCK_MONOTONIC), SEND_TIMEOUT_USEC);
    loop {
        match send() {
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => {}
            r => return r,
        }
        let left = end.saturating_sub(now(libc::CLOCK_MONOTONIC));
        match fd_wait_for_event(fd, libc::POLLOUT, left) {
            Err(e) if errno_is_transient(e) => {}
            Err(e) => return Err(e),
            Ok(0) => return Err(Errno::ETIMEDOUT),
            Ok(_) => {}
        }
    }
}

pub fn manager_write(_m: &Manager, fd: BorrowedFd<'_>, p: &DnsPacket) -> Result {
    log_debug!(
        "Sending {}{} packet with id {} of size {}.",
        if p.tc() { "truncated (!) " } else { "" },
        if p.qr() { "response" } else { "query" },
        p.id(),
        p.size()
    );
    send_loop(fd, || nix::unistd::write(fd, p.data()).map(drop))
}

/// The family is the one of `destination`. `EINVAL` if the port is 0.
pub fn manager_send(
    _m: &Manager,
    fd: BorrowedFd<'_>,
    ifindex: i32,
    destination: IpAddr,
    port: u16,
    source: Option<IpAddr>,
    p: &DnsPacket,
) -> Result {
    // C has an assertion here. But a reply goes to the port that the query came from, and anybody can write 0 there.
    if port == 0 {
        return Err(Errno::EINVAL);
    }

    // In mDNS it is natural that a packet with many known answers has the bit.
    let truncated = p.tc() && (p.protocol != DnsProtocol::Mdns || p.more().is_none());
    log_debug!(
        "Sending {}{} packet with id {} on interface {ifindex}/{} of size {}.",
        if truncated { "truncated (!) " } else { "" },
        if p.qr() { "response" } else { "query" },
        p.id(),
        af_to_name(in_addr_family(destination)).unwrap_or("n/a"),
        p.size()
    );

    let iov = [IoSlice::new(p.data())];
    let flags = MsgFlags::empty();
    let fd_raw = fd.as_raw_fd();
    match (destination, source) {
        (IpAddr::V4(d), source) => {
            let source = match source {
                Some(IpAddr::V4(s)) => s,
                _ => Ipv4Addr::UNSPECIFIED,
            };
            // SAFETY: all zeroes is valid.
            let mut pi: libc::in_pktinfo = unsafe { std::mem::zeroed() };
            pi.ipi_ifindex = ifindex;
            pi.ipi_spec_dst.s_addr = u32::from(source).to_be();
            let control = [ControlMessage::Ipv4PacketInfo(&pi)];
            let control = if ifindex > 0 { &control[..] } else { &[] };
            let sa = SockaddrIn::from(SocketAddrV4::new(d, port));
            send_loop(fd, || {
                sendmsg(fd_raw, &iov, control, flags, Some(&sa)).map(drop)
            })
        }
        (IpAddr::V6(d), source) => {
            let source = match source {
                Some(IpAddr::V6(s)) => s,
                _ => Ipv6Addr::UNSPECIFIED,
            };
            let pi = libc::in6_pktinfo {
                ipi6_addr: libc::in6_addr {
                    s6_addr: source.octets(),
                },
                ipi6_ifindex: ifindex as u32,
            };
            let control = [ControlMessage::Ipv6PacketInfo(&pi)];
            let control = if ifindex > 0 { &control[..] } else { &[] };
            let sa = SockaddrIn6::from(SocketAddrV6::new(d, port, 0, ifindex as u32));
            send_loop(fd, || {
                sendmsg(fd_raw, &iov, control, flags, Some(&sa)).map(drop)
            })
        }
    }
}

/// `None` for an empty question.
fn dns_question_to_json(q: &DnsQuestion) -> Option<Value> {
    (!q.is_empty()).then(|| {
        q.keys()
            .map(|key| dns_resource_key_to_json(key))
            .collect::<Vec<_>>()
            .into()
    })
}

fn answer_to_json(answer: &DnsAnswer) -> Result<Option<Value>> {
    let mut items = Vec::new();
    for item in answer {
        // Not the canonical format of DNSSEC, since that removes the casing, which matters for DNS-SD.
        let wire = dns_resource_record_to_wire_format(&item.rr, false)
            .map_err(|e| log_error_errno!(e, "Failed to generate RR wire format"))?;
        items.push(
            Builder::new()
                .non_null("rr", dns_resource_record_to_json(&item.rr))
                .base64("raw", &wire.data)
                .pair_condition(item.ifindex > 0, "ifindex", item.ifindex)
                .build(),
        );
    }
    Ok((!items.is_empty()).then(|| items.into()))
}

/// Tells the clients that monitor queries about one which is complete.
pub fn manager_monitor_send(m: &mut Manager, q: &Rc<DnsQuery>) -> Result {
    if m.varlink_query_results_subscription.is_empty() {
        return Ok(());
    }

    let mut merged = dns_question_merge(&q.question_idna.borrow(), &q.question_utf8.borrow())
        .map_err(|e| log_error_errno!(e, "Failed to merge UTF8/IDNA questions"))?;
    if let Some(bypass) = q.question_bypass.get() {
        merged = dns_question_merge(&merged, &bypass.question()).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to merge UTF8/IDNA questions and DNS packet question"
            )
        })?;
    }

    let state = q.state.get();
    let has_rcode = matches!(
        state,
        DnsTransactionState::DnssecFailed | DnsTransactionState::RcodeFailure
    );
    let ede_rcode = q.answer_ede_rcode.get();
    let ede_msg = q.answer_ede_msg.borrow().clone().unwrap_or_default();

    let mut b = Builder::new().string("state", state.as_str());
    match state {
        DnsTransactionState::DnssecFailed => {
            b = b.string("result", q.answer_dnssec_result.get().map(|r| r.as_str()));
        }
        DnsTransactionState::RcodeFailure => b = b.integer("rcode", q.answer_rcode.get()),
        DnsTransactionState::Errno => {
            b = b.integer("errno", q.answer_errno.get().map_or(0, |e| e as i32));
        }
        _ => {}
    }
    let has_ede = has_rcode && ede_rcode >= 0;
    let parameters = b
        .pair_condition(has_ede, "extendedDNSErrorCode", ede_rcode)
        .pair_condition(
            has_ede && !ede_msg.is_empty(),
            "extendedDNSErrorMessage",
            ede_msg,
        )
        .pair("question", dns_question_to_json(&merged))
        // The questions before the current one in the chain of CNAMEs.
        .non_null(
            "collectedQuestions",
            dns_question_to_json(&q.collected_questions.borrow()),
        )
        .non_null("answer", answer_to_json(&q.answer.borrow())?)
        .build();
    if let Err(e) = varlink_many_notify(&m.varlink_query_results_subscription, parameters) {
        log_debug_errno!(e, "Failed to send monitor event, ignoring");
    }
    Ok(())
}

/// What works on all interfaces that have an address, if it is not known where a packet would be sent.
pub fn manager_find_mtu(m: &Manager) -> u32 {
    // Less than what the shortest possible request needs cannot be true.
    let min = UDP4_PACKET_HEADER_SIZE.min(UDP6_PACKET_HEADER_SIZE) + DNS_PACKET_HEADER_SIZE;
    m.links
        .values()
        .filter(|l| !l.addresses.is_empty())
        .map(|l| l.mtu.get())
        .filter(|mtu| *mtu as usize >= min)
        .min()
        // The one of Ethernet.
        .unwrap_or(1500)
}

pub fn manager_find_ifindex(m: &Manager, in_addr: IpAddr) -> i32 {
    manager_find_link_address(m, in_addr).map_or(0, |a| a.link.ifindex)
}

pub fn manager_refresh_rrs(m: &mut Manager) {
    m.llmnr_host_ipv4_key = None;
    m.llmnr_host_ipv6_key = None;
    m.mdns_host_ipv4_key = None;
    m.mdns_host_ipv6_key = None;

    for l in m.links() {
        link_add_rrs(m, &l, true);
    }
    if m.mdns_support == ResolveSupport::Yes {
        for s in m.dnssd_registered_services.values() {
            if dnssd_update_rrs(m, s).is_err() {
                log_warning!("Failed to refresh DNS-SD service '{}'", s.id);
            }
        }
    }
    for l in m.links() {
        link_add_rrs(m, &l, false);
    }
}

/// Counts up a number at the end of the name, by a random amount: otherwise two hosts could pick the same name again and again, when one
/// wins with IPv4 and the other with IPv6.
fn manager_next_random_name(old: &str) -> String {
    let name = old.trim_end_matches(|c: char| c.is_ascii_digit());
    let u = safe_atou64(&old[name.len()..])
        .ok()
        .filter(|u| *u > 0)
        .unwrap_or(1);
    format!("{name}{}", u.wrapping_add(1 + random_u64() % 10))
}

pub fn manager_next_hostname(m: &mut Manager) -> Result {
    let old = m.llmnr_hostname.clone().ok_or(Errno::EINVAL)?;
    let h = manager_next_random_name(&old);
    let k = dns_name_concat(Some(&h), Some("local"), DnsLabelFlags::empty())?;
    log_info!("Hostname conflict, changing published hostname from '{old}' to '{h}'.");
    m.llmnr_hostname = Some(h);
    m.mdns_hostname = Some(k);

    manager_refresh_rrs(m);
    let _ = manager_send_changed(m, &["LLMNRHostname"]);
    Ok(())
}

pub fn manager_find_link_address(m: &Manager, in_addr: IpAddr) -> Option<Rc<LinkAddress>> {
    m.links.values().find_map(|l| link_find_address(l, in_addr))
}

pub fn manager_packet_from_local_address(m: &Manager, p: &DnsPacket) -> bool {
    p.sender
        .is_some_and(|sender| manager_find_link_address(m, sender).is_some())
}

/// A packet with the very same bytes as a query of ours: almost definitely a packet loop of some kind.
pub fn manager_packet_from_our_transaction(m: &Manager, p: &DnsPacket) -> bool {
    m.dns_transactions
        .get(&p.id())
        .and_then(|t| t.sent.get())
        .is_some_and(|sent| *sent == *p)
}

/// Of LLMNR and mDNS only.
pub fn manager_find_scope_from_protocol(
    m: &Manager,
    ifindex: i32,
    protocol: DnsProtocol,
    family: i32,
) -> Option<Rc<DnsScope>> {
    let l = m.links.get(&ifindex)?;
    match (protocol, family) {
        (DnsProtocol::Llmnr, AF_INET) => &l.llmnr_ipv4_scope,
        (DnsProtocol::Llmnr, AF_INET6) => &l.llmnr_ipv6_scope,
        (DnsProtocol::Mdns, AF_INET) => &l.mdns_ipv4_scope,
        (DnsProtocol::Mdns, AF_INET6) => &l.mdns_ipv6_scope,
        _ => return None,
    }
    .get()
}

pub fn manager_find_scope(m: &Manager, p: &DnsPacket) -> Option<Rc<DnsScope>> {
    manager_find_scope_from_protocol(m, p.ifindex, p.protocol, p.family)
}

pub fn manager_verify_all(m: &mut Manager) {
    for s in m.dns_scopes.to_vec() {
        dns_zone_verify_all(m, &s.zone);
    }
}

pub fn manager_is_own_hostname(m: &Manager, name: &str) -> Result<bool> {
    for own in [&m.llmnr_hostname, &m.mdns_hostname, &m.full_hostname] {
        if let Some(own) = own
            && dns_name_equal(name, own)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Those of the system, all links and all delegates, each once. The fallback ones only if there are no others.
pub fn manager_compile_dns_servers(m: &mut Manager) -> Result<Vec<Rc<DnsServer>>> {
    let mut servers: IndexSet<Rc<DnsServer>> = m.dns_servers.to_vec().into_iter().collect();
    for l in m.links() {
        servers.extend(l.dns_servers.to_vec());
    }
    for d in m.delegates() {
        servers.extend(d.dns_servers.to_vec());
    }
    if servers.is_empty() {
        servers.extend(m.fallback_dns_servers.to_vec());
    }
    Ok(servers.into_iter().collect())
}

/// `filter_route` chooses between domains for routing only and others, `None` takes both.
pub fn manager_compile_search_domains(
    m: &mut Manager,
    filter_route: Option<bool>,
) -> Result<IndexSet<DnsName>> {
    let mut all = m.search_domains.to_vec();
    for d in m.delegates() {
        all.extend(d.search_domains.to_vec());
    }
    for l in m.links() {
        all.extend(l.search_domains.to_vec());
    }
    Ok(all
        .iter()
        .filter(|d| filter_route.is_none_or(|f| d.route_only.get() == f))
        .map(|d| DnsName::from(d.name.as_str()))
        .collect())
}

pub fn manager_get_dnssec_mode(m: &Manager) -> DnssecMode {
    m.dnssec_mode.unwrap_or(DnssecMode::No)
}

pub fn manager_dnssec_supported(m: &mut Manager) -> bool {
    if manager_get_dnssec_mode(m) == DnssecMode::No {
        return false;
    }
    if let Some(server) = manager_get_dns_server(m)
        && !dns_server_dnssec_supported(m, &server)
    {
        return false;
    }
    m.links().iter().all(|l| link_dnssec_supported(m, l))
}

pub fn manager_get_dns_over_tls_mode(m: &Manager) -> DnsOverTlsMode {
    m.dns_over_tls_mode.unwrap_or(DnsOverTlsMode::No)
}

pub fn manager_dnssec_verdict(m: &mut Manager, verdict: DnssecVerdict, key: &DnsResourceKey) {
    log_debug!("Found verdict for lookup {key}: {verdict}");
    m.n_dnssec_verdict[verdict as usize] += 1;
}

/// Whether there is at least one interface with a routable address.
pub fn manager_routable(m: &Manager) -> bool {
    m.links.values().any(|l| link_relevant(l, AF_UNSPEC, false))
}

pub fn manager_flush_caches(m: &mut Manager, log_level: i32) {
    for scope in m.dns_scopes.to_vec() {
        dns_cache_flush(&mut scope.cache.borrow_mut());
    }
    // What the subscribers know came from the caches.
    dns_browse_services_purge(m, AF_UNSPEC);
    dns_browse_services_restart(m);

    log_full!(log_level, "Flushed all caches.");
}

pub fn manager_reset_server_features(m: &mut Manager) {
    let servers = all_dns_servers(m);
    dns_server_reset_features_all(m, servers);
    log_info!("Resetting learnt feature levels on all servers.");
}

/// The files with what the bus set for a link are for the next instance of the daemon, as long as the link exists.
pub fn manager_cleanup_saved_user(m: &mut Manager) {
    let dir = match std::fs::read_dir("/run/systemd/resolve/netif/") {
        Ok(dir) => dir,
        Err(e) => {
            let e = errno_of(&e);
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Failed to open interface directory");
            }
            return;
        }
    };
    for entry in dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                log_error_errno!(errno_of(&e), "Failed to read interface directory");
                return;
            }
        };
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        // Another name is that of a temporary file from a previous run. If networkd manages the link now, the settings are useless.
        let name = entry.file_name().to_string_lossy().into_owned();
        let link = parse_ifindex(&name).ok().and_then(|i| m.links.get(&i));
        if link.is_some_and(|l| !l.is_managed.get()) {
            continue;
        }
        if let Err(e) = std::fs::remove_file(entry.path()) {
            log_warning_errno!(
                errno_of(&e),
                "Failed to remove left-over interface configuration file '{name}', ignoring"
            );
        }
    }
}

/// New names for the services that somebody else has registered as well. Returns whether there are any.
pub fn manager_next_dnssd_names(m: &mut Manager) -> bool {
    let mut tried = false;
    for s in m.dnssd_registered_services.values() {
        if !s.withdrawn.get() {
            continue;
        }
        let old = s.name_template.take().unwrap_or_default();
        s.name_template
            .replace(Some(manager_next_random_name(&old)));
        s.withdrawn.set(false);
        tried = true;
    }
    if tried {
        manager_refresh_rrs(m);
    }
    tried
}

/// Whether this would be a loop.
pub fn manager_server_is_stub(m: &Manager, s: &DnsServer) -> bool {
    let port = dns_server_port(s);
    // The parser of the configuration skips this one already.
    if s.address == INADDR_DNS_STUB && port == 53 {
        return true;
    }
    m.dns_extra_stub_listeners
        .iter()
        .any(|l| s.address == l.address && port == dns_stub_listener_extra_port(l))
}

/// Rather have packets fragmented on the way than be open to forged ICMP messages about the MTU of the path, see
/// https://blog.apnic.net/2019/07/12/its-time-to-consider-avoiding-ip-fragmentation-in-the-dns/
/// But we watch out for fragments, and never announce a larger size than that of the largest one. What needs more goes by TCP.
pub fn socket_disable_pmtud(fd: BorrowedFd<'_>, af: i32) -> Result {
    let af = if af == AF_UNSPEC {
        socket_get_family(fd)?
    } else {
        af
    };
    match af {
        // Not documented, but turns off the bit "Don't Fragment".
        AF_INET => setsockopt_int(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_OMIT,
        ),
        // Here only the sender fragments and discovery is mandatory. With the minimal MTU there is nothing to be discovered.
        AF_INET6 => setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MTU, IPV6_MIN_MTU),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

const IPV6_MIN_MTU: i32 = 1280;

pub fn dns_manager_dump_statistics_json(m: &Manager) -> Result<Value> {
    let (mut size, mut hit, mut miss) = (0, 0, 0);
    for s in m.dns_scopes.to_vec() {
        let cache = s.cache.borrow();
        size += dns_cache_size(&cache) as u64;
        hit += u64::from(cache.n_hit);
        miss += u64::from(cache.n_miss);
    }
    let verdict = |v: DnssecVerdict| m.n_dnssec_verdict[v as usize];
    Ok(Builder::new()
        .pair(
            "transactions",
            Builder::new()
                .unsigned("currentTransactions", m.dns_transactions.len() as u64)
                .unsigned("totalTransactions", m.n_transactions_total)
                .unsigned("totalTimeouts", m.n_timeouts_total)
                .unsigned("totalTimeoutsServedStale", m.n_timeouts_served_stale_total)
                .unsigned("totalFailedResponses", m.n_failure_responses_total)
                .unsigned(
                    "totalFailedResponsesServedStale",
                    m.n_failure_responses_served_stale_total,
                ),
        )
        .pair(
            "cache",
            Builder::new()
                .unsigned("size", size)
                .unsigned("hits", hit)
                .unsigned("misses", miss),
        )
        .pair(
            "dnssec",
            Builder::new()
                .unsigned("secure", verdict(DnssecVerdict::Secure))
                .unsigned("insecure", verdict(DnssecVerdict::Insecure))
                .unsigned("bogus", verdict(DnssecVerdict::Bogus))
                .unsigned("indeterminate", verdict(DnssecVerdict::Indeterminate)),
        )
        .build())
}

pub fn dns_manager_reset_statistics(m: &mut Manager) {
    for s in m.dns_scopes.to_vec() {
        let mut cache = s.cache.borrow_mut();
        cache.n_hit = 0;
        cache.n_miss = 0;
    }
    m.n_transactions_total = 0;
    m.n_timeouts_total = 0;
    m.n_timeouts_served_stale_total = 0;
    m.n_failure_responses_total = 0;
    m.n_failure_responses_served_stale_total = 0;
    m.n_dnssec_verdict = [0; DnssecVerdict::COUNT];
}

/// The configuration of the system, a link or a delegate. What is `None` or empty does not show up.
#[derive(Default)]
struct DnsConfiguration {
    ifname: Option<Rc<str>>,
    ifindex: i32,
    delegate: Option<String>,
    default_route: Option<bool>,
    current_dns_server: Option<Rc<DnsServer>>,
    dns_servers: Vec<Rc<DnsServer>>,
    fallback_dns_servers: Vec<Rc<DnsServer>>,
    search_domains: Vec<Rc<DnsSearchDomain>>,
    negative_trust_anchors: Vec<String>,
    dns_scopes: Vec<Rc<DnsScope>>,
    dnssec: Option<(DnssecMode, bool)>,
    dns_over_tls_mode: Option<DnsOverTlsMode>,
    llmnr_support: Option<ResolveSupport>,
    mdns_support: Option<ResolveSupport>,
    resolv_conf_mode: Option<ResolvConfMode>,
}

fn dns_configuration_to_json(c: &DnsConfiguration) -> Result<Value> {
    /// Null instead of an empty array.
    fn array<T>(items: &[Rc<T>], f: impl Fn(&T) -> Result<Value>) -> Result<Value> {
        if items.is_empty() {
            return Ok(Value::NULL);
        }
        let items: Result<Vec<Value>> = items.iter().map(|i| f(i)).collect();
        items.map(Value::from)
    }
    let server = dns_server_dump_configuration_to_json;
    let current = c.current_dns_server.as_deref().map(server).transpose()?;

    let mut b = Builder::new()
        .string_non_empty("ifname", c.ifname.as_deref())
        .pair_condition(c.ifindex > 0, "ifindex", c.ifindex)
        .string_non_empty("delegate", c.delegate.as_deref())
        .tristate_non_null("defaultRoute", c.default_route)
        .non_null("currentServer", current)
        .non_null("servers", array(&c.dns_servers, server)?)
        .non_null("fallbackServers", array(&c.fallback_dns_servers, server)?)
        .non_null(
            "searchDomains",
            array(&c.search_domains, dns_search_domain_dump_to_json)?,
        )
        .strv_non_empty("negativeTrustAnchors", &c.negative_trust_anchors);
    if let Some((mode, supported)) = c.dnssec {
        b = b
            .boolean("dnssecSupported", supported)
            .string("dnssec", mode.as_str());
    }
    Ok(b.string_non_empty(
        "dnsOverTLS",
        c.dns_over_tls_mode.map(DnsOverTlsMode::as_str),
    )
    .enumeration_non_empty("llmnr", c.llmnr_support.map(ResolveSupport::as_str))
    .enumeration_non_empty("mDNS", c.mdns_support.map(ResolveSupport::as_str))
    .enumeration_non_empty(
        "resolvConfMode",
        c.resolv_conf_mode.map(ResolvConfMode::as_str),
    )
    .non_null(
        "scopes",
        array(&c.dns_scopes, |s| dns_scope_to_json(s, false))?,
    )
    .build())
}

/// In the order in which C sorts them for JSON: by the last label first.
fn names(set: &IndexSet<DnsName>) -> Vec<String> {
    let mut names: Vec<_> = set.iter().map(|n| n.0.clone()).collect();
    names.sort_by(|a, b| dns_name_compare_func(a, b));
    names
}

fn global_dns_configuration(m: &mut Manager) -> DnsConfiguration {
    // Comes first, since it may read resolv.conf, which replaces servers and domains.
    let current_dns_server = manager_get_dns_server(m);
    let dnssec = Some((manager_get_dnssec_mode(m), manager_dnssec_supported(m)));
    DnsConfiguration {
        current_dns_server,
        dns_servers: m.dns_servers.to_vec(),
        fallback_dns_servers: m.fallback_dns_servers.to_vec(),
        search_domains: m.search_domains.to_vec(),
        negative_trust_anchors: names(&m.trust_anchor.negative_by_name),
        dns_scopes: m.unicast_scope.iter().cloned().collect(),
        dnssec,
        dns_over_tls_mode: Some(manager_get_dns_over_tls_mode(m)),
        llmnr_support: Some(m.llmnr_support),
        mdns_support: Some(m.mdns_support),
        resolv_conf_mode: resolv_conf_mode().ok(),
        ..Default::default()
    }
}

fn link_dns_configuration(m: &mut Manager, l: &Rc<Link>) -> DnsConfiguration {
    let scopes = [
        &l.unicast_scope,
        &l.llmnr_ipv4_scope,
        &l.llmnr_ipv6_scope,
        &l.mdns_ipv4_scope,
        &l.mdns_ipv6_scope,
    ];
    DnsConfiguration {
        ifname: l.ifname.borrow().clone(),
        ifindex: l.ifindex,
        default_route: Some(link_get_default_route(l)),
        current_dns_server: link_get_dns_server(m, l),
        dns_servers: l.dns_servers.to_vec(),
        search_domains: l.search_domains.to_vec(),
        negative_trust_anchors: names(&l.dnssec_negative_trust_anchors.borrow()),
        dns_scopes: scopes.iter().filter_map(|s| s.get()).collect(),
        dnssec: Some((link_get_dnssec_mode(m, l), link_dnssec_supported(m, l))),
        dns_over_tls_mode: Some(link_get_dns_over_tls_mode(m, l)),
        llmnr_support: Some(link_get_llmnr_support(m, l)),
        mdns_support: Some(link_get_mdns_support(m, l)),
        ..Default::default()
    }
}

fn delegate_dns_configuration(m: &mut Manager, d: &Rc<DnsDelegate>) -> DnsConfiguration {
    DnsConfiguration {
        delegate: Some(d.id.clone()),
        // False by default, see dns_scope_is_default_route().
        default_route: Some(d.default_route.get() == Some(true)),
        current_dns_server: dns_delegate_get_dns_server(m, d),
        dns_servers: d.dns_servers.to_vec(),
        search_domains: d.search_domains.to_vec(),
        dns_scopes: d.scope.get().into_iter().collect(),
        ..Default::default()
    }
}

pub fn manager_dump_dns_configuration_json(m: &mut Manager) -> Result<Value> {
    let mut configuration = vec![dns_configuration_to_json(&global_dns_configuration(m))?];
    for l in m.links() {
        configuration.push(dns_configuration_to_json(&link_dns_configuration(m, &l))?);
    }
    for d in m.delegates() {
        let c = delegate_dns_configuration(m, &d);
        configuration.push(dns_configuration_to_json(&c)?);
    }
    Ok(Builder::new().pair("configuration", configuration).build())
}

/// `l` is what changed, `None` stands for the global settings.
pub fn manager_send_dns_configuration_changed(
    m: &mut Manager,
    l: Option<&Rc<Link>>,
    reset: bool,
) -> Result {
    if m.varlink_dns_configuration_subscription.is_empty() {
        return Ok(());
    }

    if reset {
        dns_server_reset_accessible_all(&m.dns_servers);
        if let Some(l) = l {
            dns_server_reset_accessible_all(&l.dns_servers);
        }
    }

    let configuration = manager_dump_dns_configuration_json(m)
        .map_err(|e| log_warning_errno!(e, "Failed to dump DNS configuration json"))?;
    if m.dns_configuration_json
        .as_ref()
        .is_some_and(|old| json::equal(&configuration, old))
    {
        return Ok(());
    }
    m.dns_configuration_json = Some(configuration.clone());
    varlink_many_notify(&m.varlink_dns_configuration_subscription, configuration)
        .map_err(|e| log_warning_errno!(e, "Failed to send DNS configuration event"))
}

pub fn manager_start_dns_configuration_monitor(m: &mut Manager) -> Result {
    debug_assert!(
        m.dns_configuration_json.is_none(),
        "the monitor was started already"
    );
    debug_assert!(
        m.netlink_new_route_slot.is_none() && m.netlink_del_route_slot.is_none(),
        "the monitor watches routes already"
    );

    dns_server_reset_accessible_all(&m.dns_servers);
    for l in m.links() {
        dns_server_reset_accessible_all(&l.dns_servers);
    }
    m.dns_configuration_json = Some(manager_dump_dns_configuration_json(m)?);

    let rtnl = m.rtnl.clone().ok_or(Errno::ENOTCONN)?;
    let add =
        |type_, description| rtnl.add_match(type_, Rc::new(manager_process_route), description);
    m.netlink_new_route_slot = Some(add(RTM_NEWROUTE, "resolve-NEWROUTE")?);
    m.netlink_del_route_slot = Some(add(RTM_DELROUTE, "resolve-DELROUTE")?);
    Ok(())
}

pub fn manager_stop_dns_configuration_monitor(m: &mut Manager) {
    m.dns_configuration_json = None;
    for slot in [
        m.netlink_new_route_slot.take(),
        m.netlink_del_route_slot.take(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(rtnl) = &m.rtnl {
            rtnl.disconnect(slot);
        }
    }
}

#[cfg(test)]
#[path = "tests/manager.rs"]
mod tests;
