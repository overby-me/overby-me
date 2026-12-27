//! Addresses of interfaces: [Address] sections, requests to the kernel, and what it says about them.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::conf_parser::{
    ConfigParseStringFlags, config_parse_in_addr_non_null, config_parse_in_addr_prefix,
    config_parse_string, config_parse_uint32, config_parse_uint32_flag,
    config_parse_uint32_invert_flag,
};
use sd_basic::in_addr_util::{
    in_addr_family, in_addr_is_link_local, in_addr_is_localhost, in_addr_is_localhost_one,
    in_addr_is_null, in_addr_mask, in_addr_prefix_to_string, in_addr_to_string,
    in4_addr_is_link_local, in6_addr_is_link_local,
};
use sd_basic::log::log_enabled;
use sd_basic::parse_util::parse_boolean;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::socket_util::address_label_valid;
use sd_basic::string_util::{empty_to_na, strna};
use sd_basic::time::{format_timespan, now, usec_sub_unsigned};
use sd_event::HasEventLoop;
use sd_netlink::IfaCacheinfo;
use sd_netlink::firewall_util::{
    NFT_SET_PARSE_NETWORK, NftSetSource, config_parse_nft_set, fw_nftables_add_masquerade,
    nfproto_to_string, nft_set_element_modify_any, nft_set_element_modify_ip,
    nft_set_element_modify_iprange,
};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::forward::*;
use crate::networkd_address_generation::Ipv6Token;
use crate::networkd_address_pool::address_pool_acquire;
use crate::networkd_dhcp_prefix_delegation::dhcp_pd_reconfigure_address;
use crate::networkd_dhcp_relay::{link_dhcp_relay_address_dropped, network_adjust_dhcp_relay};
use crate::networkd_dhcp_server::{
    address_acquire_from_dhcp_server_leases_file, network_adjust_dhcp_server,
};
use crate::networkd_dhcp4::dhcp4_update_ipv6_connectivity;
use crate::networkd_ipv4acd::{ipv4acd_bound, ipv4acd_configure, ipv4acd_detach};
use crate::networkd_ipv6ll::link_ipv6ll_enabled_harder;
use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_by_index, link_ipv6ll_gained, link_ipv6ll_lost,
    link_is_ready_to_configure, link_set_state, link_update_operstate,
};
use crate::networkd_ndisc::ndisc_reconfigure_address;
use crate::networkd_netlabel::{address_add_netlabel, address_del_netlabel};
use crate::networkd_network::KeepConfiguration;
use crate::networkd_queue::{RequestNetlinkHandler, link_requeue_request, remove_request_add};
use crate::networkd_radv::{link_reconfigure_radv_address, link_request_radv_addresses};
use crate::networkd_route_util::{route_scope_from_string, route_scope_to_string};
use crate::networkd_util::{
    duplicate_address_detection_address_family_from_string, network_config_state_to_string,
};
use crate::networkd_util::{sec_to_usec, usec_to_sec};
use crate::prelude::*;

const ADDRESSES_PER_LINK_MAX: usize = 16384;
const STATIC_ADDRESSES_PER_NETWORK_MAX: usize = 8192;

const FLAG_NAMES: [(u32, &str); 12] = [
    (IFA_F_SECONDARY, "secondary"),
    (IFA_F_NODAD, "nodad"),
    (IFA_F_OPTIMISTIC, "optimistic"),
    (IFA_F_DADFAILED, "dadfailed"),
    (IFA_F_HOMEADDRESS, "home-address"),
    (IFA_F_DEPRECATED, "deprecated"),
    (IFA_F_TENTATIVE, "tentative"),
    (IFA_F_PERMANENT, "permanent"),
    (IFA_F_MANAGETEMPADDR, "manage-temporary-address"),
    (IFA_F_NOPREFIXROUTE, "no-prefixroute"),
    (IFA_F_MCAUTOJOIN, "auto-join"),
    (IFA_F_STABLE_PRIVACY, "stable-privacy"),
];

/// From net/ipv4/devinet.c of the kernel.
const IPV6ONLY_FLAGS: u32 = IFA_F_NODAD
    | IFA_F_OPTIMISTIC
    | IFA_F_DADFAILED
    | IFA_F_HOMEADDRESS
    | IFA_F_TENTATIVE
    | IFA_F_MANAGETEMPADDR
    | IFA_F_STABLE_PRIVACY;

const UNMANAGED_FLAGS: u32 = IFA_F_SECONDARY
    | IFA_F_DADFAILED
    | IFA_F_DEPRECATED
    | IFA_F_TENTATIVE
    | IFA_F_PERMANENT
    | IFA_F_STABLE_PRIVACY;

const KNOWN_FLAGS: u32 = IPV6ONLY_FLAGS | UNMANAGED_FLAGS | IFA_F_NOPREFIXROUTE | IFA_F_MCAUTOJOIN;

/// Called when the address is ready.
pub type AddressReadyCallback = fn(&mut Manager, &Rc<Link>, &Rc<Address>) -> Result;
pub type AddressNetlinkHandler =
    fn(&mut Manager, &mut Message, &Rc<Request>, &Rc<Link>, &Rc<Address>) -> Result;

/// Addresses are equal, as members of sets, if they are the same to the kernel. Changing what is in a `Cell` must keep that.
#[derive(Clone)]
pub struct Address {
    /// Only of those that belong to a .network file.
    pub section: Option<ConfigSection>,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,
    /// The DHCP server or router it is from.
    pub provider: Cell<Option<IpAddr>>,

    /// `AF_UNSPEC` while it is not known.
    pub family: i32,
    pub prefixlen: Cell<u8>,
    pub scope: Cell<u8>,
    /// `IFA_F_*`
    pub flags: Cell<u32>,
    /// Of the route to the prefix.
    pub route_metric: Cell<u32>,
    pub label: RefCell<Option<String>>,
    pub netlabel: RefCell<Option<String>>,

    pub set_broadcast: Option<bool>,
    pub broadcast: Cell<Ipv4Addr>,
    /// Of `family`, null if not set.
    pub in_addr: IpAddr,
    /// Of `family`, and never null.
    pub in_addr_peer: Cell<Option<IpAddr>>,

    /// Points in time of CLOCK_BOOTTIME.
    pub lifetime_valid_usec: Cell<Usec>,
    pub lifetime_preferred_usec: Cell<Usec>,

    pub scope_set: bool,
    pub ip_masquerade_done: Cell<bool>,
    pub requested_as_null: Cell<bool>,
    pub used_by_dhcp_server: Cell<bool>,
    /// It is not from DHCPv6, but that asks for it, too. See [`link_check_addresses_ready`].
    pub also_requested_by_dhcp6: Cell<bool>,

    /// Only of static and dynamic IPv4 addresses. For dynamic IPv6 addresses there is `IFA_F_NODAD`.
    pub duplicate_address_detection: AddressFamily,
    pub duplicate_address_detection_set: bool,
    /// Of the address generator.
    pub token: RefCell<Option<Rc<Ipv6Token>>>,
    pub callback: Cell<Option<AddressReadyCallback>>,
    pub nft_set_context: RefCell<NftSetContext>,
}

crate::networkd_util::impl_config_object!(Address);

/// `address_new()`
impl Default for Address {
    fn default() -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(NetworkConfigSource::Foreign),
            state: Cell::default(),
            provider: Cell::new(None),
            family: AF_UNSPEC,
            prefixlen: Cell::new(0),
            scope: Cell::new(RT_SCOPE_UNIVERSE),
            flags: Cell::new(0),
            route_metric: Cell::new(0),
            label: RefCell::new(None),
            netlabel: RefCell::new(None),
            set_broadcast: None,
            broadcast: Cell::new(Ipv4Addr::UNSPECIFIED),
            in_addr: Ipv4Addr::UNSPECIFIED.into(),
            in_addr_peer: Cell::new(None),
            lifetime_valid_usec: Cell::new(USEC_INFINITY),
            lifetime_preferred_usec: Cell::new(USEC_INFINITY),
            scope_set: false,
            ip_masquerade_done: Cell::new(false),
            requested_as_null: Cell::new(false),
            used_by_dhcp_server: Cell::new(false),
            also_requested_by_dhcp6: Cell::new(false),
            duplicate_address_detection: AddressFamily::NO,
            duplicate_address_detection_set: false,
            token: RefCell::new(None),
            callback: Cell::new(None),
            nft_set_context: RefCell::default(),
        }
    }
}

