//! Being an IPv6 router: what we say in Router Advertisements.

use bitflags::bitflags;
use libsystemd_network::idn_util::dns_name_apply_idna;
use libsystemd_network::ndisc_option::{NDiscPrefix, NDiscPrefix64, NDiscRoute};
use libsystemd_network::sd_ndisc_protocol::{
    ND_OPT_PI_FLAG_AUTO, ND_OPT_PI_FLAG_ONLINK, SD_NDISC_PREFERENCE_HIGH, SD_NDISC_PREFERENCE_LOW,
    SD_NDISC_PREFERENCE_MEDIUM,
};
use libsystemd_network::sd_ndisc_router::ndisc_router_preference_to_string;
use libsystemd_network::sd_radv::{
    RADV_DEFAULT_PREFERRED_LIFETIME_USEC, RADV_DEFAULT_ROUTER_LIFETIME_USEC,
    RADV_DEFAULT_VALID_LIFETIME_USEC, RADV_HOME_AGENT_MAX_LIFETIME_USEC,
    RADV_MAX_ROUTER_LIFETIME_USEC, RADV_MAX_UINT32_MSEC_USEC, RADV_MIN_ROUTER_LIFETIME_USEC,
    RADV_PREF64_DEFAULT_LIFETIME_USEC,
};
use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{
    config_parse_bool, config_parse_sec, config_parse_uint8, config_parse_uint16,
};
use sd_basic::ether_addr_util::ether_addr_is_null;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::{
    in_addr_from_string, in_addr_is_link_local, in_addr_is_localhost, in_addr_is_null,
    in_addr_mask, in_addr_prefix_from_string, in_addr_prefix_to_string,
};
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::string_util::strna;
use sd_basic::time::{format_timespan, parse_sec, timestamp_is_set};

use crate::forward::*;
use crate::networkd_address::{Address, address_dup, link_request_static_address};
use crate::networkd_address_generation::{
    Ipv6Token, config_parse_address_generation_type, radv_generate_addresses, regenerate_address,
};
use crate::networkd_dhcp_common::{UPLINK_INDEX_AUTO, config_parse_uplink};
use crate::networkd_dhcp_prefix_delegation::{
    dhcp_pd_find_uplink, dhcp_request_prefix_delegation, link_dhcp_pd_is_enabled,
};
use crate::networkd_dns::for_each_word;
use crate::networkd_ipv6ll::{link_ipv6ll_enabled_harder, network_has_static_ipv6ll_address};
use crate::networkd_link::{
    link_get_by_index, link_get_by_name, link_has_carrier, link_is_ready_to_configure,
    link_multicast_enabled, link_set_state,
};
use crate::networkd_route_util::manager_find_uplink;
use crate::prelude::*;

bitflags! {
    /// Which prefixes are announced. After [`network_adjust_radv`] only matters whether it is empty.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RadvPrefixDelegation: u32 {
        const STATIC = 1 << 0;
        const DHCP6 = 1 << 1;
        const BOTH = Self::STATIC.bits() | Self::DHCP6.bits();
    }
}

/// [IPv6Prefix]
#[derive(Clone)]
pub struct Prefix {
    /// A setting could not be parsed.
    pub invalid: bool,
    pub prefix: NDiscPrefix,
    pub assign: bool,
    pub route_metric: u32,
    pub tokens: IndexSet<Rc<Ipv6Token>>,
}

impl Default for Prefix {
    fn default() -> Self {
        Self {
            invalid: false,
            prefix: NDiscPrefix {
                flags: ND_OPT_PI_FLAG_ONLINK | ND_OPT_PI_FLAG_AUTO,
                prefixlen: 0,
                address: Ipv6Addr::UNSPECIFIED,
                valid_lifetime: RADV_DEFAULT_VALID_LIFETIME_USEC,
                preferred_lifetime: RADV_DEFAULT_PREFERRED_LIFETIME_USEC,
                valid_until: USEC_INFINITY,
                preferred_until: USEC_INFINITY,
            },
            assign: false,
            route_metric: 0,
            tokens: IndexSet::new(),
        }
    }
}

/// [IPv6RoutePrefix]
#[derive(Clone)]
pub struct RoutePrefix {
    /// A setting could not be parsed.
    pub invalid: bool,
    pub route: NDiscRoute,
}

impl Default for RoutePrefix {
    fn default() -> Self {
        Self {
            invalid: false,
            route: NDiscRoute {
                preference: SD_NDISC_PREFERENCE_MEDIUM,
                prefixlen: 0,
                address: Ipv6Addr::UNSPECIFIED,
                lifetime: RADV_DEFAULT_VALID_LIFETIME_USEC,
                valid_until: USEC_INFINITY,
            },
        }
    }
}

