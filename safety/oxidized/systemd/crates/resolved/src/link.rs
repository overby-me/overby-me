//! Network interfaces, with the settings that networkd and the bus have for them.

use std::io::Write;

use libsystemd_network::network_util::{LinkOperationalState, network_link_get_operational_state};
use libsystemd_network::sd_network::{
    sd_network_link_get_dns, sd_network_link_get_dns_default_route,
    sd_network_link_get_dns_over_tls, sd_network_link_get_dnssec,
    sd_network_link_get_dnssec_negative_trust_anchors, sd_network_link_get_llmnr,
    sd_network_link_get_mdns, sd_network_link_get_route_domains,
    sd_network_link_get_search_domains, sd_network_link_get_setup_state, sd_network_link_get_stat,
};
use nix::sys::stat::{FileStat, Mode, fchmod};
use sd_basic::env_file::parse_env_file;
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::in_addr_util::{in_addr_family, in_addr_is_link_local};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::parse_boolean;
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;
use sd_basic::stat_util::stat_inode_unmodified;
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary};
use sd_dns::dns_domain::dns_name_parent;
use sd_dns::dns_rr::{
    DnsRData, dns_resource_key_new, dns_resource_record_new, dns_resource_record_new_reverse,
};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA};
use sd_dns::resolve_util::{
    dns_over_tls_mode_from_string, dnssec_mode_from_string, resolve_support_from_string,
};
use sd_net_shared::netif_util::netif_has_carrier;
use sd_netlink::Message;
use sd_netlink::linux::{
    IFA_F_DEPRECATED, IFA_F_TENTATIVE, IFF_DORMANT, IFF_LOOPBACK, IFF_LOWER_UP, IFF_MULTICAST,
    IFF_UP,
};
use sd_netlink::netlink_types_rtnl::{IFA_FLAGS, IFLA_IFNAME, IFLA_MTU, IFLA_OPERSTATE};

use crate::conf::ResolveConfigSource;
use crate::dns_browse_services::dns_browse_services_restart;
use crate::dns_cache::dns_cache_flush;
use crate::dns_scope::{
    DnsScopeOrigin, dns_scope_add_dnssd_registered_services, dns_scope_announce, dns_scope_free,
    dns_scope_is_default_route, dns_scope_new, dns_scope_remove_dnssd_registered_services,
};
use crate::dns_search_domain::{
    DnsSearchDomainType, dns_search_domain_find, dns_search_domain_mark_all,
    dns_search_domain_move_back_and_unmark, dns_search_domain_new, dns_search_domain_unlink_all,
    dns_search_domain_unlink_marked,
};
use crate::dns_server::{
    DnsServerType, dns_server_dnssec_supported, dns_server_find, dns_server_is_fallback,
    dns_server_mark_all, dns_server_move_back_and_unmark, dns_server_new, dns_server_ref,
    dns_server_reset_accessible_all, dns_server_reset_features_all, dns_server_string_full,
    dns_server_unlink_all, dns_server_unlink_marked, dns_server_unref, manager_set_dns_server,
};
use crate::dns_zone::{LLMNR_DEFAULT_TTL, MDNS_DEFAULT_TTL, dns_zone_put, dns_zone_remove_rr};
use crate::llmnr::manager_llmnr_start;
use crate::log_macros::HasIfname;
use crate::manager::{manager_get_dns_over_tls_mode, manager_get_dnssec_mode};
use crate::mdns::manager_mdns_start;
use crate::prelude::*;

pub const LINK_SEARCH_DOMAINS_MAX: usize = 1024;
pub const LINK_DNS_SERVERS_MAX: usize = 256;
pub const LINK_NEGATIVE_TRUST_ANCHORS_MAX: usize = 2048;

/// `IF_OPER_UNKNOWN`
pub const IF_OPER_UNKNOWN: u8 = 0;

pub struct LinkAddress {
    pub link: Rc<Link>,

    pub in_addr: IpAddr,
    pub in_addr_broadcast: Cell<Option<IpAddr>>,
    pub prefixlen: Cell<u8>,

    pub scope: Cell<u8>,
    pub flags: Cell<u32>,

    pub llmnr_address_rr: Ptr<DnsResourceRecord>,
    pub llmnr_ptr_rr: Ptr<DnsResourceRecord>,
    pub mdns_address_rr: Ptr<DnsResourceRecord>,
    pub mdns_ptr_rr: Ptr<DnsResourceRecord>,
}

pub struct Link {
    pub ifindex: i32,
    pub flags: Cell<u32>,

    pub addresses: List<LinkAddress>,

    pub dns_servers: List<DnsServer>,
    pub current_dns_server: Ptr<DnsServer>,

    pub search_domains: List<DnsSearchDomain>,

    pub default_route: Cell<Option<bool>>,

    pub llmnr_support: Cell<ResolveSupport>,
    pub mdns_support: Cell<ResolveSupport>,
    /// `None`: as the manager.
    pub dns_over_tls_mode: Cell<Option<DnsOverTlsMode>>,
    /// `None`: as the manager.
    pub dnssec_mode: Cell<Option<DnssecMode>>,
    pub dnssec_negative_trust_anchors: RefCell<IndexSet<DnsName>>,