impl Address {
    /// `family` is that of `in_addr`.
    pub fn new(in_addr: IpAddr, prefixlen: u8) -> Self {
        Self {
            family: in_addr_family(in_addr),
            in_addr,
            prefixlen: Cell::new(prefixlen),
            ..Self::default()
        }
    }

    /// `address_new_static()` for a new section.
    pub fn new_static(section: ConfigSection) -> Self {
        Self {
            section: Some(section),
            source: Cell::new(NetworkConfigSource::Static),
            ..Self::default()
        }
    }

    /// `address_ipv4_prefix()`
    fn ipv4_prefix(&self) -> IpAddr {
        in_addr_mask(
            self.in_addr_peer.get().unwrap_or(self.in_addr),
            self.prefixlen.get(),
        )
    }

    /// What [`PartialEq`] looks at, for searching.
    fn key(&self) -> Self {
        Self {
            family: self.family,
            in_addr_peer: self.in_addr_peer.clone(),
            ..Self::new(self.in_addr, self.prefixlen.get())
        }
    }

    fn to_string_with_prefixlen(&self) -> String {
        in_addr_prefix_to_string(self.in_addr, self.prefixlen.get().into())
    }
}

/// `address_compare_func()`
impl PartialEq for Address {
    fn eq(&self, other: &Self) -> bool {
        if self.family != other.family || self.in_addr != other.in_addr {
            return false;
        }
        match self.in_addr {
            // Like find_matching_ifa() of the kernel.
            IpAddr::V4(_) => {
                self.prefixlen == other.prefixlen && self.ipv4_prefix() == other.ipv4_prefix()
            }
            // Like ipv6_get_ifaddr(), but null addresses of different prefix lengths are different settings.
            IpAddr::V6(a) => !a.is_unspecified() || self.prefixlen == other.prefixlen,
        }
    }
}

impl Eq for Address {}

/// `address_hash_func()`
impl Hash for Address {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.family.hash(state);
        self.in_addr.hash(state);
        match self.in_addr {
            IpAddr::V4(_) => {
                self.prefixlen.get().hash(state);
                self.ipv4_prefix().hash(state);
            }
            IpAddr::V6(a) if a.is_unspecified() => self.prefixlen.get().hash(state),
            IpAddr::V6(_) => {}
        }
    }
}

/// `address_flags_to_string_alloc()`, which has NULL instead of an empty string.
pub fn address_flags_to_string(flags: u32, family: i32) -> String {
    let name = |(flag, name)| {
        if family == AF_INET6 && flag == IFA_F_SECONDARY {
            "temporary"
        } else {
            name
        }
    };
    let names: Vec<&str> = FLAG_NAMES
        .into_iter()
        .filter(|(flag, _)| flags & flag != 0)
        .map(name)
        .collect();
    names.join(",")
}

fn address_state_from_scope(scope: u8) -> LinkAddressState {
    match scope {
        // Accessible from everywhere.
        0..RT_SCOPE_SITE => LinkAddressState::Routable,
        // Only link or site local addresses.
        RT_SCOPE_SITE..RT_SCOPE_HOST => LinkAddressState::Degraded,
        RT_SCOPE_HOST.. => LinkAddressState::Off,
    }
}

/// Of IPv4, IPv6, and both together.
pub fn link_get_address_states(
    link: &Link,
) -> (LinkAddressState, LinkAddressState, LinkAddressState) {
    let (mut ipv4_scope, mut ipv6_scope) = (RT_SCOPE_NOWHERE, RT_SCOPE_NOWHERE);
    for address in link.addresses() {
        if !address_is_ready(link, &address) {
            continue;
        }
        let scope = if address.family == AF_INET {
            &mut ipv4_scope
        } else {
            &mut ipv6_scope
        };
        *scope = address.scope.get().min(*scope);
    }
    (
        address_state_from_scope(ipv4_scope),
        address_state_from_scope(ipv6_scope),
        address_state_from_scope(ipv4_scope.min(ipv6_scope)),
    )
}

fn address_lifetime_is_valid(a: &Address) -> bool {
    let valid = a.lifetime_valid_usec.get();
    valid == USEC_INFINITY || valid > now(libc::CLOCK_BOOTTIME)
}

/// The address has to be one of those of the link.
pub fn address_is_ready(link: &Link, a: &Address) -> bool {
    ipv4acd_bound(link, a)
        && a.flags.get() & IFA_F_TENTATIVE == 0
        && !a.state.get().contains(NetworkConfigState::REMOVING)
        && a.state.get().contains(NetworkConfigState::CONFIGURED)
        && address_lifetime_is_valid(a)
}

/// Whether all addresses from this source are ready, false if there are none.
pub fn link_check_addresses_ready(link: &Link, source: NetworkConfigSource) -> bool {
    let check = |wanted: &dyn Fn(&Address) -> bool| {
        let mut has = false;
        for a in link.addresses() {
            if !wanted(&a) || a.is_marked() || !a.exists() {
                continue;
            }
            if !address_is_ready(link, &a) {
                return Err(());
            }
            has = true;
        }
        Ok(has)
    };

    match check(&|a| a.source.get() == source) {
        // If all addresses that DHCPv6 asks for are there already from other sources, it is done with those. Otherwise, if
        // these are static or foreign and there is no other protocol, the link would never become configured.
        Ok(false) if source == NetworkConfigSource::Dhcp6 => check(&|a| {
            a.source.get() != NetworkConfigSource::Dhcp6 && a.also_requested_by_dhcp6.get()
        })
        .unwrap_or(false),
        r => r.unwrap_or(false),
    }
}

pub fn link_mark_addresses(link: &Link, source: NetworkConfigSource) {
    link.addresses()
        .iter()
        .filter(|a| a.source.get() == source)
        .for_each(|a| a.mark());
}

/// Null if there is none. EAGAIN if it depends on an address that is not known yet.
fn address_get_broadcast(a: &Address, link: &Link) -> Result<Ipv4Addr> {
    let IpAddr::V4(in_addr) = a.in_addr else {
        return Ok(Ipv4Addr::UNSPECIFIED);
    };

    // It cannot be used together with a peer. Networks of /31 and /32 do not have one, see RFC 3021.
    if a.in_addr_peer.get().is_some() || a.prefixlen.get() > 30 {
        return Ok(Ipv4Addr::UNSPECIFIED);
    }
    if !a.broadcast.get().is_unspecified() {
        return Ok(a.broadcast.get());
    }
    if !a
        .set_broadcast
        .unwrap_or(link.kind.as_deref() != Some("wireguard"))
    {
        return Ok(Ipv4Addr::UNSPECIFIED);
    }
    if in_addr.is_unspecified() {
        return Err(Errno::EAGAIN);
    }
    Ok(Ipv4Addr::from_bits(
        in_addr.to_bits() | u32::MAX >> a.prefixlen.get(),
    ))
}

fn address_set_broadcast(a: &Address, link: &Link) {
    // The address itself is known by now.
    if let Ok(broadcast) = address_get_broadcast(a, link) {
        a.broadcast.set(broadcast);
    }
}

fn address_get_cinfo(m: &mut Manager, a: &Address) -> IfaCacheinfo {
    let now_usec = m.event_loop().now(libc::CLOCK_BOOTTIME);
    IfaCacheinfo {
        preferred: usec_to_sec(a.lifetime_preferred_usec.get(), now_usec),
        valid: usec_to_sec(a.lifetime_valid_usec.get(), now_usec),
        cstamp: 0,
        tstamp: 0,
    }
}

fn address_set_lifetime(m: &mut Manager, a: &Address, cinfo: &IfaCacheinfo) {
    let now_usec = m.event_loop().now(libc::CLOCK_BOOTTIME);
    a.lifetime_valid_usec
        .set(sec_to_usec(cinfo.valid, now_usec));
    a.lifetime_preferred_usec
        .set(sec_to_usec(cinfo.preferred, now_usec));
}

/// Whether the .network file leaves it to us to choose the address.
fn address_is_static_null(address: &Address) -> bool {
    address.section.is_some() && address.requested_as_null.get()
}