/// [IPv6PREF64Prefix]
#[derive(Clone)]
pub struct Prefix64 {
    /// A setting could not be parsed.
    pub invalid: bool,
    pub prefix64: NDiscPrefix64,
}

impl Default for Prefix64 {
    fn default() -> Self {
        Self {
            invalid: false,
            prefix64: NDiscPrefix64 {
                prefixlen: 0,
                prefix: Ipv6Addr::UNSPECIFIED,
                lifetime: RADV_PREF64_DEFAULT_LIFETIME_USEC,
                valid_until: USEC_INFINITY,
            },
        }
    }
}

pub fn link_radv_enabled(link: &Link) -> bool {
    link_multicast_enabled(link)
        && link_ipv6ll_enabled_harder(link)
        && link
            .network()
            .is_some_and(|n| !n.router_prefix_delegation.is_empty())
}

pub fn link_request_radv_addresses(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(network) = link.network().filter(|_| link_radv_enabled(link)) else {
        return Ok(());
    };

    // Longer prefixes have no room for the tokens.
    for p in network
        .prefixes_by_section
        .values()
        .filter(|p| p.assign && p.prefix.prefixlen <= 64)
    {
        for (a, token) in
            radv_generate_addresses(link, &p.tokens, p.prefix.address, p.prefix.prefixlen)?
        {
            let address = Address {
                source: Cell::new(NetworkConfigSource::Static),
                route_metric: Cell::new(p.route_metric),
                token: RefCell::new(Some(token)),
                ..Address::new(a.into(), p.prefix.prefixlen)
            };
            link_request_static_address(m, link, &address)?;
        }
    }
    Ok(())
}

