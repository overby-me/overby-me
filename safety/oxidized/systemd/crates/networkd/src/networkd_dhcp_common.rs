//! What DHCPv4, DHCPv6 and router discovery have in common, most of all settings.

use std::sync::atomic::{AtomicBool, Ordering};

use libsystemd_network::sd_dhcp_duid::{
    MAX_DUID_DATA_LEN, SD_DUID_TYPE_EN, SD_DUID_TYPE_LL, SD_DUID_TYPE_LLT, SD_DUID_TYPE_UUID,
};
use sd_basic::conf_log_errno_field;
use sd_basic::escape::{UnescapeFlags, cunescape_bytes};
use sd_basic::extract_word::{
    ExtractFlags, extract_first_word, extract_first_word_bytes, extract_many_words,
};
use sd_basic::hexdecoct::unhexchar;
use sd_basic::in_addr_util::{InAddrPrefix, in_addr_prefix_covers, in_addr_prefix_intersect};
use sd_basic::parse_util::{parse_boolean, parse_ifindex, safe_atou, safe_atou8, safe_atou16};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full, socket_ipv6_is_supported};
use sd_basic::string_table;
use sd_basic::time::parse_timestamp;
use sd_bus_shared::bus_locator::BUS_HOSTNAME;
use sd_daemon_shared::BusReplyHandler;
use sd_daemon_shared::bus_event::bus_call_async_floating;
use sd_netlink::linux::RT_TABLE_MAIN;

use crate::forward::*;
use crate::networkd_dhcp_prefix_delegation::network_adjust_dhcp_prefix_delegation;
use crate::networkd_dhcp4::network_adjust_dhcp4;
use crate::networkd_ipv6ll::network_has_static_ipv6ll_address;
use crate::networkd_route_util::manager_get_route_table_from_string;
use crate::networkd_util::dhcp_deprecated_address_family_from_string;
use crate::prelude::*;

/// Special values of the `*_uplink_index`: it is selected automatically,
pub const UPLINK_INDEX_AUTO: i32 = 0;
/// it is not,
pub const UPLINK_INDEX_NONE: i32 = -1;
/// it is the interface itself.
pub const UPLINK_INDEX_SELF: i32 = -2;

pub const DHCP_ROUTE_METRIC: u32 = 1024;
pub const IPV6RA_ROUTE_METRIC_HIGH: u32 = 512;
pub const IPV6RA_ROUTE_METRIC_MEDIUM: u32 = 1024;
pub const IPV6RA_ROUTE_METRIC_LOW: u32 = 2048;
pub const DHCP6PD_ROUTE_METRIC: u32 = 256;

const ARPHRD_RAWIP: u16 = 519;

string_table! {
    pub enum DhcpOptionDataType {
        Uint8 = "uint8",
        Uint16 = "uint16",
        Uint32 = "uint32",
        String = "string",
        Ipv4Address = "ipv4address",
        Ipv6Address = "ipv6address",
    }
}

/// How the DUID is configured.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Duid {
    /// `None` if it is invalid or not set.
    pub duid_type: Option<DuidType>,
    pub raw_data: Vec<u8>,
    pub llt_time: Usec,
    pub set: bool,
}

impl Duid {
    fn needs_product_uuid(&self) -> bool {
        self.duid_type == Some(SD_DUID_TYPE_UUID) && self.raw_data.is_empty()
    }
}

/// That of the VRF the interface is part of.
fn network_get_vrf_table(network: &Network) -> u32 {
    network
        .vrf
        .as_ref()
        .and_then(|vrf| vrf.vrf_table())
        .unwrap_or(RT_TABLE_MAIN)
}

fn link_get_route_table(link: &Link, configured: impl FnOnce(&Network) -> Option<u32>) -> u32 {
    let network = link.network();
    network.map_or(RT_TABLE_MAIN, |n| {
        configured(&n).unwrap_or_else(|| network_get_vrf_table(&n))
    })
}

pub fn link_get_dhcp4_route_table(link: &Link) -> u32 {
    link_get_route_table(link, |n| {
        n.dhcp_route_table_set.then_some(n.dhcp_route_table)
    })
}