    pub unicast_scope: Ptr<DnsScope>,
    pub llmnr_ipv4_scope: Ptr<DnsScope>,
    pub llmnr_ipv6_scope: Ptr<DnsScope>,
    pub mdns_ipv4_scope: Ptr<DnsScope>,
    pub mdns_ipv6_scope: Ptr<DnsScope>,

    pub networkd_state_file_stat: Cell<Option<FileStat>>,
    pub networkd_operstate: Cell<LinkOperationalState>,
    pub is_managed: Cell<bool>,

    pub ifname: RefCell<Option<Rc<str>>>,
    pub mtu: Cell<u32>,
    pub operstate: Cell<u8>,

    pub loaded: Cell<bool>,
    pub state_file: String,

    pub unicast_relevant: Cell<bool>,
}

impl HasIfname for Link {
    fn log_ifname(&self) -> Option<Rc<str>> {
        self.ifname.borrow().clone()
    }
}

impl Link {
    /// What `link_new()` starts with. For unit tests, which have links that the manager does not know.
    pub fn with_defaults(ifindex: i32) -> Self {
        Self {
            ifindex,
            flags: Cell::new(0),
            addresses: List::default(),
            dns_servers: List::default(),
            current_dns_server: Ptr::default(),
            search_domains: List::default(),
            default_route: Cell::new(None),
            llmnr_support: Cell::new(ResolveSupport::Yes),
            mdns_support: Cell::new(ResolveSupport::Yes),
            dns_over_tls_mode: Cell::new(None),
            dnssec_mode: Cell::new(None),
            dnssec_negative_trust_anchors: RefCell::default(),
            unicast_scope: Ptr::default(),
            llmnr_ipv4_scope: Ptr::default(),
            llmnr_ipv6_scope: Ptr::default(),
            mdns_ipv4_scope: Ptr::default(),
            mdns_ipv6_scope: Ptr::default(),
            networkd_state_file_stat: Cell::new(None),
            networkd_operstate: Cell::new(LinkOperationalState::Missing),
            is_managed: Cell::new(false),
            ifname: RefCell::new(None),
            mtu: Cell::new(0),
            operstate: Cell::new(IF_OPER_UNKNOWN),
            loaded: Cell::new(false),
            state_file: format!("/run/systemd/resolve/netif/{ifindex}"),
            unicast_relevant: Cell::new(false),
        }
    }

    /// Empty until the kernel told the name.
    pub fn ifname(&self) -> Rc<str> {
        self.log_ifname().unwrap_or_else(|| "".into())
    }
}

/// Frees a scope that the link or the manager has.
fn drop_scope(m: &mut Manager, scope: &Ptr<DnsScope>) {
    if let Some(s) = scope.get() {
        dns_scope_free(m, &s);
        scope.set(None);
    }
}

pub fn link_new(m: &mut Manager, ifindex: i32) -> Result<Rc<Link>> {
    debug_assert!(ifindex > 0, "{ifindex} is not the index of a link");
    if m.links.contains_key(&ifindex) {
        return Err(Errno::EEXIST);
    }
    let l = Rc::new(Link::with_defaults(ifindex));
    m.links.insert(ifindex, l.clone());
    Ok(l)
}

pub fn link_flush_settings(m: &mut Manager, l: &Rc<Link>) {
    l.default_route.set(None);
    l.llmnr_support.set(ResolveSupport::Yes);
    l.mdns_support.set(ResolveSupport::Yes);
    l.dnssec_mode.set(None);
    l.dns_over_tls_mode.set(None);

    dns_server_unlink_all(m, l.dns_servers.to_vec());
    dns_search_domain_unlink_all(m, l.search_domains.to_vec());

    l.dnssec_negative_trust_anchors.take();
}

pub fn link_free(m: &mut Manager, l: &Rc<Link>) {
    for scope in [&l.mdns_ipv4_scope, &l.mdns_ipv6_scope] {
        if let Some(s) = scope.get() {
            let _ = dns_scope_announce(m, Some(&s), true);
        }
    }

    link_flush_settings(m, l);
    for a in l.addresses.to_vec() {
        link_address_free(m, &a);
    }
    m.links.shift_remove(&l.ifindex);

    for scope in [
        &l.unicast_scope,
        &l.llmnr_ipv4_scope,
        &l.llmnr_ipv6_scope,
        &l.mdns_ipv4_scope,
        &l.mdns_ipv6_scope,
    ] {
        drop_scope(m, scope);
    }
}