/// Tries another address if there is one, after somebody else has turned out to use this one.
pub fn link_reconfigure_radv_address(
    m: &mut Manager,
    address: &Rc<Address>,
    link: &Rc<Link>,
) -> Result {
    let mut address = address_dup(address);
    if !regenerate_address(&mut address, link)? {
        return Ok(());
    }
    link_request_static_address(m, link, &address)?;
    if link.static_address_messages.get() != 0 {
        link.static_addresses_configured.set(false);
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

/// Only those that others can use, too.
fn network_get_ipv6_dns(network: &Network) -> Vec<Ipv6Addr> {
    let usable = |a: IpAddr| match a {
        IpAddr::V6(v6)
            if !in_addr_is_null(a) && !in_addr_is_link_local(a) && !in_addr_is_localhost(a) =>
        {
            Some(v6)
        }
        _ => None,
    };
    network
        .dns_settings
        .dns
        .iter()
        .filter_map(|dns| usable(dns.address))
        .collect()
}

/// The servers of the link, or else of the uplink, unless there are some only for this.
fn radv_get_dns(link: &Link, network: &Network, uplink: Option<&Link>) -> Vec<Ipv6Addr> {
    if !network.router_dns.is_empty() {
        // The null address stands for our own.
        let ipv6ll = link.ipv6ll_address.get();
        let addresses = network
            .router_dns
            .iter()
            .map(|a| if a.is_unspecified() { ipv6ll } else { *a });
        return addresses.filter(|a| !a.is_unspecified()).collect();
    }
    let dns = network_get_ipv6_dns(network);
    match uplink.and_then(Link::network) {
        Some(uplink) if dns.is_empty() => network_get_ipv6_dns(&uplink),
        _ => dns,
    }
}

/// See [`radv_get_dns`].
fn radv_get_domains(network: &Network, uplink: Option<&Link>) -> Vec<String> {
    let search_domains = |n: &Network| {
        n.dns_settings
            .search_domains
            .iter()
            .map(|d| d.to_string())
            .collect()
    };
    let domains: Vec<String> = if network.router_search_domains.is_empty() {
        search_domains(network)
    } else {
        network.router_search_domains.iter().cloned().collect()
    };
    match uplink.and_then(Link::network) {
        Some(uplink) if domains.is_empty() => search_domains(&uplink),
        _ => domains,
    }
}

/// Whose DNS servers and domains we pass on. `None` if none is wanted, or none was found automatically.
fn radv_find_uplink(m: &Manager, link: &Rc<Link>, network: &Network) -> Result<Option<Rc<Link>>> {
    if let Some(name) = &network.router_uplink_name {
        return link_get_by_name(m, name).map(Some);
    }
    match network.router_uplink_index {
        UPLINK_INDEX_AUTO if link_dhcp_pd_is_enabled(link) => {
            Ok(dhcp_pd_find_uplink(m, link).map(|(_, uplink)| uplink))
        }
        UPLINK_INDEX_AUTO => Ok(manager_find_uplink(m, AF_INET6, Some(link)).ok()),
        index if index > 0 => link_get_by_index(m, index).map(Some),
        _ => Ok(None),
    }
}

/// The first of the conflicting prefixes wins.
fn ignore_existing(r: Result) -> Result {
    if r == Err(Errno::EEXIST) { Ok(()) } else { r }
}

fn radv_configure(m: &Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    if link.radv.borrow().is_some() {
        return Err(Errno::EBUSY);
    }

    let radv = Radv::new();
    radv.attach_event(0)?;
    if let Some(mac) = link.hw_addr.borrow().ether() {
        radv.set_mac(Some(mac))?;
    }
    radv.set_ifindex(link.ifindex)?;
    radv.set_managed_information(network.router_managed);
    radv.set_other_information(network.router_other_information);
    radv.set_router_lifetime(network.router_lifetime_usec)?;
    radv.set_hop_limit(network.router_hop_limit);
    radv.set_preference(network.router_preference)?;
    radv.set_reachable_time(network.router_reachable_usec);
    radv.set_retransmit(network.router_retransmit_usec);

    for p in network.prefixes_by_section.values() {
        ignore_existing(radv.add_prefix(p.prefix))?;
    }
    for q in network.route_prefixes_by_section.values() {
        ignore_existing(radv.add_route(q.route))?;
    }
    for n in network.pref64_prefixes_by_section.values() {
        ignore_existing(radv.add_prefix64(n.prefix64))?;
    }

    let uplink = radv_find_uplink(m, link, &network).unwrap_or(None);
    let dns = radv_get_dns(link, &network, uplink.as_deref());
    if network.router_emit_dns && !dns.is_empty() {
        radv.add_rdnss(
            &dns,
            network.router_dns_lifetime_usec,
            /* valid_until= */ USEC_INFINITY,
        )
        .map_err(|e| log_link_debug_errno!(link, e, "Could not set RA DNS"))?;
    }
    let domains = radv_get_domains(&network, uplink.as_deref());
    if network.router_emit_domains && !domains.is_empty() {
        radv.add_dnssl(
            &domains,
            network.router_dns_lifetime_usec,
            /* valid_until= */ USEC_INFINITY,
        )
        .map_err(|e| log_link_debug_errno!(link, e, "Could not set RA Domains"))?;
    }

    if network.router_home_agent_information {
        let (preference, lifetime) = (
            network.router_home_agent_preference,
            network.home_agent_lifetime_usec,
        );
        radv.set_home_agent(preference, lifetime, /* valid_until= */ USEC_INFINITY)?;
    }
    link.radv.replace(Some(radv));
    Ok(())
}

pub fn radv_update_mac(_: &mut Manager, link: &Rc<Link>) -> Result {
    match (&*link.radv.borrow(), link.hw_addr.borrow().ether()) {
        (Some(radv), Some(mac)) => radv.set_mac(Some(mac)),
        _ => Ok(()),
    }
}

fn radv_is_ready_to_configure(m: &Manager, link: &Rc<Link>) -> bool {
    let Some(network) = link.network() else {
        return false;
    };
    if !link_is_ready_to_configure(m, link, /* allow_unmanaged= */ false)
        || link.ipv6ll_address.get().is_unspecified()
        || link
            .hw_addr
            .borrow()
            .ether()
            .is_none_or(|mac| ether_addr_is_null(&mac))
    {
        return false;
    }

    let needs_dns = network.router_emit_dns
        && network.router_dns.is_empty()
        && network_get_ipv6_dns(&network).is_empty();
    let needs_domains = network.router_emit_domains
        && network.router_search_domains.is_empty()
        && network.dns_settings.search_domains.is_empty();
    if !needs_dns && !needs_domains {
        return true;
    }
    radv_find_uplink(m, link, &network)
        .is_ok_and(|uplink| uplink.is_none_or(|uplink| uplink.network().is_some()))
}

fn radv_process_request(m: &mut Manager, _req: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    if !radv_is_ready_to_configure(m, link) {
        return Ok(false);
    }
    radv_configure(m, link).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to configure IPv6 Router Advertisement engine"
        )
    })?;

    let start = link_has_carrier(link);
    if start {
        radv_start(m, link).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to start IPv6 Router Advertisement engine")
        })?;
    }
    let and_started = if start { " and started" } else { "" };
    log_link_debug!(
        link,
        "IPv6 Router Advertisement engine is configured{and_started}."
    );
    Ok(true)
}