pub fn link_get_ndisc_route_table(link: &Link) -> u32 {
    link_get_route_table(link, |n| {
        n.ndisc_route_table_set.then_some(n.ndisc_route_table)
    })
}

pub fn link_get_dhcp6_route_table(link: &Link) -> u32 {
    link_get_route_table(link, |n| {
        n.dhcp6_route_table_set.then_some(n.dhcp6_route_table)
    })
}

pub fn link_dhcp_enabled(_m: &Manager, link: &Rc<Link>, family: i32) -> bool {
    // The client treats the last two, which modems have, as Ethernet.
    let supported = [
        libc::ARPHRD_ETHER,
        libc::ARPHRD_INFINIBAND,
        ARPHRD_RAWIP,
        libc::ARPHRD_NONE,
    ];
    if family == AF_INET && !supported.contains(&link.iftype) {
        return false;
    }
    if family == AF_INET6 && !socket_ipv6_is_supported() {
        return false;
    }
    if link.flags.get() & libc::IFF_LOOPBACK as u32 != 0 || link.iftype == libc::ARPHRD_CAN {
        return false;
    }
    link.network()
        .is_some_and(|n| n.dhcp.intersects(AddressFamily::from_af(family)))
}

pub fn link_dhcp4_enabled(m: &Manager, link: &Rc<Link>) -> bool {
    link_dhcp_enabled(m, link, AF_INET)
}

pub fn link_dhcp6_enabled(m: &Manager, link: &Rc<Link>) -> bool {
    link_dhcp_enabled(m, link, AF_INET6)
}

pub fn network_adjust_dhcp(m: &Manager, network: &mut Network) {
    if network.dhcp == AddressFamily::NO {
        return;
    }

    if network.bond.is_some() {
        log_warning!(
            "{}: Cannot enable DHCP= when Bond= is specified, disabling DHCP=.",
            network.filename
        );
        network.dhcp = AddressFamily::NO;
        return;
    }

    if !network
        .link_local
        .is_some_and(|f| f.contains(AddressFamily::IPV6))
        && !network_has_static_ipv6ll_address(network)
        && network.dhcp.contains(AddressFamily::IPV6)
    {
        log_warning!(
            "{}: DHCPv6 client is enabled but IPv6 link-local addressing is disabled. Disabling DHCPv6 client.",
            network.filename
        );
        network.dhcp.remove(AddressFamily::IPV6);
    }

    network_adjust_dhcp4(m, network);
    network_adjust_dhcp_prefix_delegation(m, network);
}

pub fn link_get_duid(m: &Manager, link: &Link, family: i32) -> Duid {
    if let Some(network) = link.network() {
        let duid = if family == AF_INET {
            &network.dhcp_duid
        } else {
            &network.dhcp6_duid
        };
        if duid.duid_type.is_some() {
            return if duid.needs_product_uuid() {
                m.duid_product_uuid.clone()
            } else {
                duid.clone()
            };
        }
    }

    let duid = if family == AF_INET {
        &m.dhcp_duid
    } else {
        &m.dhcp6_duid
    };
    // Tunnels have no address to make one from.
    let no_address = link.hw_addr.borrow().bytes().is_empty();
    if no_address && matches!(duid.duid_type, Some(SD_DUID_TYPE_LLT | SD_DUID_TYPE_LL)) {
        return Duid {
            duid_type: Some(SD_DUID_TYPE_EN),
            ..Duid::default()
        };
    }
    duid.clone()
}

fn get_product_uuid_handler(m: &mut Manager, reply: &sd_bus::Message) {
    const FALLBACK: &str = "Falling back to use machine-app-specific ID as DUID-UUID";
    // Even if this fails, as it is not to be asked for again and again.
    m.has_product_uuid = true;

    if let Some(e) = reply.error() {
        log_warning!(
            "Could not get product UUID. {FALLBACK}: {}",
            e.bus_error_message()
        );
        return;
    }
    let uuid = match reply.read::<Vec<u8>>() {
        Ok(uuid) => uuid,
        Err(e) => {
            log_warning_errno!(e, "Failed to get product UUID. {FALLBACK}");
            return;
        }
    };
    if uuid.len() != 16 {
        log_warning!("Invalid product UUID. {FALLBACK}.");
        return;
    }
    log_debug!("Successfully obtained product UUID");
    m.duid_product_uuid.raw_data = uuid;
}