pub fn link_allocate_scopes(m: &mut Manager, l: &Rc<Link>) {
    // If the link becomes relevant or is no longer, we might talk to different servers now, even if they have the same addresses
    // as before.
    let unicast_relevant = link_relevant(l, AF_UNSPEC, false);
    if l.unicast_relevant.replace(unicast_relevant) != unicast_relevant {
        let servers = m.fallback_dns_servers.to_vec();
        dns_server_reset_features_all(m, servers);
        let servers = m.dns_servers.to_vec();
        dns_server_reset_features_all(m, servers);

        // With a split horizon, DNS looks different through another interface.
        if let Some(scope) = &m.unicast_scope {
            dns_cache_flush(&mut scope.cache.borrow_mut());
        }
    }

    if !unicast_relevant || l.dns_servers.is_empty() {
        drop_scope(m, &l.unicast_scope);
    } else if l.unicast_scope.is_none() {
        dns_server_reset_features_all(m, l.dns_servers.to_vec());
        link_new_scope(m, l, &l.unicast_scope, DnsProtocol::Dns, AF_UNSPEC, "DNS");
    }

    for (scope, protocol, family, what) in [
        (
            &l.llmnr_ipv4_scope,
            DnsProtocol::Llmnr,
            AF_INET,
            "LLMNR IPv4",
        ),
        (
            &l.llmnr_ipv6_scope,
            DnsProtocol::Llmnr,
            AF_INET6,
            "LLMNR IPv6",
        ),
        (&l.mdns_ipv4_scope, DnsProtocol::Mdns, AF_INET, "mDNS IPv4"),
        (&l.mdns_ipv6_scope, DnsProtocol::Mdns, AF_INET6, "mDNS IPv6"),
    ] {
        let support = if protocol == DnsProtocol::Llmnr {
            link_get_llmnr_support(m, l)
        } else {
            link_get_mdns_support(m, l)
        };
        if !link_relevant(l, family, true) || support == ResolveSupport::No {
            drop_scope(m, scope);
        } else if scope.is_none() {
            link_new_scope(m, l, scope, protocol, family, what);
            if protocol == DnsProtocol::Mdns {
                dns_browse_services_restart(m);
            }
        }
    }
}

fn link_new_scope(
    m: &mut Manager,
    l: &Rc<Link>,
    slot: &Ptr<DnsScope>,
    protocol: DnsProtocol,
    family: i32,
    what: &str,
) {
    match dns_scope_new(m, DnsScopeOrigin::Link, Some(l), None, protocol, family) {
        Ok(s) => drop(slot.set(Some(s))),
        Err(e) => {
            log_link_warning_errno!(l, e, "Failed to allocate {what} scope, ignoring");
        }
    }
}

pub fn link_add_rrs(m: &mut Manager, l: &Rc<Link>, force_remove: bool) {
    for a in l.addresses.to_vec() {
        link_address_add_rrs(m, &a, force_remove);
    }

    let add = !force_remove && link_get_mdns_support(m, l) == ResolveSupport::Yes;
    for (scope, family) in [(&l.mdns_ipv4_scope, "IPv4"), (&l.mdns_ipv6_scope, "IPv6")] {
        let Some(scope) = scope.get() else {
            continue;
        };
        if add {
            if let Err(e) = dns_scope_add_dnssd_registered_services(m, &scope) {
                log_link_warning_errno!(l, e, "Failed to add {family} DNS-SD services, ignoring");
            }
        } else if let Err(e) = dns_scope_remove_dnssd_registered_services(m, &scope) {
            log_link_warning_errno!(l, e, "Failed to remove {family} DNS-SD services, ignoring");
        }
    }
}

pub fn link_process_rtnl(_m: &mut Manager, l: &Rc<Link>, message: &Message) -> Result {
    l.flags.set(message.link_get_flags()?);
    if let Ok(mtu) = message.read_u32(IFLA_MTU) {
        l.mtu.set(mtu);
    }
    if let Ok(operstate) = message.read_u8(IFLA_OPERSTATE) {
        l.operstate.set(operstate);
    }

    let old = l.log_ifname();
    if let Ok(name) = message.read_string(IFLA_IFNAME)
        && old.as_deref() != Some(&*name)
    {
        if let Some(old) = old {
            log_link_debug!(l, "Interface name change detected: {old} -> {name}");
        }
        l.ifname.replace(Some(name.into()));
    }
    Ok(())
}

fn link_update_dns_server_one(m: &mut Manager, l: &Rc<Link>, s: &str) -> Result {
    let a = in_addr_port_ifindex_name_from_string_auto(s)?;
    if a.ifindex != 0 && a.ifindex != l.ifindex {
        return Err(Errno::EINVAL);
    }
    // By default, the port number is determined with the feature level. See dns_transaction_port() and dns_server_port().
    let port = if matches!(a.port, 53 | 853) {
        0
    } else {
        a.port
    };

    let name = a.server_name.as_deref();
    if let Some(s) = dns_server_find(&l.dns_servers, a.address, port, 0, name) {
        dns_server_move_back_and_unmark(m, &s);
        return Ok(());
    }
    dns_server_new(
        m,
        DnsServerType::Link,
        Some(l),
        None,
        a.address,
        port,
        0,
        name,
        ResolveConfigSource::Networkd,
    )
    .map(drop)
}

/// ENODATA is no error: networkd has nothing to say about this.
fn unless_no_data<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::ENODATA) => Ok(None),
        r => r.map(Some),
    }
}

fn link_update_dns_servers(m: &mut Manager, l: &Rc<Link>) -> Result {
    let r = unless_no_data(sd_network_link_get_dns(l.ifindex)).and_then(|nameservers| {
        let Some(nameservers) = nameservers else {
            return Ok(false);
        };
        dns_server_mark_all(&l.dns_servers);
        nameservers
            .iter()
            .try_for_each(|s| link_update_dns_server_one(m, l, s))?;
        Ok(true)
    });
    if r != Ok(true) {
        dns_server_unlink_all(m, l.dns_servers.to_vec());
        return r.map(drop);
    }
    dns_server_unlink_marked(m, l.dns_servers.to_vec());
    dns_server_reset_accessible_all(&l.dns_servers);
    Ok(())
}