pub fn link_request_radv(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !link_radv_enabled(link) || link.radv.borrow().is_some() {
        return Ok(());
    }
    link_queue_request(m, link, RequestType::Radv, radv_process_request).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to request configuring of the IPv6 Router Advertisement engine"
        )
    })?;
    log_link_debug!(
        link,
        "Requested configuring of the IPv6 Router Advertisement engine."
    );
    Ok(())
}

/// `network` is the previous .network file.
pub fn link_drop_radv_config(
    m: &mut Manager,
    link: &Rc<Link>,
    network: Option<&Rc<Network>>,
) -> Result {
    if link
        .network()
        .as_ref()
        .zip(network)
        .is_some_and(|(a, b)| Rc::ptr_eq(a, b))
    {
        return Ok(());
    }
    // This forgets the prefixes from DHCP-PD as well, and stops even if nothing has changed. So does upstream.
    if let Some(radv) = link.radv.take() {
        radv.stop(m);
        radv.free(m);
    }
    Ok(())
}

pub fn radv_start(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(network) = link.network() else {
        return Ok(());
    };
    let Some(radv) = link.radv.borrow().clone() else {
        return Ok(());
    };
    if !link_has_carrier(link) || link.ipv6ll_address.get().is_unspecified() {
        return Ok(());
    }

    // Also if it is running already, since the address may have been replaced.
    radv.set_link_local_address(Some(link.ipv6ll_address.get()))?;
    if radv.is_running() {
        return Ok(());
    }

    if network.dhcp_pd_announce {
        dhcp_request_prefix_delegation(m, link).map_err(|e| {
            log_link_debug_errno!(link, e, "Failed to request DHCP delegated subnet prefix")
        })?;
    }
    log_link_debug!(link, "Starting IPv6 Router Advertisements");
    radv.start(m)
}

/// The lifetimes are points in time. Announces the prefix at once, if we do so at all.
pub fn radv_add_prefix(
    m: &mut Manager,
    link: &Rc<Link>,
    prefix: Ipv6Addr,
    prefix_len: u8,
    lifetime_preferred_usec: Usec,
    lifetime_valid_usec: Usec,
) -> Result {
    let Some(radv) = link.radv.borrow().clone() else {
        return Ok(());
    };
    let r = radv.add_prefix(NDiscPrefix {
        address: prefix,
        prefixlen: prefix_len,
        valid_until: lifetime_valid_usec,
        preferred_until: lifetime_preferred_usec,
        ..Prefix::default().prefix
    });
    match r {
        Err(Errno::EEXIST) => return Ok(()),
        r => r?,
    }
    if radv.is_running() {
        radv.send(m)
    } else {
        Ok(())
    }
}

/// Whether the section can be used.
fn prefix_section_verify(section: &ConfigSection, p: &mut Prefix) -> bool {
    let ConfigSection { filename, line } = section;
    let prefixlen = p.prefix.prefixlen;
    if p.invalid {
        return false;
    }
    if p.prefix.address.is_unspecified() {
        log_warning!(
            "{filename}: [IPv6Prefix] section without Prefix= field configured, or specified prefix is the null \
             address. Ignoring [IPv6Prefix] section from line {line}."
        );
        return false;
    }
    if !(3..=128).contains(&prefixlen) {
        log_warning!(
            "{filename}: Invalid prefix length {prefixlen} is specified in [IPv6Prefix] section. Valid range is \
             3…128. Ignoring [IPv6Prefix] section from line {line}."
        );
        return false;
    }
    if prefixlen > 64 {
        let refusing = if p.assign {
            let prefix = in_addr_prefix_to_string(p.prefix.address.into(), prefixlen.into());
            format!(", refusing to assign an address in {prefix}")
        } else {
            String::new()
        };
        log_info!(
            "{filename}:{line}: Unusual prefix length {prefixlen} (> 64) is specified in [IPv6Prefix] section from \
             line {refusing}."
        );
        p.assign = false;
    }
    let (preferred, valid) = (p.prefix.preferred_lifetime, p.prefix.valid_lifetime);
    if preferred > valid {
        log_warning!(
            "{filename}: The preferred lifetime {} is longer than the valid lifetime {}. Ignoring [IPv6Prefix] \
             section from line {line}.",
            format_timespan(preferred, USEC_PER_SEC),
            format_timespan(valid, USEC_PER_SEC)
        );
        return false;
    }
    true
}