/// Asks hostnamed, only once and as soon as there is a connection to the bus.
pub fn manager_request_product_uuid(m: &mut Manager) -> Result {
    static BUS_METHOD_IS_CALLED: AtomicBool = AtomicBool::new(false);
    if BUS_METHOD_IS_CALLED.load(Ordering::Relaxed) {
        return Ok(());
    }

    let bus = m.daemon.bus();
    let ready = bus.as_ref().is_some_and(|bus| bus.is_ready());
    if !ready && !m.product_uuid_requested {
        log_debug!("Not connected to system bus, requesting product UUID later.");
        m.product_uuid_requested = true;
        return Ok(());
    }
    m.product_uuid_requested = false;

    let call = || {
        let bus = bus.ok_or(Errno::ENOTCONN)?;
        let (destination, interface) =
            (Some(BUS_HOSTNAME.destination), Some(BUS_HOSTNAME.interface));
        let mut message =
            bus.new_method_call(destination, BUS_HOSTNAME.path, interface, "GetProductUUID")?;
        message.append_args(&(false,))?;
        let handler: BusReplyHandler<Manager> = Rc::new(get_product_uuid_handler);
        bus_call_async_floating(m, &bus, message, 0, handler)
    };
    call().map_err(|e| log_warning_errno!(e, "Failed to get product UUID"))?;
    log_debug!("Requesting product UUID.");
    BUS_METHOD_IS_CALLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Whether the DUID is ready to be used. If not, it was asked for.
pub fn dhcp_configure_duid(m: &mut Manager, link: &Rc<Link>, duid: &Duid) -> Result<bool> {
    if !duid.needs_product_uuid() || m.has_product_uuid {
        return Ok(true);
    }
    if let Err(e) = manager_request_product_uuid(m) {
        log_link_warning_errno!(
            link,
            e,
            "Failed to get product UUID. Falling back to use machine-app-specific ID as DUID-UUID"
        );
        m.has_product_uuid = true;
        return Ok(true);
    }
    Ok(false)
}

/// Lists that are empty do not count.
pub fn address_is_filtered(
    address: IpAddr,
    prefixlen: u8,
    allow_list: &IndexSet<InAddrPrefix>,
    deny_list: &IndexSet<InAddrPrefix>,
) -> bool {
    let same_family = |p: &&InAddrPrefix| p.address.is_ipv4() == address.is_ipv4();
    if !allow_list.is_empty() {
        return !allow_list.iter().filter(same_family).any(|p| {
            p.prefixlen <= prefixlen && in_addr_prefix_covers(p.address, p.prefixlen, address)
        });
    }
    deny_list
        .iter()
        .filter(same_family)
        .any(|p| in_addr_prefix_intersect(p.address, p.prefixlen.into(), address, prefixlen.into()))
}

pub fn link_get_captive_portal(link: &Link) -> Result<Option<String>> {
    fn found(r: Result<&str>) -> Result<Option<String>> {
        match r {
            Err(Errno::ENODATA) => Ok(None),
            r => r.map(|s| Some(s.to_owned())),
        }
    }
    let Some(network) = link.network() else {
        return Ok(None);
    };

    let dhcp4_cp = match &*link.dhcp_lease.borrow() {
        Some(lease) if network.dhcp_use_captive_portal => found(lease.get_captive_portal())?,
        _ => None,
    };
    let dhcp6_cp = match &*link.dhcp6_lease.borrow() {
        Some(lease) if network.dhcp6_use_captive_portal => found(lease.get_captive_portal())?,
        _ => None,
    };
    let portals = link.ndisc_captive_portals.borrow();
    // The one that is valid for the longest time.
    let ndisc_cp = if network.ndisc_use_captive_portal {
        portals
            .iter()
            .max_by_key(|cp| cp.lifetime_usec)
            .map(|cp| cp.data.clone())
    } else {
        None
    };
    if let Some(cp) = ndisc_cp.as_ref().filter(|_| portals.len() > 1) {
        log_link_debug!(
            link,
            "Multiple captive portals obtained by IPv6RA, using \"{}\" and ignoring others.",
            cp
        );
    }

    // From the best to the worst source.
    let mut best: Option<(&str, String)> = None;
    for (source, cp) in [
        ("DHCPv4", dhcp4_cp),
        ("DHCPv6", dhcp6_cp),
        ("IPv6RA", ndisc_cp),
    ] {
        let Some(cp) = cp else { continue };
        match &best {
            None => best = Some((source, cp)),
            Some((_, used)) if *used == cp => {}
            Some((from, used)) => log_link_debug!(
                link,
                "{} captive portal ({}) does not match {} ({}), ignoring {} captive portal.",
                source,
                cp,
                from,
                used,
                source
            ),
        }
    }
    Ok(best.map(|(_, cp)| cp))
}

pub fn config_parse_dhcp(c: &ParseContext<'_>, dhcp: &mut AddressFamily) -> Result<bool> {
    let rvalue = c.rvalue;
    if let Some(s) = AddressFamily::from_string(rvalue) {
        *dhcp = s;
        return Ok(true);
    }
    let Some(s) = dhcp_deprecated_address_family_from_string(rvalue) else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Failed to parse DHCP option, ignoring: {rvalue}"
        );
        return Ok(false);
    };
    conf_log!(
        c,
        LOG_WARNING,
        "DHCP={rvalue} is deprecated, please use DHCP={} instead.",
        s.as_str()
    );
    *dhcp = s;
    Ok(true)
}