fn link_update_default_route(m: &mut Manager, l: &Rc<Link>) -> Result {
    let r = unless_no_data(sd_network_link_get_dns_default_route(l.ifindex));
    match r {
        Ok(Some(b)) => link_set_default_route(m, l, Some(b)),
        _ => l.default_route.set(None),
    }
    r.map(drop)
}

fn link_update_llmnr_support(l: &Link) -> Result {
    l.llmnr_support.set(ResolveSupport::Yes);
    if let Some(b) = unless_no_data(sd_network_link_get_llmnr(l.ifindex))? {
        l.llmnr_support
            .set(resolve_support_from_string(&b).ok_or(Errno::EINVAL)?);
    }
    Ok(())
}

fn link_update_mdns_support(l: &Link) -> Result {
    l.mdns_support.set(ResolveSupport::Yes);
    if let Some(b) = unless_no_data(sd_network_link_get_mdns(l.ifindex))? {
        l.mdns_support
            .set(resolve_support_from_string(&b).ok_or(Errno::EINVAL)?);
    }
    Ok(())
}

pub fn link_set_dns_over_tls_mode(m: &mut Manager, l: &Rc<Link>, mode: Option<DnsOverTlsMode>) {
    l.dns_over_tls_mode.set(mode);
    drop_scope(m, &l.unicast_scope);
}

fn link_update_dns_over_tls_mode(l: &Link) -> Result {
    l.dns_over_tls_mode.set(None);
    if let Some(b) = unless_no_data(sd_network_link_get_dns_over_tls(l.ifindex))? {
        let mode = dns_over_tls_mode_from_string(&b).ok_or(Errno::EINVAL)?;
        l.dns_over_tls_mode.set(Some(mode));
    }
    Ok(())
}

pub fn link_set_dnssec_mode(m: &mut Manager, l: &Rc<Link>, mode: Option<DnssecMode>) {
    if l.dnssec_mode.replace(mode) != mode {
        drop_scope(m, &l.unicast_scope);
    }
}

fn link_update_dnssec_mode(m: &mut Manager, l: &Rc<Link>) -> Result {
    l.dnssec_mode.set(None);
    if let Some(b) = unless_no_data(sd_network_link_get_dnssec(l.ifindex))? {
        let mode = dnssec_mode_from_string(&b).ok_or(Errno::EINVAL)?;
        link_set_dnssec_mode(m, l, Some(mode));
    }
    Ok(())
}

fn link_update_dnssec_negative_trust_anchors(l: &Link) -> Result {
    l.dnssec_negative_trust_anchors.take();
    let ntas = unless_no_data(sd_network_link_get_dnssec_negative_trust_anchors(l.ifindex))?;
    let ntas = ntas.unwrap_or_default();
    l.dnssec_negative_trust_anchors
        .replace(ntas.iter().map(|n| DnsName::from(n.as_str())).collect());
    Ok(())
}

fn link_update_search_domain_one(
    m: &mut Manager,
    l: &Rc<Link>,
    name: &str,
    route_only: bool,
) -> Result {
    let d = match dns_search_domain_find(&l.search_domains, name)? {
        Some(d) => {
            dns_search_domain_move_back_and_unmark(m, &d);
            d
        }
        None => dns_search_domain_new(m, DnsSearchDomainType::Link, Some(l), None, name)?,
    };
    d.route_only.set(route_only);
    Ok(())
}

/// Returns false if networkd knows nothing about this interface, which is fine.
fn link_read_search_domains(m: &mut Manager, l: &Rc<Link>) -> Result<bool> {
    let sdomains = unless_no_data(sd_network_link_get_search_domains(l.ifindex))?;
    let rdomains = unless_no_data(sd_network_link_get_route_domains(l.ifindex))?;
    if sdomains.is_none() && rdomains.is_none() {
        return Ok(false);
    }
    dns_search_domain_mark_all(&l.search_domains);
    for (domains, route_only) in [(sdomains, false), (rdomains, true)] {
        for name in domains.unwrap_or_default() {
            link_update_search_domain_one(m, l, &name, route_only)?;
        }
    }
    Ok(true)
}

fn link_update_search_domains(m: &mut Manager, l: &Rc<Link>) -> Result {
    let r = link_read_search_domains(m, l);
    if r == Ok(true) {
        dns_search_domain_unlink_marked(m, l.search_domains.to_vec());
    } else {
        dns_search_domain_unlink_all(m, l.search_domains.to_vec());
    }
    r.map(drop)
}

fn link_is_managed(l: &Link) -> Result<bool> {
    let state = unless_no_data(sd_network_link_get_setup_state(l.ifindex))?;
    Ok(state.is_some_and(|s| !matches!(&*s, "pending" | "initialized" | "unmanaged")))
}

/// The settings that came from networkd are flushed, but only once.
fn link_enter_unmanaged(m: &mut Manager, l: &Rc<Link>) {
    if l.is_managed.get() {
        link_flush_settings(m, l);
    }
    l.is_managed.set(false);
}