pub fn network_adjust_radv(network: &mut Network) {
    // It once was the setting for both.
    network.dhcp_pd.get_or_insert(
        network
            .router_prefix_delegation
            .contains(RadvPrefixDelegation::DHCP6),
    );

    let link_local = network
        .link_local
        .is_some_and(|f| f.contains(AddressFamily::IPV6));
    if !link_local && !network_has_static_ipv6ll_address(network) {
        if !network.router_prefix_delegation.is_empty() {
            log_warning!(
                "{}: IPv6PrefixDelegation= is enabled but IPv6 link-local addressing is disabled. Disabling \
                 IPv6PrefixDelegation=.",
                network.filename
            );
        }
        network.router_prefix_delegation = RadvPrefixDelegation::empty();
    }

    if !network
        .router_prefix_delegation
        .contains(RadvPrefixDelegation::STATIC)
    {
        network.prefixes_by_section.clear();
        network.route_prefixes_by_section.clear();
        network.pref64_prefixes_by_section.clear();
    }
    if network.router_prefix_delegation.is_empty() {
        network.router_dns.clear();
        network.router_search_domains.clear();
        return;
    }

    // RFC 4191 section 2.2 wants it to be medium then, and that is what the library sends.
    if network.router_lifetime_usec == 0 && network.router_preference != SD_NDISC_PREFERENCE_MEDIUM
    {
        log_notice!(
            "{}: RouterPreference={} specified with RouterLifetimeSec=0, ignoring RouterPreference= setting.",
            network.filename,
            strna(ndisc_router_preference_to_string(network.router_preference))
        );
    }

    // The parsers do not let route prefixes be longer than 128.
    network.prefixes_by_section.retain(prefix_section_verify);
    network.route_prefixes_by_section.retain(|_, p| !p.invalid);
    network.pref64_prefixes_by_section.retain(|_, p| !p.invalid);
}

/// Has `parse` change the object of the section that `c` is in. If it returns false, the section is not used.
fn section<T: Default>(
    c: &ParseContext<'_>,
    map: &mut IndexMap<ConfigSection, T>,
    parse: impl FnOnce(&mut T) -> Result<bool>,
    invalid: impl FnOnce(&mut T) -> &mut bool,
) -> Result<bool> {
    let object = map
        .entry(ConfigSection::new(c.filename, c.section_line))
        .or_default();
    let valid = parse(object)?;
    if !valid {
        *invalid(object) = true;
    }
    Ok(valid)
}

fn prefix_section(
    c: &ParseContext<'_>,
    n: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut Prefix) -> Result<bool>,
) -> Result<bool> {
    section(
        c,
        &mut n.prefixes_by_section,
        |p| parse(c, p),
        |p| &mut p.invalid,
    )
}

fn route_prefix_section(
    c: &ParseContext<'_>,
    n: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut NDiscRoute) -> Result<bool>,
) -> Result<bool> {
    section(
        c,
        &mut n.route_prefixes_by_section,
        |p| parse(c, &mut p.route),
        |p| &mut p.invalid,
    )
}

fn pref64_section(
    c: &ParseContext<'_>,
    n: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut NDiscPrefix64) -> Result<bool>,
) -> Result<bool> {
    section(
        c,
        &mut n.pref64_prefixes_by_section,
        |p| parse(c, &mut p.prefix64),
        |p| &mut p.invalid,
    )
}

/// `what` is that which can be invalid or too long, for messages.
fn parse_prefix(c: &ParseContext<'_>, what: &str) -> Option<(Ipv6Addr, u8)> {
    let prefix = in_addr_prefix_from_string(c.rvalue, AF_INET6);
    match prefix.map(|p| (in_addr_mask(p.address, p.prefixlen), p.prefixlen)) {
        Ok((IpAddr::V6(address), prefixlen)) => Some((address, prefixlen)),
        r => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "{what} is invalid, ignoring assignment: {}",
                c.rvalue
            );
            None
        }
    }
}

fn config_parse_prefix(c: &ParseContext<'_>, p: &mut Prefix) -> Result<bool> {
    let Some((address, prefixlen)) = parse_prefix(c, "Prefix") else {
        return Ok(false);
    };
    p.prefix = NDiscPrefix {
        address,
        prefixlen,
        ..p.prefix
    };
    Ok(true)
}

fn config_parse_route_prefix(c: &ParseContext<'_>, route: &mut NDiscRoute) -> Result<bool> {
    let Some((address, prefixlen)) = parse_prefix(c, "Route prefix") else {
        return Ok(false);
    };
    *route = NDiscRoute {
        address,
        prefixlen,
        ..*route
    };
    Ok(true)
}