/// `ltype` is AF_INET, or AF_UNSPEC for the section [DHCP], which also applies to router discovery.
pub fn config_parse_dhcp_route_metric(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let metric = match safe_atou(c.rvalue) {
        Ok(metric) => metric,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse RouteMetric={}, ignoring assignment",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if c.ltype == AF_INET {
        network.dhcp_route_metric = metric;
        network.dhcp_route_metric_set = true;
        return Ok(true);
    }
    if !network.dhcp_route_metric_set {
        network.dhcp_route_metric = metric;
    }
    if !network.ndisc_route_metric_set {
        network.ndisc_route_metric_high = metric;
        network.ndisc_route_metric_medium = metric;
        network.ndisc_route_metric_low = metric;
    }
    Ok(true)
}

/// One number, or `HIGH:MEDIUM:LOW`.
pub fn config_parse_ndisc_route_metric(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let rvalue = c.rvalue;
    let (high, medium, low) = if let Ok(metric) = safe_atou(rvalue) {
        (metric, metric, metric)
    } else {
        let mut p = Some(rvalue);
        let words =
            extract_many_words::<3>(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS);
        let parsed = words.and_then(|words| match words {
            [Some(high), Some(medium), Some(low)] if p.is_none_or(str::is_empty) => {
                Ok((safe_atou(&high)?, safe_atou(&medium)?, safe_atou(&low)?))
            }
            _ => Err(Errno::EINVAL),
        });
        match parsed {
            Ok((high, medium, low)) if high < medium && medium < low => (high, medium, low),
            Ok(_) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid RouteTable={rvalue}, ignoring assignment."
                );
                return Ok(false);
            }
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse RouteTable={rvalue}, ignoring assignment"
                );
                return Ok(false);
            }
        }
    };
    network.ndisc_route_metric_high = high;
    network.ndisc_route_metric_medium = medium;
    network.ndisc_route_metric_low = low;
    network.ndisc_route_metric_set = true;
    Ok(true)
}

/// `ltype` is the address family, or AF_UNSPEC for the section [DHCP], which applies to both.
pub fn config_parse_dhcp_send_hostname(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let b = match parse_boolean(c.rvalue) {
        Ok(b) => b,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse SendHostname={}, ignoring assignment",
                c.rvalue
            );
            return Ok(false);
        }
    };
    match c.ltype {
        AF_INET => {
            network.dhcp_send_hostname = b;
            network.dhcp_send_hostname_set = true;
        }
        AF_INET6 => {
            network.dhcp6_send_hostname = b;
            network.dhcp6_send_hostname_set = true;
        }
        _ => {
            if !network.dhcp_send_hostname_set {
                network.dhcp_send_hostname = b;
            }
            if !network.dhcp6_send_hostname_set {
                network.dhcp6_send_hostname = b;
            }
        }
    }
    Ok(true)
}