/// From networkd, except when it does not manage this interface.
fn link_read_settings(m: &mut Manager, l: &Rc<Link>) {
    let st = match sd_network_link_get_stat(l.ifindex) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return link_enter_unmanaged(m, l),
        Err(e) => {
            log_link_warning_errno!(
                l,
                e,
                "Failed to stat() networkd's link state file, ignoring"
            );
            return;
        }
    };
    if l.networkd_state_file_stat
        .get()
        .is_some_and(|old| stat_inode_unmodified(&old, &st))
    {
        return;
    }
    l.networkd_state_file_stat.set(Some(st));

    match link_is_managed(l) {
        Ok(true) => l.is_managed.set(true),
        Ok(false) => return link_enter_unmanaged(m, l),
        Err(e) => {
            log_link_warning_errno!(
                l,
                e,
                "Failed to determine whether the interface is managed, ignoring"
            );
            return;
        }
    }

    match network_link_get_operational_state(l.ifindex) {
        Ok(state) => l.networkd_operstate.set(state),
        Err(e) => {
            log_link_warning_errno!(
                l,
                e,
                "Failed to read networkd's link operational state, ignoring"
            );
        }
    }

    let warn = |r: Result, what: &str| {
        if let Err(e) = r {
            log_link_warning_errno!(l, e, "Failed to read {what} for the interface, ignoring");
        }
    };
    warn(link_update_dns_servers(m, l), "DNS servers");
    warn(link_update_llmnr_support(l), "LLMNR support");
    warn(link_update_mdns_support(l), "mDNS support");
    warn(link_update_dns_over_tls_mode(l), "DNS-over-TLS mode");
    warn(link_update_dnssec_mode(m, l), "DNSSEC mode");
    warn(
        link_update_dnssec_negative_trust_anchors(l),
        "DNSSEC negative trust anchors",
    );
    warn(link_update_search_domains(m, l), "search domains");
    if let Err(e) = link_update_default_route(m, l) {
        log_link_warning_errno!(
            l,
            e,
            "Failed to read default route setting for the interface, proceeding anyway"
        );
    }
}

pub fn link_update(m: &mut Manager, l: &Rc<Link>) -> Result {
    link_read_settings(m, l);
    link_load_user(m, l)?;

    if link_get_llmnr_support(m, l) != ResolveSupport::No {
        manager_llmnr_start(m)?;
    }
    if link_get_mdns_support(m, l) != ResolveSupport::No {
        manager_mdns_start(m)?;
    }

    link_allocate_scopes(m, l);
    link_add_rrs(m, l, false);
    Ok(())
}

fn is_family(a: IpAddr, family: i32) -> bool {
    family == AF_UNSPEC || in_addr_family(a) == family
}

/// Whether the link is up and running, with an address that is good for this. For multicast traffic it has to be capable of that,
/// and a link-local address is enough. Otherwise a link-local address will only do for a link-local DNS server on the same link.
pub fn link_relevant(l: &Link, family: i32, local_multicast: bool) -> bool {
    let flags = l.flags.get();
    let has = |f| flags & f == f;
    if flags & (IFF_LOOPBACK | IFF_DORMANT) != 0 || !has(IFF_UP | IFF_LOWER_UP) {
        return false;
    }
    if local_multicast && !has(IFF_MULTICAST) {
        return false;
    }
    if !netif_has_carrier(l.operstate.get(), flags) {
        return false;
    }
    if l.is_managed.get()
        && !matches!(
            l.networkd_operstate.get(),
            LinkOperationalState::DegradedCarrier
                | LinkOperationalState::Degraded
                | LinkOperationalState::Routable
        )
    {
        return false;
    }

    let is_link_local = |s: &Rc<DnsServer>| in_addr_is_link_local(s.address);
    let allow_link_local = local_multicast
        || l.dns_servers
            .find(|s| is_family(s.address, family) && is_link_local(s))
            .is_some();
    l.addresses
        .find(|a| is_family(a.in_addr, family) && link_address_relevant(a, allow_link_local))
        .is_some()
}

pub fn link_find_address(l: &Link, in_addr: IpAddr) -> Option<Rc<LinkAddress>> {
    l.addresses.find(|a| a.in_addr == in_addr)
}

pub fn link_set_dns_server(m: &mut Manager, l: &Rc<Link>, s: Option<&Rc<DnsServer>>) {
    if same(l.current_dns_server.get().as_ref(), s) {
        return;
    }
    if let Some(s) = s {
        log_link_debug!(l, "Switching to DNS server {}.", dns_server_string_full(s));
    }
    if let Some(old) = l.current_dns_server.set(s.map(dns_server_ref)) {
        dns_server_unref(m, old);
    }

    // What is in the cache stays useful if stale records may be served.
    if let Some(scope) = l.unicast_scope.get()
        && m.stale_retention_usec == 0
    {
        dns_cache_flush(&mut scope.cache.borrow_mut());
    }
}

pub fn link_get_dns_server(m: &mut Manager, l: &Rc<Link>) -> Option<Rc<DnsServer>> {
    if l.current_dns_server.is_none() {
        link_set_dns_server(m, l, l.dns_servers.first().as_ref());
    }
    l.current_dns_server.get()
}