/// Whether the kernel can make the one of the other, without removing it. `existing` is an address of the link.
///
/// For IPv4, family, prefix length, address, scope, label, broadcast, peer and flags cannot be changed, see inet_rtm_newaddr() in
/// net/ipv4/devinet.c. For IPv6 only the first three, see inet6_addr_modify() in net/ipv6/addrconf.c.
pub fn address_can_update(link: &Link, existing: &Address, requesting: &Address) -> bool {
    if existing.family != requesting.family || existing.prefixlen != requesting.prefixlen {
        return false;
    }
    if !address_is_static_null(requesting) && existing.in_addr != requesting.in_addr {
        return false;
    }
    if existing.family != AF_INET {
        return true;
    }

    if existing.scope != requesting.scope {
        return false;
    }
    if (existing.flags.get() ^ requesting.flags.get())
        & KNOWN_FLAGS
        & !IPV6ONLY_FLAGS
        & !UNMANAGED_FLAGS
        != 0
    {
        return false;
    }
    if existing.label != requesting.label || existing.in_addr_peer != requesting.in_addr_peer {
        return false;
    }
    let broadcast = existing.broadcast.get();
    match address_get_broadcast(requesting, link) {
        Ok(b) => broadcast == b,
        // It will be the last one of the network that is chosen.
        Err(_) => {
            let host = u32::MAX
                .checked_shr(existing.prefixlen.get().into())
                .unwrap_or(0);
            broadcast.to_bits() & host == host
        }
    }
}

/// `address_dup()`: a copy for a link, not for a .network file.
pub fn address_dup(src: &Address) -> Address {
    let label = if src.family == AF_INET {
        src.label.clone()
    } else {
        RefCell::new(None)
    };
    Address {
        section: None,
        label,
        ..src.clone()
    }
}

fn address_set_masquerade(m: &Manager, link: &Link, address: &Address, add: bool) -> Result {
    let (Some(nfnl), Some(network)) = (&m.nfnl, link.network()) else {
        return Ok(());
    };
    if !network
        .ip_masquerade
        .contains(AddressFamily::from_af(address.family))
        || address.scope.get() >= RT_SCOPE_LINK
        || address.ip_masquerade_done.get() == add
    {
        return Ok(());
    }
    let prefixlen = address.prefixlen.get();
    fw_nftables_add_masquerade(
        nfnl,
        add,
        in_addr_mask(address.in_addr, prefixlen),
        prefixlen,
    )?;
    address.ip_masquerade_done.set(add);
    Ok(())
}

fn address_modify_nft_set_context(
    nfnl: &Netlink,
    link: &Link,
    address: &Address,
    add: bool,
    context: &NftSetContext,
) {
    for nft_set in context {
        let (nfproto, table, set) = (nft_set.nfproto, &*nft_set.table, &*nft_set.set);
        let r = match nft_set.source {
            NftSetSource::Address => {
                nft_set_element_modify_ip(nfnl, add, nfproto, table, set, address.in_addr)
            }
            NftSetSource::Prefix => {
                let prefixlen = address.prefixlen.get();
                nft_set_element_modify_iprange(
                    nfnl,
                    add,
                    nfproto,
                    table,
                    set,
                    address.in_addr,
                    prefixlen,
                )
            }
            NftSetSource::Ifindex => nft_set_element_modify_any(
                nfnl,
                add,
                nfproto,
                table,
                set,
                &link.ifindex.to_ne_bytes(),
            ),
            // The parser does not accept others here.
            NftSetSource::Cgroup | NftSetSource::User | NftSetSource::Group => continue,
        };
        let family = strna(nfproto_to_string(nfproto));
        let a = address.to_string_with_prefixlen();
        match r {
            Err(e) => {
                let what = if add { "add" } else { "delete" };
                log_warning_errno!(
                    e,
                    "Failed to {what} NFT set entry: family {family}, table {table}, set {set}, IP address {a}, ignoring"
                );
            }
            Ok(()) => {
                let what = if add { "Added" } else { "Deleted" };
                log_debug!(
                    "{what} NFT set entry: family {family}, table {table}, set {set}, IP address {a}"
                );
            }
        }
    }
}

fn address_modify_nft_set(m: &Manager, link: &Link, address: &Address, add: bool) {
    let (Some(nfnl), Some(network)) = (&m.nfnl, link.network()) else {
        return;
    };
    let own = address.nft_set_context.borrow();
    let context = match address.source.get() {
        NetworkConfigSource::Dhcp4 => &network.dhcp_nft_set_context,
        NetworkConfigSource::Dhcp6 => &network.dhcp6_nft_set_context,
        NetworkConfigSource::DhcpPd => &network.dhcp_pd_nft_set_context,
        NetworkConfigSource::NDisc => &network.ndisc_nft_set_context,
        NetworkConfigSource::Static => &*own,
        _ => return,
    };
    address_modify_nft_set_context(nfnl, link, address, add, context);
}

fn address_attach(link: &Link, address: &Rc<Address>) -> Result {
    if link.addresses_set.borrow_mut().insert(Rc::clone(address)) {
        Ok(())
    } else {
        Err(Errno::EEXIST)
    }
}

/// Whether the link remembers this very object, `address->link` in C.
fn address_is_attached(link: &Link, address: &Address) -> bool {
    link.addresses_set
        .borrow()
        .get(address)
        .is_some_and(|a| std::ptr::eq(&**a, address))
}

fn address_update(m: &mut Manager, link: &Rc<Link>, address: &Rc<Address>) -> Result {
    if let IpAddr::V6(a) = address.in_addr
        && address_is_ready(link, address)
        && in6_addr_is_link_local(a)
        && link.ipv6ll_address.get().is_unspecified()
    {
        link.ipv6ll_address.set(a);
        link_ipv6ll_gained(m, link)
            .inspect_err(|_| link.ipv6ll_address.set(Ipv6Addr::UNSPECIFIED))?;
    }

    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return Ok(());
    }

    address_set_masquerade(m, link, address, true)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not enable IP masquerading"))?;
    address_add_netlabel(m, link, address);
    address_modify_nft_set(m, link, address, true);

    if address_is_ready(link, address)
        && let Some(callback) = address.callback.get()
    {
        callback(m, link, address)?;
    }

    link_update_operstate(m, link, true);
    link_check_ready(m, link);
    Ok(())
}

fn address_removed_maybe_kernel_dad(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) || address.family != AF_INET6
        || address.flags.get() & IFA_F_TENTATIVE == 0
    {
        return Ok(());
    }

    log_link_info!(
        link,
        "Address {} with tentative flag is removed, maybe a duplicated address is assigned on another node or link?",
        in_addr_to_string(address.in_addr)
    );

    // The object may be used again below.
    address.state.set(NetworkConfigState::empty());

    match address.source.get() {
        NetworkConfigSource::Static => link_reconfigure_radv_address(m, address, link),
        NetworkConfigSource::DhcpPd => dhcp_pd_reconfigure_address(m, address, link),
        NetworkConfigSource::NDisc => ndisc_reconfigure_address(m, address, link),
        _ => Ok(()),
    }
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure an alternative address"))
}

fn address_drop(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Rc<Address>,
    removed_by_us: bool,
) -> Result {
    if let Err(e) = address_set_masquerade(m, link, address, false) {
        log_link_warning_errno!(link, e, "Failed to disable IP masquerading, ignoring");
    }
    address_modify_nft_set(m, link, address, false);
    address_del_netlabel(m, link, address);

    if let IpAddr::V6(dropped) = address.in_addr
        && dropped == link.ipv6ll_address.get()
    {
        // If there is another one that is ready, use it instead.
        let replacement = link.addresses().iter().find_map(|a| match a.in_addr {
            IpAddr::V6(v6)
                if !Rc::ptr_eq(a, address)
                    && in6_addr_is_link_local(v6)
                    && address_is_ready(link, a) =>
            {
                Some(v6)
            }
            _ => None,
        });
        link.ipv6ll_address
            .set(replacement.unwrap_or(Ipv6Addr::UNSPECIFIED));

        // On failure go on, so that the state of the link remains consistent.
        if let Err(e) = link_ipv6ll_lost(m, link, dropped, replacement.is_some()) {
            log_link_warning_errno!(
                link,
                e,
                "Failed to stop IPv6 services after IPv6LL loss, ignoring"
            );
        }
        if replacement.is_some()
            && let Err(e) = link_ipv6ll_gained(m, link)
        {
            log_link_warning_errno!(
                link,
                e,
                "Failed to restart IPv6 services with alternate IPv6LL address, ignoring"
            );
        }
    }

    ipv4acd_detach(m, link, address);
    let _ = link_dhcp_relay_address_dropped(m, link, address);
    link.addresses_set.borrow_mut().swap_remove(address);

    if !removed_by_us && let Err(e) = address_removed_maybe_kernel_dad(m, link, address) {
        link_enter_failed(m, link);
        return Err(e);
    }

    link_update_operstate(m, link, true);
    link_check_ready(m, link);
    Ok(())
}