/// `ltype` is a [`NetworkConfigSource`].
pub fn config_parse_dhcp_or_ra_route_table(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let rt =
        match manager_get_route_table_from_string(&network.route_table_numbers_by_name, c.rvalue) {
            Ok(rt) => rt,
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse RouteTable={}, ignoring assignment",
                    c.rvalue
                );
                return Ok(false);
            }
        };
    const DHCP4: i32 = NetworkConfigSource::Dhcp4 as i32;
    const DHCP6: i32 = NetworkConfigSource::Dhcp6 as i32;
    let (table, set) = match c.ltype {
        DHCP4 => (
            &mut network.dhcp_route_table,
            &mut network.dhcp_route_table_set,
        ),
        DHCP6 => (
            &mut network.dhcp6_route_table,
            &mut network.dhcp6_route_table_set,
        ),
        _ => (
            &mut network.ndisc_route_table,
            &mut network.ndisc_route_table_set,
        ),
    };
    *table = rt;
    *set = true;
    Ok(true)
}

/// `ltype` is the address family.
pub fn config_parse_iaid(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let iaid = match safe_atou(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Unable to read IAID, ignoring assignment: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if c.ltype == AF_INET {
        network.dhcp_iaid = iaid;
        network.dhcp_iaid_set = true;
        // For compatibility, as they used to share the setting.
        if !network.dhcp6_iaid_set_explicitly {
            network.dhcp6_iaid = iaid;
            network.dhcp6_iaid_set = true;
        }
    } else {
        network.dhcp6_iaid = iaid;
        network.dhcp6_iaid_set = true;
        network.dhcp6_iaid_set_explicitly = true;
    }
    Ok(true)
}

type ExtractWord<T> = fn(&mut Option<&str>, Option<&str>, ExtractFlags) -> Result<Option<T>>;

/// Adds the words that have an acceptable length, or empties the list.
fn parse_classes<T: AsRef<[u8]>>(
    c: &ParseContext<'_>,
    classes: &mut Vec<T>,
    max: usize,
    next: ExtractWord<T>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        classes.clear();
        return Ok(true);
    }
    let mut p = Some(c.rvalue);
    loop {
        match next(
            &mut p,
            None,
            ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE,
        ) {
            Err(e) => return c.parse_error(e),
            Ok(None) => return Ok(true),
            Ok(Some(w)) if (1..=max).contains(&w.as_ref().len()) => classes.push(w),
            Ok(Some(w)) => {
                let w = String::from_utf8_lossy(w.as_ref());
                conf_log!(
                    c,
                    LOG_WARNING,
                    "The length of the {} entry '{w}' is not in the range 1…{max}, ignoring.",
                    c.lvalue
                );
            }
        }
    }
}

pub fn config_parse_dhcp4_user_class(
    c: &ParseContext<'_>,
    classes: &mut Vec<Vec<u8>>,
) -> Result<bool> {
    parse_classes(c, classes, u8::MAX.into(), extract_first_word_bytes)
}

pub fn config_parse_dhcp6_user_or_vendor_class(
    c: &ParseContext<'_>,
    classes: &mut Vec<String>,
) -> Result<bool> {
    parse_classes(c, classes, u16::MAX.into(), extract_first_word)
}

/// Takes what is before the next colon. The error is what C logs: EPERM if there is nothing behind it, which is the 1 for a word that
/// was found, and none if there is no word either.
fn extract_field(p: &mut Option<&str>) -> std::result::Result<String, Option<Errno>> {
    let word = extract_first_word(p, Some(":"), ExtractFlags::empty())?.ok_or(None)?;
    if p.is_some_and(|p| !p.is_empty()) {
        Ok(word)
    } else {
        Err(Some(Errno::EPERM))
    }
}