/// If there is an `if_current`, the server is changed only if it is the one in use.
pub fn link_next_dns_server(m: &mut Manager, l: &Rc<Link>, if_current: Option<&Rc<DnsServer>>) {
    let Some(current) = l.current_dns_server.get() else {
        // One is picked lazily the next time a DNS server is needed.
        return;
    };
    if if_current.is_some_and(|s| !Rc::ptr_eq(s, &current)) {
        return;
    }
    // One that was unlinked has no next one, start from the beginning of the list then.
    let next = l
        .dns_servers
        .next(&current)
        .or_else(|| l.dns_servers.first());
    link_set_dns_server(m, l, next.as_ref());
}

pub fn link_set_default_route(m: &mut Manager, l: &Rc<Link>, b: Option<bool>) {
    if l.default_route.replace(b) == b {
        return;
    }
    // Fallback servers may not be necessary any more.
    if b == Some(true) && dns_server_is_fallback(m.current_dns_server.as_ref()) {
        manager_set_dns_server(m, None);
    }
}

pub fn link_get_dns_over_tls_mode(m: &Manager, l: &Link) -> DnsOverTlsMode {
    l.dns_over_tls_mode
        .get()
        .unwrap_or_else(|| manager_get_dns_over_tls_mode(m))
}

pub fn link_get_dnssec_mode(m: &Manager, l: &Link) -> DnssecMode {
    l.dnssec_mode
        .get()
        .unwrap_or_else(|| manager_get_dnssec_mode(m))
}

pub fn link_dnssec_supported(m: &mut Manager, l: &Rc<Link>) -> bool {
    if link_get_dnssec_mode(m, l) == DnssecMode::No {
        return false;
    }
    link_get_dns_server(m, l).is_none_or(|s| dns_server_dnssec_supported(m, &s))
}

/// What is in effect, as opposed to the setting of the link.
pub fn link_get_llmnr_support(m: &Manager, l: &Link) -> ResolveSupport {
    l.llmnr_support.get().min(m.llmnr_support)
}

/// What is in effect, as opposed to the setting of the link.
pub fn link_get_mdns_support(m: &Manager, l: &Link) -> ResolveSupport {
    l.mdns_support.get().min(m.mdns_support)
}

/// The setting, or if there is none what is in effect.
pub fn link_get_default_route(l: &Link) -> bool {
    l.default_route.get().unwrap_or_else(|| {
        l.unicast_scope
            .get()
            .is_some_and(|s| dns_scope_is_default_route(&s))
    })
}

pub fn link_address_new(
    _m: &mut Manager,
    l: &Rc<Link>,
    in_addr: IpAddr,
    in_addr_broadcast: Option<IpAddr>,
) -> Result<Rc<LinkAddress>> {
    let a = Rc::new(LinkAddress {
        link: l.clone(),
        in_addr,
        in_addr_broadcast: Cell::new(in_addr_broadcast),
        prefixlen: Cell::new(u8::MAX),
        scope: Cell::new(0),
        flags: Cell::new(0),
        llmnr_address_rr: Ptr::default(),
        llmnr_ptr_rr: Ptr::default(),
        mdns_address_rr: Ptr::default(),
        mdns_ptr_rr: Ptr::default(),
    });
    l.addresses.prepend(&a);
    Ok(a)
}

/// The scope for the family of the address, and the records for its zone.
fn link_address_zone(
    a: &LinkAddress,
    protocol: DnsProtocol,
) -> (
    Option<Rc<DnsScope>>,
    &Ptr<DnsResourceRecord>,
    &Ptr<DnsResourceRecord>,
) {
    let l = &a.link;
    let (scope, address_rr, ptr_rr) = match (protocol, a.in_addr) {
        (DnsProtocol::Llmnr, IpAddr::V4(_)) => {
            (&l.llmnr_ipv4_scope, &a.llmnr_address_rr, &a.llmnr_ptr_rr)
        }
        (DnsProtocol::Llmnr, IpAddr::V6(_)) => {
            (&l.llmnr_ipv6_scope, &a.llmnr_address_rr, &a.llmnr_ptr_rr)
        }
        (_, IpAddr::V4(_)) => (&l.mdns_ipv4_scope, &a.mdns_address_rr, &a.mdns_ptr_rr),
        (_, IpAddr::V6(_)) => (&l.mdns_ipv6_scope, &a.mdns_address_rr, &a.mdns_ptr_rr),
    };
    (scope.get(), address_rr, ptr_rr)
}

fn link_address_remove_rrs(m: &mut Manager, a: &LinkAddress, protocol: DnsProtocol) {
    let (scope, address_rr, ptr_rr) = link_address_zone(a, protocol);
    for slot in [address_rr, ptr_rr] {
        if let Some(rr) = slot.take()
            && let Some(scope) = &scope
        {
            dns_zone_remove_rr(m, &scope.zone, Some(&rr));
        }
    }
}

pub fn link_address_free(m: &mut Manager, a: &Rc<LinkAddress>) {
    a.link.addresses.remove(a);
    link_address_remove_rrs(m, a, DnsProtocol::Llmnr);
    link_address_remove_rrs(m, a, DnsProtocol::Mdns);
}