fn address_match_null(a: &Address, null_address: &Address) -> bool {
    // Only static addresses can be requested as null, which may be foreign while the interface is reconfigured.
    a.requested_as_null.get()
        && matches!(
            a.source.get(),
            NetworkConfigSource::Foreign | NetworkConfigSource::Static
        )
        && a.family == null_address.family
        && a.prefixlen == null_address.prefixlen
}

/// The request for this address, and the address that is in there.
fn address_get_request(
    m: &Manager,
    link: &Rc<Link>,
    address: &Address,
) -> Option<(Rc<Request>, Rc<Address>)> {
    let with_address = |req: Rc<Request>| match &req.object {
        RequestObject::Address(a) => Some((Rc::clone(&req), Rc::clone(a))),
        _ => None,
    };
    let key = RequestObject::Address(Rc::new(address.key()));
    if let Some(req) = m.request_queue.find(Some(link), RequestType::Address, key) {
        return with_address(req);
    }
    if !address_is_static_null(address) {
        return None;
    }
    m.request_queue
        .iter()
        .filter(|req| req.link().is_some_and(|l| Rc::ptr_eq(l, link)))
        .filter_map(|req| with_address(Rc::clone(req)))
        .find(|(_, a)| address_match_null(a, address))
}

/// The one that the link has.
pub fn address_get(link: &Link, in_: &Address) -> Option<Rc<Address>> {
    let addresses = link.addresses_set.borrow();
    if let Some(a) = addresses.get(in_) {
        return Some(Rc::clone(a));
    }
    if !address_is_static_null(in_) {
        return None;
    }
    addresses
        .iter()
        .find(|a| address_match_null(a, in_))
        .cloned()
}

/// Also one that is only requested so far.
pub fn address_get_harder(m: &Manager, link: &Rc<Link>, in_: &Address) -> Option<Rc<Address>> {
    address_get(link, in_).or_else(|| address_get_request(m, link, in_).map(|(_, a)| a))
}

/// With this peer, for which null stands for no peer, and this prefix length. Any if these are `None` and 0.
pub fn link_get_address_full(
    link: &Link,
    address: IpAddr,
    peer: Option<IpAddr>,
    prefixlen: u8,
) -> Option<Rc<Address>> {
    let peer = peer.map(|p| Some(p).filter(|p| !in_addr_is_null(*p)));
    let matches = |a: &Address| {
        peer.is_none_or(|p| a.in_addr_peer.get() == p)
            && (prefixlen == 0 || a.prefixlen.get() == prefixlen)
    };
    if address.is_ipv6() || (prefixlen != 0 && peer.is_some()) {
        let key = Address {
            in_addr_peer: Cell::new(peer.flatten()),
            ..Address::new(address, prefixlen)
        };
        // The peer and the prefix length of IPv6 addresses are not in the key.
        return address_get(link, &key).filter(|a| address.is_ipv4() || matches(a));
    }
    link.addresses_set
        .borrow()
        .iter()
        .find(|a| a.in_addr == address && matches(a))
        .cloned()
}

pub fn link_get_address(link: &Link, address: IpAddr) -> Option<Rc<Address>> {
    link_get_address_full(link, address, None, 0)
}

pub fn manager_get_address_full(
    m: &Manager,
    address: IpAddr,
    peer: Option<IpAddr>,
    prefixlen: u8,
) -> Option<(Rc<Link>, Rc<Address>)> {
    m.links_by_index
        .values()
        .filter(|link| {
            matches!(
                link.state.get(),
                LinkState::Configuring | LinkState::Configured
            )
        })
        .find_map(|link| {
            Some((
                Rc::clone(link),
                link_get_address_full(link, address, peer, prefixlen)?,
            ))
        })
}

pub fn manager_get_address(m: &Manager, address: IpAddr) -> Option<(Rc<Link>, Rc<Address>)> {
    manager_get_address_full(m, address, None, 0)
}

/// `for` and a time from now, or `forever`.
pub fn format_lifetime(lifetime_usec: Usec) -> String {
    if lifetime_usec == USEC_INFINITY {
        return "forever".into();
    }
    let left = usec_sub_unsigned(lifetime_usec, now(libc::CLOCK_BOOTTIME));
    format!("for {}", format_timespan(left, USEC_PER_SEC))
}

pub fn log_address_debug(address: &Address, str: &str, link: &Link) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(address.state.get());
    let peer = address
        .in_addr_peer
        .get()
        .map(|p| format!(" peer {}", in_addr_to_string(p)))
        .unwrap_or_default();
    let broadcast = address.broadcast.get();
    let broadcast = if address.family == AF_INET && !broadcast.is_unspecified() {
        format!(" broadcast {broadcast}")
    } else {
        String::new()
    };
    let flags = address_flags_to_string(address.flags.get(), address.family);
    let scope = route_scope_to_string(address.scope.get());
    let label = if address.family == AF_INET {
        format!(", label: {}", strna(address.label.borrow().as_deref()))
    } else {
        String::new()
    };
    log_link_debug!(
        link,
        "{str} {} address ({}): {}{peer}/{}{broadcast} (valid {}, preferred {}), flags: {}, scope: {scope}{label}",
        address.source.get(),
        empty_to_na(Some(&state)),
        in_addr_to_string(address.in_addr),
        address.prefixlen.get(),
        format_lifetime(address.lifetime_valid_usec.get()),
        format_lifetime(address.lifetime_preferred_usec.get()),
        empty_to_na(Some(&flags)),
    );
}

fn address_forget(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Address,
    removed_by_us: bool,
    msg: &str,
) {
    if let Some((_, requested)) = address_get_request(m, link, address) {
        requested.enter_removed();
    }
    let Some(address) = address_get(link, address) else {
        return;
    };
    address.enter_removed();
    log_address_debug(&address, msg, link);
    let _ = address_drop(m, link, &address, removed_by_us);
}

fn address_set_netlink_message(address: &Address, message: &mut Message) -> Result {
    message.addr_set_prefixlen(address.prefixlen.get())?;
    // For removing only IFA_F_MANAGETEMPADDR is relevant: without it, the temporary addresses that the kernel made of this one
    // are not removed.
    let flags = address.flags.get() & !IFA_F_TENTATIVE;
    if flags != 0 {
        message.append_u32(IFA_FLAGS, flags)?;
    }
    message.append_in_addr(IFA_LOCAL, address.in_addr)
}

fn address_remove_handler(
    m: &mut Manager,
    message: &Message,
    link: &Rc<Link>,
    address: &Address,
) -> Result {
    if link.state.get() == LinkState::Linger {
        return Ok(());
    }
    if let Err(e) = message.errno() {
        let gone = e == Errno::EADDRNOTAVAIL || !address_is_attached(link, address);
        let level = if gone { LOG_DEBUG } else { LOG_WARNING };
        log_link_message_full_errno!(link, message, level, e, "Could not drop address");

        // If it cannot be removed, assume that it is already.
        address_forget(m, link, address, true, "Forgetting");
    }
    Ok(())
}

pub fn address_remove(m: &mut Manager, address: &Rc<Address>, link: &Rc<Link>) -> Result {
    let address = address_get(link, address).unwrap_or_else(|| Rc::clone(address));
    log_address_debug(&address, "Removing", link);

    let rtnl = m.rtnl()?;
    let mut message = Message::new_addr(&rtnl, RTM_DELADDR, link.ifindex, address.family)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not allocate RTM_DELADDR message"))?;
    address_set_netlink_message(&address, &mut message)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not set netlink attributes"))?;

    let (l, a) = (Rc::clone(link), Rc::clone(&address));
    remove_request_add(m, Some(link), &rtnl, message, move |m, message| {
        address_remove_handler(m, message, &l, &a)
    });

    address.enter_removing();
    // It depends on the states of the addresses.
    link_update_operstate(m, link, true);
    Ok(())
}