/// The bytes that go into a packet.
fn parse_option_data(data_type: DhcpOptionDataType, s: &str) -> Result<Vec<u8>> {
    Ok(match data_type {
        DhcpOptionDataType::Uint8 => vec![safe_atou8(s)?],
        DhcpOptionDataType::Uint16 => safe_atou16(s)?.to_be_bytes().into(),
        DhcpOptionDataType::Uint32 => safe_atou(s)?.to_be_bytes().into(),
        DhcpOptionDataType::Ipv4Address => s
            .parse::<Ipv4Addr>()
            .ok()
            .ok_or(Errno::EINVAL)?
            .octets()
            .into(),
        DhcpOptionDataType::Ipv6Address => s
            .parse::<Ipv6Addr>()
            .ok()
            .ok_or(Errno::EINVAL)?
            .octets()
            .into(),
        DhcpOptionDataType::String => cunescape_bytes(s, UnescapeFlags::ACCEPT_NUL)?,
    })
}

/// `[ENTERPRISE:]OPTION:TYPE:DATA`, the first one for `SendVendorOption=`.
pub fn config_parse_dhcp6_send_option(
    c: &ParseContext<'_>,
    options: &mut IndexMap<u32, Dhcp6Option>,
) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        options.clear();
        return Ok(true);
    }
    let mut p = Some(rvalue);
    let invalid = |e: Option<Errno>| {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Invalid DHCP option, ignoring assignment: {rvalue}"
        );
        Ok(false)
    };

    let mut enterprise_identifier = 0;
    if c.lvalue == "SendVendorOption" {
        let word = match extract_field(&mut p) {
            Ok(word) => word,
            Err(e) => return invalid(e),
        };
        let identifier = match safe_atou(&word) {
            Ok(v) => v,
            Err(e) => {
                let rest = p.unwrap_or_default();
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse DHCPv6 enterprise identifier data, ignoring assignment: {rest}"
                );
                return Ok(false);
            }
        };
        enterprise_identifier = identifier;
    }

    let word = match extract_field(&mut p) {
        Ok(word) => word,
        Err(e) => return invalid(e),
    };
    let option = match safe_atou16(&word) {
        Ok(option) => option,
        Err(e) => return invalid(Some(e)),
    };
    if !(1..=65534).contains(&option) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid DHCP option, valid range is 1-65535, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    }

    let word = match extract_field(&mut p) {
        Ok(word) => word,
        Err(e) => return invalid(e),
    };
    let rest = p.unwrap_or_default();
    // Ends the whole file, see below.
    let data_type = DhcpOptionDataType::from_string(&word).ok_or(Errno::EINVAL)?;
    let data = match parse_option_data(data_type, rest) {
        Ok(data) => data,
        Err(e) => {
            if data_type == DhcpOptionDataType::String {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to decode DHCP option data, ignoring assignment: {rest}"
                );
            } else {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse DHCP {data_type} data, ignoring assignment: {rest}"
                );
            }
            return Ok(false);
        }
    };
    options.insert(
        option.into(),
        Dhcp6Option {
            enterprise_identifier,
            option,
            data,
        },
    );
    Ok(true)
}

/// `TYPE:DATA`. Returns whether there is data now. `ltype` tells whether it has to fit into one option of DHCPv4.
pub fn config_parse_dhcp_option(c: &ParseContext<'_>, data: &mut Vec<u8>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    let word = match extract_field(&mut p) {
        Ok(word) => word,
        Err(e) => return c.parse_error_full(e, false),
    };
    // Ends the whole file, as in C: there the invalid value of the enum is not negative, and slips through the check for it.
    let data_type = DhcpOptionDataType::from_string(&word).ok_or(Errno::EINVAL)?;
    match parse_option_data(data_type, p.unwrap_or_default()) {
        Err(e) => c.parse_error(e),
        Ok(d) if c.ltype != 0 && d.len() > usize::from(u8::MAX) => c.parse_error_full(None, false),
        Ok(d) => {
            *data = d;
            Ok(true)
        }
    }
}