/// The key of our hostname, which all addresses of the family share. `None` if there is no name yet.
fn manager_host_key(
    m: &mut Manager,
    protocol: DnsProtocol,
    address: IpAddr,
) -> Option<Rc<DnsResourceKey>> {
    let (key, name) = match (protocol, address) {
        (DnsProtocol::Llmnr, IpAddr::V4(_)) => (&mut m.llmnr_host_ipv4_key, &m.llmnr_hostname),
        (DnsProtocol::Llmnr, IpAddr::V6(_)) => (&mut m.llmnr_host_ipv6_key, &m.llmnr_hostname),
        (_, IpAddr::V4(_)) => (&mut m.mdns_host_ipv4_key, &m.mdns_hostname),
        (_, IpAddr::V6(_)) => (&mut m.mdns_host_ipv6_key, &m.mdns_hostname),
    };
    if key.is_none() {
        let type_ = if address.is_ipv4() {
            DNS_TYPE_A
        } else {
            DNS_TYPE_AAAA
        };
        *key = Some(dns_resource_key_new(DNS_CLASS_IN, type_, name.as_deref()?));
    }
    key.clone()
}

fn link_address_add_rrs_one(
    m: &mut Manager,
    a: &LinkAddress,
    protocol: DnsProtocol,
    support: ResolveSupport,
    force_remove: bool,
) {
    let (scope, address_rr, ptr_rr) = link_address_zone(a, protocol);
    let wanted = !force_remove && link_address_relevant(a, true) && support == ResolveSupport::Yes;
    let (Some(scope), true) = (scope, wanted) else {
        link_address_remove_rrs(m, a, protocol);
        return;
    };
    let Some(key) = manager_host_key(m, protocol, a.in_addr) else {
        return;
    };
    let (ttl, zone) = if protocol == DnsProtocol::Llmnr {
        (LLMNR_DEFAULT_TTL, "LLMNR")
    } else {
        (MDNS_DEFAULT_TTL, "MDNS")
    };
    let (rdata, type_, family) = match a.in_addr {
        IpAddr::V4(a) => (DnsRData::A(a), "A", "IPv4"),
        IpAddr::V6(a) => (DnsRData::Aaaa(a), "AAAA", "IPv6"),
    };

    let get_or_new = |slot: &Ptr<DnsResourceRecord>, new: &dyn Fn() -> Rc<DnsResourceRecord>| {
        slot.get().unwrap_or_else(|| {
            let rr = new();
            rr.ttl.set(ttl);
            slot.set(Some(rr.clone()));
            rr
        })
    };
    let address_rr = get_or_new(address_rr, &|| dns_resource_record_new(&key, rdata.clone()));
    let ptr_rr = get_or_new(ptr_rr, &|| {
        dns_resource_record_new_reverse(a.in_addr, key.name())
    });

    if let Err(e) = dns_zone_put(m, &scope.zone, &scope, &address_rr, true) {
        log_link_warning_errno!(
            a.link,
            e,
            "Failed to add {type_} record to {zone} zone, ignoring"
        );
    }
    if let Err(e) = dns_zone_put(m, &scope.zone, &scope, &ptr_rr, false) {
        log_link_warning_errno!(
            a.link,
            e,
            "Failed to add {family} PTR record to {zone} zone, ignoring"
        );
    }
}

pub fn link_address_add_rrs(m: &mut Manager, a: &Rc<LinkAddress>, force_remove: bool) {
    let support = link_get_llmnr_support(m, &a.link);
    link_address_add_rrs_one(m, a, DnsProtocol::Llmnr, support, force_remove);
    let support = link_get_mdns_support(m, &a.link);
    link_address_add_rrs_one(m, a, DnsProtocol::Mdns, support, force_remove);
}

pub fn link_address_update_rtnl(m: &mut Manager, a: &Rc<LinkAddress>, message: &Message) -> Result {
    a.flags.set(message.read_u32(IFA_FLAGS)?);
    if let Ok(prefixlen) = message.addr_get_prefixlen() {
        a.prefixlen.set(prefixlen);
    }
    if let Ok(scope) = message.addr_get_scope() {
        a.scope.set(scope);
    }
    link_allocate_scopes(m, &a.link);
    link_add_rrs(m, &a.link, false);
    Ok(())
}

pub fn link_address_relevant(a: &LinkAddress, allow_link_local: bool) -> bool {
    let limit = if allow_link_local {
        libc::RT_SCOPE_HOST
    } else {
        libc::RT_SCOPE_LINK
    };
    a.flags.get() & (IFA_F_DEPRECATED | IFA_F_TENTATIVE) == 0 && a.scope.get() < limit
}

/// Whether there is a setting that differs from the default, and did not come from networkd.
fn link_needs_save(l: &Link) -> bool {
    !l.is_managed.get()
        && (l.llmnr_support.get() != ResolveSupport::Yes
            || l.mdns_support.get() != ResolveSupport::Yes
            || l.dnssec_mode.get().is_some()
            || l.dns_over_tls_mode.get().is_some()
            || !l.dns_servers.is_empty()
            || !l.search_domains.is_empty()
            || !l.dnssec_negative_trust_anchors.borrow().is_empty()
            || l.default_route.get().is_some())
}