fn config_parse_pref64_prefix(c: &ParseContext<'_>, prefix64: &mut NDiscPrefix64) -> Result<bool> {
    let Some((prefix, prefixlen)) = parse_prefix(c, "PREF64 prefix") else {
        return Ok(false);
    };
    if !matches!(prefixlen, 96 | 64 | 56 | 48 | 40 | 32) {
        conf_log!(
            c,
            LOG_WARNING,
            "PREF64 prefixlen is invalid, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *prefix64 = NDiscPrefix64 {
        prefix,
        prefixlen,
        ..*prefix64
    };
    Ok(true)
}

/// Complains, and then there is nothing to assign.
fn parsed<T>(c: &ParseContext<'_>, r: Result<T>) -> Option<T> {
    if let Err(e) = r {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse {}=, ignoring assignment: {}",
            c.lvalue,
            c.rvalue
        );
    }
    r.ok()
}

fn config_parse_prefix_flag(c: &ParseContext<'_>, p: &mut Prefix) -> Result<bool> {
    let Some(b) = parsed(c, parse_boolean(c.rvalue)) else {
        return Ok(false);
    };
    let flag = c.ltype as u8;
    p.prefix.flags = if b {
        p.prefix.flags | flag
    } else {
        p.prefix.flags & !flag
    };
    Ok(true)
}

fn config_parse_prefix_assign(c: &ParseContext<'_>, p: &mut Prefix) -> Result<bool> {
    let b = parsed(c, parse_boolean(c.rvalue));
    p.assign = b.unwrap_or(p.assign);
    Ok(b.is_some())
}

fn config_parse_prefix_metric(c: &ParseContext<'_>, p: &mut Prefix) -> Result<bool> {
    let metric = parsed(c, safe_atou(c.rvalue));
    p.route_metric = metric.unwrap_or(p.route_metric);
    Ok(metric.is_some())
}

fn config_parse_prefix_token(c: &ParseContext<'_>, p: &mut Prefix) -> Result<bool> {
    // The section is good without the token, too.
    config_parse_address_generation_type(c, &mut p.tokens).map(|_| true)
}

/// See [`parse_prefix`] for `what`.
fn config_parse_lifetime(c: &ParseContext<'_>, lifetime: &mut Usec, what: &str) -> Result<bool> {
    match parse_sec(c.rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "{what} is invalid, ignoring assignment: {}",
                c.rvalue
            );
        }
        Ok(usec) if usec != USEC_INFINITY && usec.div_ceil(USEC_PER_SEC) >= u32::MAX.into() => {
            conf_log!(
                c,
                LOG_WARNING,
                "Lifetime is too long, ignoring assignment: {}",
                c.rvalue
            );
        }
        Ok(usec) => {
            *lifetime = usec;
            return Ok(true);
        }
    }
    Ok(false)
}

fn config_parse_pref64_prefix_lifetime(
    c: &ParseContext<'_>,
    prefix64: &mut NDiscPrefix64,
) -> Result<bool> {
    match parse_sec(c.rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "PREF64 lifetime is invalid, ignoring assignment: {}",
                c.rvalue
            );
        }
        // There are 13 bits for multiples of 8 seconds.
        Ok(usec) if usec.div_ceil(8 * USEC_PER_SEC) >= 1 << 13 => {
            conf_log!(
                c,
                LOG_WARNING,
                "PREF64 lifetime is too long, ignoring assignment: {}",
                c.rvalue
            );
        }
        Ok(usec) => {
            prefix64.lifetime = usec;
            return Ok(true);
        }
    }
    Ok(false)
}

/// The null address stands for our own link-local address, see [`radv_get_dns`].
fn config_parse_radv_dns(c: &ParseContext<'_>, dns: &mut Vec<Ipv6Addr>) -> Result<bool> {
    if c.rvalue.is_empty() {
        dns.clear();
        return Ok(false);
    }
    for_each_word(c, "Failed to extract word", |w| {
        match in_addr_from_string(AF_INET6, w) {
            _ if w == "_link_local" => dns.push(Ipv6Addr::UNSPECIFIED),
            Ok(a) if in_addr_is_null(a) => {
                conf_log!(c, LOG_WARNING, "DNS server address is null, ignoring: {w}")
            }
            Ok(IpAddr::V6(a)) => dns.push(a),
            r => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    r,
                    "Failed to parse DNS server address, ignoring: {w}"
                );
            }
        }
    })
}