/// `CODE:TYPE:DATA`
pub fn config_parse_dhcp_option_tlv(c: &ParseContext<'_>, options: &mut Tlv) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    if rvalue.is_empty() {
        options.clear();
        return Ok(true);
    }
    let mut p = Some(rvalue);
    let code = match extract_field(&mut p).and_then(|word| Ok(safe_atou8(&word)?)) {
        Ok(code @ 1..=254) => code,
        Ok(_) => return c.parse_error_full(None, false),
        Err(e) => return c.parse_error_full(e, false),
    };

    let mut data = Vec::new();
    if !config_parse_dhcp_option(
        &ParseContext {
            rvalue: p.unwrap_or_default(),
            ..*c
        },
        &mut data,
    )? {
        return Ok(false);
    }
    if let Err(e) = options.append(code.into(), &data) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to store '{lvalue}={rvalue}', ignoring assignment"
        );
        return Ok(false);
    }
    Ok(true)
}

/// `ltype` is the address family.
pub fn config_parse_dhcp_request_options(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let options = if c.ltype == AF_INET {
        &mut network.dhcp_request_options
    } else {
        &mut network.dhcp6_request_options
    };
    if c.rvalue.is_empty() {
        options.clear();
        return Ok(true);
    }
    let mut p = Some(c.rvalue);
    loop {
        let n = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(n)) => n,
            Ok(None) => return Ok(true),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse DHCP request option, ignoring assignment: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        match safe_atou(&n) {
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "DHCP request option is invalid, ignoring assignment: {n}"
                );
            }
            Ok(i @ 1..=254) => {
                options.insert(i);
            }
            Ok(_) => conf_log!(
                c,
                LOG_WARNING,
                "DHCP request option is invalid, valid range is 1-254, ignoring assignment: {n}"
            ),
        }
    }
}

fn duid_type_from_string(s: &str) -> Option<DuidType> {
    match s {
        "link-layer-time" => Some(SD_DUID_TYPE_LLT),
        "vendor" => Some(SD_DUID_TYPE_EN),
        "link-layer" => Some(SD_DUID_TYPE_LL),
        "uuid" => Some(SD_DUID_TYPE_UUID),
        _ => None,
    }
}

/// `TYPE[:TIMESTAMP]`. Unless `force` this keeps what was set with it before.
fn parse_duid_type(c: &ParseContext<'_>, force: bool, duid: &mut Duid) -> Result<bool> {
    let rvalue = c.rvalue;
    if !force && duid.set {
        return Ok(false);
    }

    let mut p = Some(rvalue);
    let type_string = match extract_first_word(&mut p, Some(":"), ExtractFlags::empty()) {
        Ok(Some(s)) => s,
        Ok(None) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Failed to extract DUID type from '{rvalue}', ignoring."
            );
            return Ok(false);
        }
        Err(e) => {
            conf_log_errno_field!(c, LOG_WARNING, e, "Invalid syntax, ignoring: {rvalue}");
            return Ok(false);
        }
    };
    let duid_type =
        match duid_type_from_string(&type_string).map_or_else(|| safe_atou16(&type_string), Ok) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse DUID type '{type_string}', ignoring."
                );
                return Ok(false);
            }
        };

    if let Some(p) = p.filter(|p| !p.is_empty()) {
        if duid_type != SD_DUID_TYPE_LLT {
            conf_log!(c, LOG_WARNING, "Invalid syntax, ignoring: {rvalue}");
            return Ok(false);
        }
        let u = match parse_timestamp(p) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse timestamp, ignoring: {p}"
                );
                return Ok(false);
            }
        };
        duid.llt_time = u;
    }

    duid.duid_type = Some(duid_type);
    duid.set = force;
    Ok(true)
}

/// `ltype` tells whether this has priority over other settings of the same.
pub fn config_parse_duid_type(c: &ParseContext<'_>, duid: &mut Duid) -> Result<bool> {
    parse_duid_type(c, c.ltype != 0, duid)
}

/// For compatibility: sets both of them, unless they are set on their own.
pub fn config_parse_manager_duid_type(c: &ParseContext<'_>, m: &mut Manager) -> Result<bool> {
    parse_duid_type(c, false, &mut m.dhcp_duid)?;
    parse_duid_type(c, false, &mut m.dhcp6_duid)
}