fn link_state(l: &Link) -> String {
    let mut s = format!(
        "# This is private data. Do not parse.\nLLMNR={}\nMDNS={}\n",
        l.llmnr_support.get(),
        l.mdns_support.get()
    );
    let mut add = |key: &str, value: Option<String>| {
        if let Some(value) = value {
            s += &format!("{key}={value}\n");
        }
    };
    let join = |words: Vec<String>| (!words.is_empty()).then(|| words.join(" "));
    let servers = l.dns_servers.to_vec();
    let domains = l.search_domains.to_vec();
    let ntas = l.dnssec_negative_trust_anchors.borrow();

    add("DNSSEC", l.dnssec_mode.get().map(|m| m.to_string()));
    add(
        "DNSOVERTLS",
        l.dns_over_tls_mode.get().map(|m| m.to_string()),
    );
    add(
        "DEFAULT_ROUTE",
        l.default_route
            .get()
            .map(|b| if b { "yes" } else { "no" }.to_owned()),
    );
    add(
        "SERVERS",
        join(
            servers
                .iter()
                .map(|s| dns_server_string_full(s).to_string())
                .collect(),
        ),
    );
    let domain = |d: &Rc<DnsSearchDomain>| {
        let prefix = if d.route_only.get() { "~" } else { "" };
        format!("{prefix}{}", d.name)
    };
    add("DOMAINS", join(domains.iter().map(domain).collect()));
    add("NTAS", join(ntas.iter().map(|n| n.0.clone()).collect()));
    s
}

fn link_write_state(l: &Link) -> Result {
    mkdir_parents(&l.state_file, 0o700)?;
    let (mut f, temp_path) = fopen_temporary(&l.state_file)?;
    let mut temp = TmpfileCleanup::new(AT_FDCWD, Some(temp_path.clone()));
    let _ = fchmod(&f, Mode::from_bits_truncate(0o644));
    f.write_all(link_state(l).as_bytes())
        .map_err(|e| errno_of(&e))?;
    std::fs::rename(&temp_path, &l.state_file).map_err(|e| errno_of(&e))?;
    temp.disarm();
    Ok(())
}

/// For the next instance of the daemon: what the bus set.
pub fn link_save_user(_m: &mut Manager, l: &Rc<Link>) -> Result {
    if !link_needs_save(l) {
        link_remove_user(l);
        return Ok(());
    }
    link_write_state(l).map_err(|e| {
        link_remove_user(l);
        log_link_error_errno!(l, e, "Failed to save link data {}", l.state_file)
    })
}

/// Only once, and not if networkd is our configuration source.
pub fn link_load_user(m: &mut Manager, l: &Rc<Link>) -> Result {
    if l.loaded.replace(true) || l.is_managed.get() {
        return Ok(());
    }
    link_read_state(m, l)
        .map_err(|e| log_link_error_errno!(l, e, "Failed to load link data {}", l.state_file))
}

fn link_read_state(m: &mut Manager, l: &Rc<Link>) -> Result {
    let keys = [
        "LLMNR",
        "MDNS",
        "DNSSEC",
        "DNSOVERTLS",
        "SERVERS",
        "DOMAINS",
        "NTAS",
        "DEFAULT_ROUTE",
    ];
    let state = match parse_env_file(&l.state_file, keys) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r?,
    };
    let [
        llmnr,
        mdns,
        dnssec,
        dns_over_tls,
        servers,
        domains,
        ntas,
        default_route,
    ] = state.each_ref().map(Option::as_deref);

    link_flush_settings(m, l);

    // What we can't recognize leaves the default.
    if let Some(s) = llmnr.and_then(resolve_support_from_string) {
        l.llmnr_support.set(s);
    }
    if let Some(s) = mdns.and_then(resolve_support_from_string) {
        l.mdns_support.set(s);
    }
    if let Some(Ok(b)) = default_route.map(parse_boolean) {
        l.default_route.set(Some(b));
    }
    l.dnssec_mode.set(dnssec.and_then(dnssec_mode_from_string));
    l.dns_over_tls_mode
        .set(dns_over_tls.and_then(dns_over_tls_mode_from_string));

    let mut p = servers;
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        if let Err(e) = link_update_dns_server_one(m, l, &word) {
            log_link_debug_errno!(l, e, "Failed to load DNS server '{word}', ignoring");
        }
    }

    let mut p = domains;
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        let (name, is_route) = match word.strip_prefix('~') {
            Some(name) => (name, true),
            None => (&*word, false),
        };
        if let Err(e) = link_update_search_domain_one(m, l, name, is_route) {
            log_link_debug_errno!(l, e, "Failed to load search domain '{word}', ignoring");
        }
    }

    let mut anchors = IndexSet::new();
    let mut p = ntas;
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        anchors.insert(DnsName::from(word.as_str()));
    }
    if ntas.is_some() {
        l.dnssec_negative_trust_anchors.replace(anchors);
    }
    Ok(())
}

pub fn link_remove_user(l: &Link) {
    let _ = std::fs::remove_file(&l.state_file);
}

/// Whether the domain or any of its parents is a negative trust anchor of the link. True for a name that is not valid, as in C.
pub fn link_negative_trust_anchor_lookup(l: &Link, name: &str) -> bool {
    let anchors = l.dnssec_negative_trust_anchors.borrow();
    let mut name = name;
    loop {
        if anchors.contains(&DnsName::from(name)) {
            return true;
        }
        match dns_name_parent(&mut name) {
            Ok(true) => {}
            r => return r.is_err(),
        }
    }
}

#[cfg(test)]
#[path = "tests/link.rs"]
mod tests;