pub fn address_remove_and_cancel(
    m: &mut Manager,
    address: &Rc<Address>,
    link: &Rc<Link>,
) -> Result {
    let address = address_get(link, address).unwrap_or_else(|| Rc::clone(address));

    // If the kernel was asked but has not replied yet, the address is to be removed explicitly.
    let mut waiting = false;
    if let Some((req, _)) = address_get_request(m, link, &address) {
        waiting = req.waiting_reply();
        request_detach(m, &req);
        address.cancel_requesting();
    }
    if waiting || (address_is_attached(link, &address) && address.exists()) {
        return address_remove(m, &address, link);
    }

    ipv4acd_detach(m, link, &address);
    Ok(())
}

pub fn link_address_is_dynamic(m: &Manager, link: &Link, address: &Address) -> bool {
    if address.lifetime_preferred_usec.get() != USEC_INFINITY {
        return true;
    }
    // There is no way to find out for IPv6 addresses that are valid forever.
    if address.family != AF_INET {
        return false;
    }
    // We assign addresses from DHCP without a lifetime for KeepConfiguration=dynamic, but there are routes for them.
    m.routes.iter().any(|route| {
        route.source.get() == NetworkConfigSource::Foreign
            && route.exists()
            && route.protocol == RTPROT_DHCP
            && route.nexthop.ifindex == link.ifindex
            && route.family == address.family
            && route.prefsrc == address.in_addr
    })
}

pub fn link_drop_ipv6ll_addresses(m: &mut Manager, link: &Rc<Link>) -> Result {
    if link_ipv6ll_enabled_harder(link) {
        return Ok(());
    }

    // It may be tentative, and we do not know it then. So ask the kernel for all IPv6 addresses.
    let rtnl = m.rtnl()?;
    let mut req = Message::new_addr(&rtnl, RTM_GETADDR, link.ifindex, AF_INET6)?;
    req.set_request_dump(true)?;

    for message in rtnl.call_dump(&mut req, 0)? {
        match message.addr_get_ifindex() {
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "rtnl: received address message without valid ifindex, ignoring"
                );
                continue;
            }
            Ok(ifindex) if ifindex != link.ifindex => continue,
            Ok(_) => {}
        }
        let flags = match message.read_u32(IFA_FLAGS) {
            Ok(flags) => flags,
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "rtnl: Failed to read IFA_FLAGS attribute, ignoring"
                );
                continue;
            }
        };
        let prefixlen = match message.addr_get_prefixlen() {
            Ok(prefixlen) => prefixlen,
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "rtnl: received address message without prefixlen, ignoring"
                );
                continue;
            }
        };
        // It has a peer.
        if message.read_in_addr(IFA_LOCAL, AF_INET6).is_ok() {
            continue;
        }
        let address = match message.read_in_addr(IFA_ADDRESS, AF_INET6) {
            Ok(address) => address,
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "rtnl: received address message without valid address, ignoring"
                );
                continue;
            }
        };
        if in_addr_is_link_local(address) {
            let a = Address {
                flags: Cell::new(flags),
                ..Address::new(address, prefixlen)
            };
            address_remove(m, &Rc::new(a), link)?;
        }
    }
    Ok(())
}

/// Removes those that `wanted` is true for, and returns the first error.
fn link_remove_addresses(
    m: &mut Manager,
    link: &Rc<Link>,
    wanted: impl Fn(&Address) -> bool,
) -> Result {
    let mut r = Ok(());
    // Backwards: when the first address of an IPv4 network goes, the kernel moves all others to a new one, and announces every
    // route that this changes. With hundreds of addresses, first to last, that takes it and us many seconds.
    for address in link.addresses().iter().rev() {
        if wanted(address) {
            r = r.and(address_remove(m, address, link));
        }
    }
    r
}

pub fn link_drop_unmanaged_addresses(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let keep = network.keep_configuration;

    for address in link.addresses() {
        // These belong to the kernel, or are dropped by link_drop_ipv6ll_addresses().
        if address.family == AF_INET6 && in_addr_is_link_local(address.in_addr) {
            continue;
        }
        if link.flags.get() & IFF_LOOPBACK != 0 && in_addr_is_localhost_one(address.in_addr) {
            continue;
        }
        if !address.exists() {
            continue;
        }
        match address.source.get() {
            NetworkConfigSource::Foreign => {
                if keep == KeepConfiguration::YES {
                    continue;
                }
                let dynamic = keep == KeepConfiguration::DYNAMIC;
                if (dynamic || keep == KeepConfiguration::STATIC)
                    && link_address_is_dynamic(m, link, &address) == dynamic
                {
                    continue;
                }
            }
            NetworkConfigSource::Static => {}
            // Up to those that configured them.
            _ => continue,
        }
        address.mark();
    }

    for address in network.addresses_by_section.values() {
        if let Some(existing) = address_get(link, address)
            && address_can_update(link, &existing, address)
        {
            existing.unmark();
        }
    }

    link_remove_addresses(m, link, |a| a.is_marked())
}

/// Dynamic addresses are removed when the lease expires, the DHCP client is stopped and the like.
pub fn link_drop_static_addresses(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_remove_addresses(m, link, |a| {
        a.source.get() == NetworkConfigSource::Static && a.exists()
    })
}