fn config_parse_radv_search_domains(
    c: &ParseContext<'_>,
    domains: &mut IndexSet<String>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        domains.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let w = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(w)) => w,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to extract word, ignoring: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        match dns_name_apply_idna(&w) {
            Ok(idna) => {
                // Ends the whole file, as in C: that takes the error of its set about a domain it already has for a lack of memory.
                if !domains.insert(idna.unwrap_or(w)) {
                    return Err(sd_basic::log_oom!());
                }
            }
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to apply IDNA to domain name '{w}', ignoring"
                );
            }
        }
    }
}

fn radv_prefix_delegation_from_string(s: &str) -> Option<RadvPrefixDelegation> {
    Some(match (s, parse_boolean(s)) {
        (_, Ok(false)) => RadvPrefixDelegation::empty(),
        ("static", _) => RadvPrefixDelegation::STATIC,
        ("dhcpv6", _) => RadvPrefixDelegation::DHCP6,
        (_, Ok(true)) => RadvPrefixDelegation::BOTH,
        _ => return None,
    })
}

pub fn config_parse_router_prefix_delegation(
    c: &ParseContext<'_>,
    ra: &mut RadvPrefixDelegation,
) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    let val = if lvalue == "IPv6SendRA" {
        // Prefixes from DHCP need DHCPPrefixDelegation=.
        let b = parse_boolean(rvalue).ok();
        b.map(|b| {
            if b {
                RadvPrefixDelegation::STATIC
            } else {
                RadvPrefixDelegation::empty()
            }
        })
    } else {
        // For compatibility, IPv6PrefixDelegation=.
        radv_prefix_delegation_from_string(rvalue)
    };
    match val {
        Some(val) => *ra = val,
        None => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Invalid {lvalue}= setting, ignoring assignment: {rvalue}"
            );
        }
    }
    Ok(val.is_some())
}

fn config_parse_router_lifetime(c: &ParseContext<'_>, lifetime: &mut Usec) -> Result<bool> {
    if c.rvalue.is_empty() {
        *lifetime = RADV_DEFAULT_ROUTER_LIFETIME_USEC;
        return Ok(true);
    }
    let usec = match parse_sec(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse router lifetime, ignoring assignment: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let used = if usec == 0 {
        0
    } else {
        usec.clamp(RADV_MIN_ROUTER_LIFETIME_USEC, RADV_MAX_ROUTER_LIFETIME_USEC)
    };
    if used != usec {
        let what = if used > usec { "short" } else { "large" };
        let [given, used] = [usec, used].map(|t| format_timespan(t, USEC_PER_SEC));
        conf_log!(
            c,
            LOG_WARNING,
            "Router lifetime {given} is too {what}, using {used}."
        );
    }
    *lifetime = used;
    Ok(true)
}

/// Empty resets it to 0, which is not specified.
fn config_parse_time(
    c: &ParseContext<'_>,
    data: &mut Usec,
    is_valid: impl FnOnce(Usec) -> bool,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = 0;
        return Ok(true);
    }
    let Some(usec) = parsed(c, parse_sec(c.rvalue)) else {
        return Ok(false);
    };
    if !is_valid(usec) {
        let (section, lvalue, rvalue) = (c.section.unwrap_or_default(), c.lvalue, c.rvalue);
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid [{section}] {lvalue}=, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    }
    *data = usec;
    Ok(true)
}

fn config_parse_router_uint32_msec_usec(c: &ParseContext<'_>, data: &mut Usec) -> Result<bool> {
    config_parse_time(c, data, |usec| {
        usec == USEC_INFINITY || usec <= RADV_MAX_UINT32_MSEC_USEC
    })
}

fn config_parse_router_home_agent_lifetime(c: &ParseContext<'_>, data: &mut Usec) -> Result<bool> {
    config_parse_time(c, data, |usec| {
        timestamp_is_set(usec) && usec <= RADV_HOME_AGENT_MAX_LIFETIME_USEC
    })
}

fn config_parse_router_preference(c: &ParseContext<'_>, preference: &mut u8) -> Result<bool> {
    *preference = match c.rvalue {
        "" | "medium" | "normal" | "default" => SD_NDISC_PREFERENCE_MEDIUM,
        "high" => SD_NDISC_PREFERENCE_HIGH,
        "low" => SD_NDISC_PREFERENCE_LOW,
        _ => return c.parse_error_full(None, false),
    };
    Ok(true)
}