/// For compatibility, also sets that of DHCPv6, unless it is set on its own.
pub fn config_parse_network_duid_type(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_duid_type(c, true, &mut network.dhcp_duid)?;
    parse_duid_type(c, false, &mut network.dhcp6_duid)
}

/// `NN:NN:NN...`
fn parse_duid_rawdata(c: &ParseContext<'_>, force: bool, duid: &mut Duid) -> Result<bool> {
    let rvalue = c.rvalue;
    if !force && duid.set {
        return Ok(false);
    }

    let mut raw_data = Vec::new();
    let mut p = Some(rvalue);
    loop {
        let cbyte = match extract_first_word(&mut p, Some(":"), ExtractFlags::empty()) {
            Ok(Some(cbyte)) => cbyte,
            Ok(None) => break,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to read DUID, ignoring assignment: {rvalue}."
                );
                return Ok(false);
            }
        };
        if raw_data.len() >= MAX_DUID_DATA_LEN {
            conf_log!(
                c,
                LOG_WARNING,
                "Max DUID length exceeded, ignoring assignment: {rvalue}."
            );
            return Ok(false);
        }
        if !matches!(cbyte.len(), 1 | 2) {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid length - DUID byte: {cbyte}, ignoring assignment: {rvalue}."
            );
            return Ok(false);
        }
        let byte = cbyte
            .bytes()
            .try_fold(0, |byte, digit| unhexchar(digit).map(|n| byte << 4 | n));
        let Some(byte) = byte else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid DUID byte: {cbyte}. Ignoring assignment: {rvalue}."
            );
            return Ok(false);
        };
        raw_data.push(byte);
    }

    duid.raw_data = raw_data;
    duid.set = force;
    Ok(true)
}

/// `ltype` as for [`config_parse_duid_type`].
pub fn config_parse_duid_rawdata(c: &ParseContext<'_>, duid: &mut Duid) -> Result<bool> {
    parse_duid_rawdata(c, c.ltype != 0, duid)
}

/// For compatibility: sets both of them, unless they are set on their own.
pub fn config_parse_manager_duid_rawdata(c: &ParseContext<'_>, m: &mut Manager) -> Result<bool> {
    parse_duid_rawdata(c, false, &mut m.dhcp_duid)?;
    parse_duid_rawdata(c, false, &mut m.dhcp6_duid)
}

/// For compatibility, also sets that of DHCPv6, unless it is set on its own.
pub fn config_parse_network_duid_rawdata(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    parse_duid_rawdata(c, true, &mut network.dhcp_duid)?;
    parse_duid_rawdata(c, false, &mut network.dhcp6_duid)
}

/// For [DHCPServer], [IPv6SendRA] and [DHCPPrefixDelegation], also with its old name [DHCPv6PrefixDelegation].
pub fn config_parse_uplink(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let (index, name, accept_none) = match c.section {
        Some("DHCPServer") => (
            &mut network.dhcp_server_uplink_index,
            &mut network.dhcp_server_uplink_name,
            true,
        ),
        Some("IPv6SendRA") => (
            &mut network.router_uplink_index,
            &mut network.router_uplink_name,
            true,
        ),
        _ => (
            &mut network.dhcp_pd_uplink_index,
            &mut network.dhcp_pd_uplink_name,
            false,
        ),
    };
    let special = match c.rvalue {
        "" | ":auto" => Some(UPLINK_INDEX_AUTO),
        ":none" if accept_none => Some(UPLINK_INDEX_NONE),
        ":self" if !accept_none => Some(UPLINK_INDEX_SELF),
        s => parse_ifindex(s).ok(),
    };
    if let Some(special) = special {
        *index = special;
        *name = None;
        return Ok(true);
    }

    if !ifname_valid_full(c.rvalue, IfnameValidFlags::ALTERNATIVE) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid interface name in {}=, ignoring assignment: {}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    // Is looked up later. The index does not count as long as there is a name.
    *name = Some(c.rvalue.into());
    *index = UPLINK_INDEX_AUTO;
    Ok(true)
}

#[cfg(test)]
#[path = "tests/networkd_dhcp_common.rs"]
mod tests;