/// Returns false if the link entered the failed state.
pub fn address_configure_handler_internal(
    m: &mut Manager,
    message: &mut Message,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result<bool> {
    match message.errno() {
        Ok(()) | Err(Errno::EEXIST) => Ok(true),
        Err(e) => {
            let (source, a) = (address.source.get(), in_addr_to_string(address.in_addr));
            log_link_message_warning_errno!(link, message, e, "Failed to set {source} address {a}");
            link_enter_failed(m, link);
            Ok(false)
        }
    }
}

fn address_configure(
    m: &mut Manager,
    address: &Address,
    c: &IfaCacheinfo,
    link: &Rc<Link>,
    req: &Rc<Request>,
) -> Result {
    log_address_debug(address, "Configuring", link);

    let rtnl = m.rtnl()?;
    let mut message = Message::new_addr_update(&rtnl, link.ifindex, address.family)?;
    address_set_netlink_message(address, &mut message)?;
    message.addr_set_scope(address.scope.get())?;

    let broadcast = address.broadcast.get();
    match address.in_addr_peer.get() {
        Some(peer) => message.append_in_addr(IFA_ADDRESS, peer)?,
        None if address.family == AF_INET6 => {
            message.append_in_addr(IFA_ADDRESS, Ipv6Addr::UNSPECIFIED.into())?
        }
        None if !broadcast.is_unspecified() => {
            message.append_in_addr(IFA_BROADCAST, broadcast.into())?
        }
        None => {}
    }
    if address.family == AF_INET
        && let Some(label) = &*address.label.borrow()
    {
        message.append_string(IFA_LABEL, label)?;
    }
    message.append_cache_info(IFA_CACHEINFO, c)?;
    message.append_u32(IFA_RT_PRIORITY, address.route_metric.get())?;

    request_call_netlink_async(&rtnl, &mut message, req)
}

fn address_acquire(m: &mut Manager, link: &Rc<Link>, address: &Address) -> Result<IpAddr> {
    match address_acquire_from_dhcp_server_leases_file(m, link, address) {
        Err(Errno::ENOENT | Errno::ENXIO | Errno::EINVAL) => {}
        r => return r.map(IpAddr::V4),
    }
    let prefixlen = address.prefixlen.get();
    // We take the first address of the network. If it has only one, that is it already.
    Ok(
        match address_pool_acquire(m, address.family, prefixlen)?.ok_or(Errno::EBUSY)? {
            IpAddr::V4(a) if prefixlen < 32 => Ipv4Addr::from_bits(a.to_bits() | 1).into(),
            IpAddr::V6(a) if prefixlen < 128 => Ipv6Addr::from_bits(a.to_bits() | 1).into(),
            a => a,
        },
    )
}

/// If the address is null, chooses one and queues a request for that instead, and returns true.
fn address_requeue_request(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    address: &Address,
) -> Result<bool> {
    if !in_addr_is_null(address.in_addr) {
        return Ok(false);
    }
    let in_addr = address_acquire(m, link, address)?;
    let tmp = Address {
        in_addr,
        ..address_dup(address)
    };
    let (queued, _) = link_requeue_request(m, link, req, RequestObject::Address(Rc::new(tmp)))?;
    if queued { Ok(true) } else { Err(Errno::EEXIST) }
}

fn address_process_request(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    address: &Address,
) -> Result<bool> {
    if !link_is_ready_to_configure(m, link, false)
        || link.addresses_set.borrow().len() >= ADDRESSES_PER_LINK_MAX
    {
        return Ok(false);
    }

    match address_requeue_request(m, req, link, address) {
        Ok(false) => {}
        Err(Errno::EBUSY) => return Ok(false),
        r => return r,
    }

    address_set_broadcast(address, link);

    ipv4acd_configure(m, link, address)?;
    if !ipv4acd_bound(link, address) {
        return Ok(false);
    }

    let c = address_get_cinfo(m, address);
    if c.valid == 0 {
        log_link_debug!(
            link,
            "Refuse to configure {} address {}, as its valid lifetime is zero.",
            address.source.get(),
            address.to_string_with_prefixlen()
        );
        address.cancel_requesting();
        if let Some(existing) = address_get(link, address) {
            existing.cancel_requesting();
        }
        return Ok(true);
    }

    address_configure(m, address, &c, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure address"))?;

    address.enter_configuring();
    if let Some(existing) = address_get(link, address) {
        existing.enter_configuring();
    }
    Ok(true)
}

/// Returns whether something was queued.
pub fn link_request_address(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Address,
    message_counter: Option<&Counter>,
    netlink_handler: Option<AddressNetlinkHandler>,
) -> Result<bool> {
    // It may be outdated, or requested already.
    if address.lifetime_valid_usec.get() == 0 || address_get_request(m, link, address).is_some() {
        return Ok(false);
    }

    let mut tmp = address_dup(address);
    let existing = address_get(link, address);
    if let Some(existing) = &existing {
        if address_is_static_null(address) {
            tmp.in_addr = existing.in_addr;
        }
        // For the message below.
        tmp.state.set(existing.state.get());
    }
    log_address_debug(&tmp, "Requesting", link);

    // Not `tmp`, see address_requeue_request().
    let process = |m: &mut Manager, req: &Rc<Request>, link: &Rc<Link>| match &req.object {
        RequestObject::Address(address) => address_process_request(m, req, link, address),
        _ => Err(Errno::EINVAL),
    };
    let netlink_handler = netlink_handler.map(|handler| -> RequestNetlinkHandler {
        Rc::new(move |m, message, req| match (&req.object, req.link()) {
            (RequestObject::Address(address), Some(link)) => {
                handler(m, message, req, link, address)
            }
            _ => Err(Errno::EINVAL),
        })
    });
    let tmp = Rc::new(tmp);
    let object = RequestObject::Address(Rc::clone(&tmp));
    let (queued, _) = link_queue_request_full(
        m,
        link,
        RequestType::Address,
        object,
        process,
        message_counter,
        netlink_handler,
    )
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to request address"))?;
    if !queued {
        return Ok(false);
    }

    tmp.enter_requesting();
    if let Some(existing) = existing {
        existing.enter_requesting();
    }
    Ok(true)
}

fn static_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _req: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)?
        && link.static_address_messages.get() == 0
    {
        log_link_debug!(link, "Addresses set");
        link.static_addresses_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

pub fn link_request_static_address(
    m: &mut Manager,
    link: &Rc<Link>,
    address: &Address,
) -> Result<bool> {
    link_request_address(
        m,
        link,
        address,
        Some(&link.static_address_messages),
        Some(static_address_handler),
    )
}

pub fn link_request_static_addresses(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    link.static_addresses_configured.set(false);

    for a in network.addresses_by_section.values() {
        link_request_static_address(m, link, a)?;
    }
    link_request_radv_addresses(m, link)?;

    if link.static_address_messages.get() == 0 {
        link.static_addresses_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Setting addresses");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

/// Family, address, peer and prefix length, which is what [`address_get`] needs. `None` if the message is no use.
fn address_from_message(link: &Link, message: &Message) -> Option<Address> {
    let family = match message.addr_get_family() {
        Ok(family @ (AF_INET | AF_INET6)) => family,
        Ok(family) => {
            log_link_debug!(
                link,
                "rtnl: received address message with invalid family '{family}', ignoring."
            );
            return None;
        }
        Err(_) => {
            log_link_warning!(
                link,
                "rtnl: received address message without family, ignoring."
            );
            return None;
        }
    };
    let prefixlen = message
        .addr_get_prefixlen()
        .inspect_err(|e| {
            log_link_warning_errno!(
                link,
                *e,
                "rtnl: received address message without prefixlen, ignoring"
            );
        })
        .ok()?;

    let no_address = |e: Errno| {
        log_link_warning_errno!(
            link,
            e,
            "rtnl: received address message without valid address, ignoring"
        );
    };
    let no_peer = |e: Errno| {
        log_link_warning_errno!(
            link,
            e,
            "rtnl: could not get peer address from address message, ignoring"
        );
    };
    let read = |attr| message.read_in_addr(attr, family);
    let (in_addr, peer) = if family == AF_INET {
        let in_addr = read(IFA_LOCAL).map_err(no_address).ok()?;
        match read(IFA_ADDRESS) {
            Ok(peer) => (in_addr, Some(peer).filter(|p| *p != in_addr)),
            Err(Errno::ENODATA) => (in_addr, None),
            Err(e) => {
                no_peer(e);
                return None;
            }
        }
    } else {
        match read(IFA_LOCAL) {
            Ok(in_addr) => (in_addr, Some(read(IFA_ADDRESS).map_err(no_peer).ok()?)),
            Err(Errno::ENODATA) => (read(IFA_ADDRESS).map_err(no_address).ok()?, None),
            Err(e) => {
                log_link_warning_errno!(
                    link,
                    e,
                    "rtnl: could not get local address from address message, ignoring"
                );
                return None;
            }
        }
    };
    let peer = Cell::new(peer.filter(|p| !in_addr_is_null(*p)));
    Some(Address {
        in_addr_peer: peer,
        ..Address::new(in_addr, prefixlen)
    })
}

/// What can change, or does not matter for finding the address.
fn address_read_message(m: &mut Manager, link: &Link, address: &Address, message: &Message) {
    match message.addr_get_scope() {
        Ok(scope) => address.scope.set(scope),
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: received address message without scope, ignoring"
            );
        }
    }

    if address.family == AF_INET {
        match message.read_string(IFA_LABEL) {
            Ok(label) if *label != *link.ifname() => {
                address.label.replace(Some(label));
            }
            Ok(_) | Err(Errno::ENODATA) => {}
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "rtnl: could not get label from address message, ignoring"
                );
            }
        }
        match message.read_in_addr(IFA_BROADCAST, AF_INET) {
            Ok(IpAddr::V4(broadcast)) => address.broadcast.set(broadcast),
            Ok(_) | Err(Errno::ENODATA) => {}
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "rtnl: could not get broadcast from address message, ignoring"
                );
            }
        }
    }

    match message.read_u32(IFA_FLAGS) {
        Ok(flags) => address.flags.set(flags),
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: failed to read IFA_FLAGS attribute, ignoring"
            );
        }
    }
    match message.read_cache_info(IFA_CACHEINFO) {
        Ok(cinfo) => address_set_lifetime(m, address, &cinfo),
        Err(Errno::ENODATA) => {}
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: failed to read IFA_CACHEINFO attribute, ignoring"
            );
        }
    }
    match message.read_u32(IFA_RT_PRIORITY) {
        Ok(metric) => address.route_metric.set(metric),
        Err(Errno::ENODATA) => {}
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "rtnl: failed to read IFA_RT_PRIORITY attribute, ignoring"
            );
        }
    }
}