sd_basic::config_items! {
    /// [IPv6SendRA], [IPv6Prefix], [IPv6RoutePrefix], [IPv6PREF64Prefix], and the deprecated [IPv6PrefixDelegation]
    pub fn network_items(n: &mut Network) {
        "IPv6SendRA.RouterLifetimeSec": config_parse_router_lifetime => n.router_lifetime_usec;
        "IPv6SendRA.ReachableTimeSec": config_parse_router_uint32_msec_usec => n.router_reachable_usec;
        "IPv6SendRA.RetransmitSec": config_parse_router_uint32_msec_usec => n.router_retransmit_usec;
        "IPv6SendRA.Managed": config_parse_bool => n.router_managed;
        "IPv6SendRA.OtherInformation": config_parse_bool => n.router_other_information;
        "IPv6SendRA.RouterPreference": config_parse_router_preference => n.router_preference;
        "IPv6SendRA.HopLimit": config_parse_uint8 => n.router_hop_limit;
        "IPv6SendRA.EmitDNS": config_parse_bool => n.router_emit_dns;
        "IPv6SendRA.DNS": config_parse_radv_dns => n.router_dns;
        "IPv6SendRA.EmitDomains": config_parse_bool => n.router_emit_domains;
        "IPv6SendRA.Domains": config_parse_radv_search_domains => n.router_search_domains;
        "IPv6SendRA.DNSLifetimeSec": config_parse_sec => n.router_dns_lifetime_usec;
        "IPv6SendRA.UplinkInterface": config_parse_uplink;
        "IPv6SendRA.HomeAgent": config_parse_bool => n.router_home_agent_information;
        "IPv6SendRA.HomeAgentLifetimeSec": config_parse_router_home_agent_lifetime => n.home_agent_lifetime_usec;
        "IPv6SendRA.HomeAgentPreference": config_parse_uint16 => n.router_home_agent_preference;
        "IPv6Prefix.Prefix": |c, n| prefix_section(c, n, config_parse_prefix);
        "IPv6Prefix.OnLink": |c, n| prefix_section(c, n, config_parse_prefix_flag), ND_OPT_PI_FLAG_ONLINK as i32;
        "IPv6Prefix.AddressAutoconfiguration":
            |c, n| prefix_section(c, n, config_parse_prefix_flag), ND_OPT_PI_FLAG_AUTO as i32;
        "IPv6Prefix.ValidLifetimeSec": |c, n| prefix_section(c, n, |c, p| {
            config_parse_lifetime(c, &mut p.prefix.valid_lifetime, "Lifetime")
        });
        "IPv6Prefix.PreferredLifetimeSec": |c, n| prefix_section(c, n, |c, p| {
            config_parse_lifetime(c, &mut p.prefix.preferred_lifetime, "Lifetime")
        });
        "IPv6Prefix.Assign": |c, n| prefix_section(c, n, config_parse_prefix_assign);
        "IPv6Prefix.RouteMetric": |c, n| prefix_section(c, n, config_parse_prefix_metric);
        "IPv6Prefix.Token": |c, n| prefix_section(c, n, config_parse_prefix_token);
        "IPv6RoutePrefix.Route": |c, n| route_prefix_section(c, n, config_parse_route_prefix);
        "IPv6RoutePrefix.LifetimeSec": |c, n| route_prefix_section(c, n, |c, r| {
            config_parse_lifetime(c, &mut r.lifetime, "Route lifetime")
        });
        "IPv6RoutePrefix.Preference": |c, n| route_prefix_section(c, n, |c, r| {
            config_parse_router_preference(c, &mut r.preference)
        });
        "IPv6PREF64Prefix.Prefix": |c, n| pref64_section(c, n, config_parse_pref64_prefix);
        "IPv6PREF64Prefix.LifetimeSec": |c, n| pref64_section(c, n, config_parse_pref64_prefix_lifetime);
        "IPv6PrefixDelegation.RouterLifetimeSec": config_parse_sec => n.router_lifetime_usec;
        "IPv6PrefixDelegation.Managed": config_parse_bool => n.router_managed;
        "IPv6PrefixDelegation.OtherInformation": config_parse_bool => n.router_other_information;
        "IPv6PrefixDelegation.RouterPreference": config_parse_router_preference => n.router_preference;
        "IPv6PrefixDelegation.EmitDNS": config_parse_bool => n.router_emit_dns;
        "IPv6PrefixDelegation.DNS": config_parse_radv_dns => n.router_dns;
        "IPv6PrefixDelegation.EmitDomains": config_parse_bool => n.router_emit_domains;
        "IPv6PrefixDelegation.Domains": config_parse_radv_search_domains => n.router_search_domains;
        "IPv6PrefixDelegation.DNSLifetimeSec": config_parse_sec => n.router_dns_lifetime_usec;
    }
}

#[cfg(test)]
#[path = "tests/networkd_radv.rs"]
mod tests;