pub fn manager_rtnl_process_address(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive address message, ignoring"
            );
        }
        return Ok(false);
    }

    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWADDR | RTM_DELADDR) {
        log_warning!(
            "rtnl: received unexpected message type {message_type} when processing address, ignoring."
        );
        return Ok(false);
    }
    let ifindex = match message.addr_get_ifindex() {
        Ok(ifindex) if ifindex > 0 => ifindex,
        Ok(ifindex) => {
            log_warning!(
                "rtnl: received address message with invalid ifindex {ifindex}, ignoring."
            );
            return Ok(false);
        }
        Err(e) => {
            log_warning_errno!(e, "rtnl: could not get ifindex from message, ignoring");
            return Ok(false);
        }
    };
    let Ok(link) = link_get_by_index(m, ifindex) else {
        // While enumerating we may be out of sync, but will get the address again.
        if !m.enumerating {
            log_warning!(
                "rtnl: received address for link '{ifindex}' we don't know about, ignoring."
            );
        }
        return Ok(false);
    };
    let link = &link;

    let Some(tmp) = address_from_message(link, message) else {
        return Ok(false);
    };
    let known = address_get(link, &tmp);

    if message_type == RTM_DELADDR {
        match known {
            Some(address) => {
                let removed_by_us = address.state.get().contains(NetworkConfigState::REMOVING);
                address_forget(m, link, &address, removed_by_us, "Forgetting removed");
            }
            None => log_address_debug(&tmp, "Kernel removed unknown", link),
        }
        finalize(m, link, tmp.family);
        return Ok(true);
    }

    let tmp = Rc::new(tmp);
    let is_new = known.is_none();
    let address = match known {
        Some(address) => {
            address.prefixlen.set(tmp.prefixlen.get());
            address.in_addr_peer.set(tmp.in_addr_peer.get());
            address
        }
        None => {
            if let Err(e) = address_attach(link, &tmp) {
                let a = tmp.to_string_with_prefixlen();
                log_link_warning_errno!(link, e, "Failed to save received address {a}, ignoring");
                return Ok(false);
            }
            Rc::clone(&tmp)
        }
    };

    // What the kernel does not tell.
    let request = address_get_request(m, link, &tmp);
    if let Some((req, a)) = &request
        && req.waiting_reply()
    {
        address.source.set(a.source.get());
        address.provider.set(a.provider.get());
        address.netlabel.replace(a.netlabel.borrow().clone());
        address
            .nft_set_context
            .replace(a.nft_set_context.borrow().clone());
        address.requested_as_null.set(a.requested_as_null.get());
        address
            .also_requested_by_dhcp6
            .set(a.also_requested_by_dhcp6.get());
        address.callback.set(a.callback.get());
        address.token.replace(a.token.borrow().clone());
    }

    address_read_message(m, link, &address, message);

    address.enter_configured();
    if let Some((_, a)) = &request {
        a.enter_configured();
    }
    log_address_debug(
        &address,
        if is_new {
            "Received new"
        } else {
            "Received updated"
        },
        link,
    );

    if address_update(m, link, &address).is_err() {
        link_enter_failed(m, link);
    }
    finalize(m, link, tmp.family);
    Ok(true)
}

fn finalize(m: &mut Manager, link: &Rc<Link>, family: i32) {
    if family == AF_INET6
        && let Err(e) = dhcp4_update_ipv6_connectivity(m, link)
    {
        log_link_warning_errno!(
            link,
            e,
            "Failed to notify IPv6 connectivity to DHCPv4 client"
        );
        link_enter_failed(m, link);
    }
}

fn config_parse_broadcast(c: &ParseContext<'_>, address: &mut Address) -> Result<bool> {
    // The family is checked by address_section_adjust_broadcast().
    if c.rvalue.is_empty() {
        address.broadcast.set(Ipv4Addr::UNSPECIFIED);
        address.set_broadcast = None;
        return Ok(true);
    }
    if let Ok(b) = parse_boolean(c.rvalue) {
        address.broadcast.set(Ipv4Addr::UNSPECIFIED);
        address.set_broadcast = Some(b);
        return Ok(true);
    }
    let mut broadcast = None;
    if !config_parse_in_addr_non_null(
        &ParseContext {
            ltype: AF_INET,
            ..*c
        },
        &mut broadcast,
    )? {
        return Ok(false);
    }
    if let Some(IpAddr::V4(b)) = broadcast {
        address.broadcast.set(b);
    }
    address.set_broadcast = Some(true);
    Ok(true)
}

fn config_parse_address(
    c: &ParseContext<'_>,
    address: &mut Address,
    is_peer: bool,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        // This goes for Address= and Peer=.
        address.family = AF_UNSPEC;
        address.prefixlen.set(0);
        address.in_addr = Ipv4Addr::UNSPECIFIED.into();
        address.in_addr_peer.set(None);
        return Ok(true);
    }
    let mut prefix = None;
    if !config_parse_in_addr_prefix(
        &ParseContext {
            ltype: true.into(),
            ..*c
        },
        &mut prefix,
    )? {
        return Ok(false);
    }
    let Some(prefix) = prefix else {
        return Ok(false);
    };
    if address.family != AF_UNSPEC && prefix.family() != address.family {
        conf_log!(
            c,
            LOG_WARNING,
            "Address is incompatible, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }

    if address.family == AF_UNSPEC && prefix.address.is_ipv6() {
        address.in_addr = Ipv6Addr::UNSPECIFIED.into();
    }
    address.family = prefix.family();
    address.prefixlen.set(prefix.prefixlen);
    if is_peer {
        address
            .in_addr_peer
            .set(Some(prefix.address).filter(|p| !in_addr_is_null(*p)));
    } else {
        address.in_addr = prefix.address;
    }
    Ok(true)
}

fn config_parse_address_label(c: &ParseContext<'_>, address: &mut Address) -> Result<bool> {
    if !c.rvalue.is_empty() && !address_label_valid(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Interface label is too long or invalid, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *address.label.get_mut() = Some(c.rvalue).filter(|s| !s.is_empty()).map(Into::into);
    Ok(true)
}

fn config_parse_address_lifetime(c: &ParseContext<'_>, address: &mut Address) -> Result<bool> {
    let usec = match c.rvalue {
        "" | "forever" | "infinity" => USEC_INFINITY,
        "0" => 0,
        rvalue => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid PreferredLifetime= value, ignoring: {rvalue}"
            );
            return Ok(false);
        }
    };
    address.lifetime_preferred_usec.set(usec);
    Ok(true)
}

fn config_parse_address_scope(c: &ParseContext<'_>, address: &mut Address) -> Result<bool> {
    if c.rvalue.is_empty() {
        address.scope.set(RT_SCOPE_UNIVERSE);
        address.scope_set = false;
        return Ok(true);
    }
    let Some(scope) = route_scope_from_string(c.rvalue) else {
        return c.parse_error(Errno::EINVAL);
    };
    address.scope.set(scope);
    address.scope_set = true;
    Ok(true)
}

fn config_parse_address_dad(c: &ParseContext<'_>, address: &mut Address) -> Result<bool> {
    let ParseContext { lvalue, rvalue, .. } = c;
    if rvalue.is_empty() {
        address.duplicate_address_detection_set = false;
        return Ok(true);
    }
    let family = if let Ok(b) = parse_boolean(rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "For historical reasons, {lvalue}={rvalue} means {lvalue}={}. Please use 'both', 'ipv4', 'ipv6' or 'none' \
             instead.",
            if b { "none" } else { "both" }
        );
        if b {
            AddressFamily::NO
        } else {
            AddressFamily::YES
        }
    } else {
        match duplicate_address_detection_address_family_from_string(rvalue) {
            Some(family) => family,
            None => return c.parse_error(Errno::EINVAL),
        }
    };
    address.duplicate_address_detection = family;
    address.duplicate_address_detection_set = true;
    Ok(true)
}

/// The section of an address, or in [Network] the line. If something in it cannot be parsed, all of it is ignored later.
fn config_parse_address_section(
    c: &ParseContext<'_>,
    network: &mut Network,
    line: u32,
    parse: impl FnOnce(&ParseContext<'_>, &mut Address) -> Result<bool>,
) -> Result<bool> {
    let section = ConfigSection::new(c.filename, line);
    let addresses = &mut network.addresses_by_section;
    if addresses.len() >= STATIC_ADDRESSES_PER_NETWORK_MAX && !addresses.contains_key(&section) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            Errno::E2BIG,
            "Failed to allocate new address, ignoring assignment"
        );
        return Ok(false);
    }
    let address = addresses
        .entry(section.clone())
        .or_insert_with(|| Rc::new(Address::new_static(section)));
    let address = Rc::get_mut(address).ok_or(Errno::EBUSY)?;
    let r = parse(c, address);
    address.invalid |= r != Ok(true);
    r
}

fn config_parse_network_address(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    if c.rvalue.is_empty() {
        network.addresses_by_section.clear();
        return Ok(true);
    }
    config_parse_address_section(c, network, c.line, |c, a| config_parse_address(c, a, false))
}

/// For [Address].
fn section(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut Address) -> Result<bool>,
) -> Result<bool> {
    config_parse_address_section(c, network, c.section_line, parse)
}

sd_basic::config_items! {
    pub fn network_items(n: &mut Network) {
        "Network.Address": config_parse_network_address;
        "Address.Address": |c, n| section(c, n, |c, a| config_parse_address(c, a, false));
        "Address.Peer": |c, n| section(c, n, |c, a| config_parse_address(c, a, true));
        "Address.Broadcast": |c, n| section(c, n, config_parse_broadcast);
        "Address.Label": |c, n| section(c, n, config_parse_address_label);
        "Address.PreferredLifetime": |c, n| section(c, n, config_parse_address_lifetime);
        "Address.HomeAddress":
            |c, n| section(c, n, |c, a| config_parse_uint32_flag(c, a.flags.get_mut())), IFA_F_HOMEADDRESS as i32;
        "Address.ManageTemporaryAddress":
            |c, n| section(c, n, |c, a| config_parse_uint32_flag(c, a.flags.get_mut())), IFA_F_MANAGETEMPADDR as i32;
        // Deprecated, and the wrong way round.
        "Address.PrefixRoute":
            |c, n| section(c, n, |c, a| config_parse_uint32_flag(c, a.flags.get_mut())), IFA_F_NOPREFIXROUTE as i32;
        "Address.AddPrefixRoute":
            |c, n| section(c, n, |c, a| config_parse_uint32_invert_flag(c, a.flags.get_mut())),
            IFA_F_NOPREFIXROUTE as i32;
        "Address.AutoJoin":
            |c, n| section(c, n, |c, a| config_parse_uint32_flag(c, a.flags.get_mut())), IFA_F_MCAUTOJOIN as i32;
        "Address.DuplicateAddressDetection": |c, n| section(c, n, config_parse_address_dad);
        "Address.Scope": |c, n| section(c, n, config_parse_address_scope);
        "Address.RouteMetric": |c, n| section(c, n, |c, a| config_parse_uint32(c, a.route_metric.get_mut()));
        "Address.NetLabel":
            |c, n| section(c, n, |c, a| config_parse_string(c, a.netlabel.get_mut())),
            ConfigParseStringFlags::SAFE.bits();
        "Address.NFTSet":
            |c, n| section(c, n, |c, a| config_parse_nft_set(c, a.nft_set_context.get_mut())), NFT_SET_PARSE_NETWORK;
    }
}

fn address_section_adjust_broadcast(address: &Address, section: &ConfigSection) {
    if address.broadcast.get().is_unspecified() {
        return;
    }
    let why = if address.family == AF_INET6 {
        "an IPv6 address"
    } else if address.prefixlen.get() > 30 {
        "an IPv4 address with prefix length larger than 30"
    } else if address.in_addr_peer.get().is_some() {
        "an IPv4 address with peer address"
    } else if in_addr_is_null(address.in_addr) {
        "an IPv4 address with null address"
    } else {
        return;
    };
    conf_log!(
        section,
        LOG_WARNING,
        "Broadcast address is set for {why}. Ignoring Broadcast= setting in the [Address] section."
    );
    address.broadcast.set(Ipv4Addr::UNSPECIFIED);
}

/// Completes the settings, and says whether they can be used.
pub fn address_section_verify(address: &mut Address) -> Result {
    let Some(section) = address.section.clone().filter(|_| !address.invalid) else {
        return Err(Errno::EINVAL);
    };
    let ignore = |why: &str| {
        conf_log!(&section, LOG_WARNING, "{why} Ignoring [Address] section.");
        Err(Errno::EINVAL)
    };

    if address.family == AF_UNSPEC {
        return ignore("Address section without Address= field was configured.");
    }
    if address.family == AF_INET6 && !socket_ipv6_is_supported() {
        return ignore("An IPv6 address was configured, but the kernel does not support IPv6.");
    }

    if in_addr_is_null(address.in_addr) {
        // It will be from the address pool. The prefix of that for IPv6 is 8 bits long, the global ID needs 40 and the subnet ID
        // 16, see RFC 4193.
        let min_prefixlen = if address.family == AF_INET { 8 } else { 64 };
        if address.prefixlen.get() < min_prefixlen {
            return ignore(&format!(
                "Prefix length for {} null address must be equal or larger than {min_prefixlen}.",
                strna(af_to_ipv4_ipv6(address.family))
            ));
        }
        address.requested_as_null.set(true);
    }

    address_section_adjust_broadcast(address, &section);

    if address.family == AF_INET6 && address.label.take().is_some() {
        conf_log!(
            &section,
            LOG_WARNING,
            "Address label is set for IPv6 address, ignoring Label= setting."
        );
    }

    if !address.scope_set {
        if in_addr_is_localhost(address.in_addr) {
            address.scope.set(RT_SCOPE_HOST);
        } else if in_addr_is_link_local(address.in_addr) {
            address.scope.set(RT_SCOPE_LINK);
        }
    }

    let dad = address.duplicate_address_detection;
    if !address.duplicate_address_detection_set {
        address.duplicate_address_detection = match address.in_addr {
            IpAddr::V6(_) => AddressFamily::IPV6,
            IpAddr::V4(a) if in4_addr_is_link_local(a) => AddressFamily::IPV4,
            IpAddr::V4(_) => AddressFamily::NO,
        };
        address.duplicate_address_detection_set = true;
    } else if dad == AddressFamily::IPV6 && address.family == AF_INET {
        conf_log!(
            &section,
            LOG_WARNING,
            "DuplicateAddressDetection=ipv6 is specified for IPv4 address, ignoring."
        );
    } else if dad == AddressFamily::IPV4 && address.family == AF_INET6 {
        conf_log!(
            &section,
            LOG_WARNING,
            "DuplicateAddressDetection=ipv4 is specified for IPv6 address, ignoring."
        );
    }

    let flags = address.flags.get_mut();
    if address.family == AF_INET6
        && !address
            .duplicate_address_detection
            .contains(AddressFamily::IPV6)
    {
        *flags |= IFA_F_NODAD;
    }
    let mut filtered_flags = *flags & KNOWN_FLAGS & !UNMANAGED_FLAGS;
    if address.family == AF_INET {
        filtered_flags &= !IPV6ONLY_FLAGS;
    }
    if *flags != filtered_flags {
        let unexpected = address_flags_to_string(*flags ^ filtered_flags, address.family);
        return ignore(&format!(
            "unexpected address flags \"{unexpected}\" were configured."
        ));
    }
    Ok(())
}

pub fn network_drop_invalid_addresses(m: &mut Manager, network: &mut Network) -> Result {
    let mut addresses: IndexSet<Rc<Address>> = IndexSet::new();
    let mut dropped = HashSet::new();
    for (section, address) in &mut network.addresses_by_section {
        if Rc::get_mut(address).is_none_or(|a| address_section_verify(a).is_err()) {
            dropped.insert(section.clone());
            continue;
        }
        // What is specified later wins.
        if let Some(dup) = addresses.swap_take(address).and_then(|a| a.section.clone()) {
            log_warning!(
                "{}: Duplicated address {} is specified at line {} and {}, dropping the address setting specified at \
                 line {}.",
                dup.filename,
                address.to_string_with_prefixlen(),
                section.line,
                dup.line,
                dup.line
            );
            dropped.insert(dup);
        }
        addresses.insert(Rc::clone(address));
    }
    network
        .addresses_by_section
        .retain(|section, _| !dropped.contains(section));

    network_adjust_dhcp_server(m, network, &mut addresses)?;
    network_adjust_dhcp_relay(m, network);
    Ok(())
}

#[cfg(test)]
#[path = "tests/networkd_address.rs"]
mod tests;
