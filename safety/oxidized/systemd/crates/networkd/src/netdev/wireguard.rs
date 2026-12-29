//! `netdev/wireguard.c`

use std::collections::VecDeque;
use std::net::SocketAddr;

use libsystemd_network::event_util::{event_reset_time_relative, event_source_disable_unref};
use sd_basic::conf_log_errno_field;
use sd_basic::creds_util::{read_credential, read_credential_string};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full, warn_file_is_world_accessible};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::in_addr_util::{
    InAddrPrefix, in_addr_mask, in_addr_prefix_from_string_auto, in_addr_prefix_to_string,
};
use sd_basic::memory_util::Erased;
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_boolean, parse_ip_port, safe_atou, safe_atou16};
use sd_basic::path_util::path_extract_filename;
use sd_basic::random_util::random_u64_range;
use sd_basic::socket_address::Sockaddr;
use sd_basic::socket_netlink::in_addr_port_from_string_auto;
use sd_basic::string_util::strstrip;
use sd_basic::time::USEC_PER_MSEC;
use sd_daemon_shared::sd_resolve::{ResolveHints, ResolveReply, gai_strerror, resolve_getaddrinfo};
use sd_event::{Enabled, HasEventLoop, SourceId};
use sd_netlink::linux::{
    ARPHRD_NONE, RTPROT_STATIC, WG_CMD_SET_DEVICE, WG_KEY_LEN, WGDEVICE_F_REPLACE_PEERS,
    WGPEER_F_REPLACE_ALLOWEDIPS,
};
use sd_netlink::netlink_types_genl::{
    WG_GENL_NAME, WGALLOWEDIP_A_CIDR_MASK, WGALLOWEDIP_A_FAMILY, WGALLOWEDIP_A_IPADDR,
    WGDEVICE_A_FLAGS, WGDEVICE_A_FWMARK, WGDEVICE_A_IFNAME, WGDEVICE_A_LISTEN_PORT,
    WGDEVICE_A_PEERS, WGDEVICE_A_PRIVATE_KEY, WGPEER_A_ALLOWEDIPS, WGPEER_A_ENDPOINT,
    WGPEER_A_FLAGS, WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL, WGPEER_A_PRESHARED_KEY,
    WGPEER_A_PUBLIC_KEY,
};
use sd_shared::dns_domain::dns_name_is_valid;

use super::{NetDevData, NetDevParser, NetDevVTable, manager_genl, netdev_is_managed};
use crate::networkd_route::{Route, route_section_verify};
use crate::networkd_route_util::manager_get_route_table_from_string;
use crate::prelude::*;

/// How many names may be resolved at once, as in sd-resolve.
const QUERIES_MAX: usize = 256;

thread_local! {
    static QUERIES: Cell<usize> = const { Cell::new(0) };
}

fn null_key() -> Erased {
    vec![0; WG_KEY_LEN].into()
}

fn key_is_null(key: &[u8]) -> bool {
    key.iter().all(|b| *b == 0)
}

pub struct WireguardPeer {
    /// Something in the section could not be parsed, so that it is not used.
    invalid: bool,

    pub public_key: Erased,
    pub preshared_key: Erased,
    pub public_key_file: Option<String>,
    pub preshared_key_file: Option<String>,
    pub persistent_keepalive_interval: u16,

    /// As configured, or resolved.
    pub endpoint: Cell<Option<SocketAddr>>,
    pub endpoint_host: Option<String>,
    pub endpoint_port: Option<String>,

    n_retries: Cell<u32>,
    resolve_retry_event_source: Cell<Option<SourceId>>,
    /// Whether the endpoint is being resolved, or already was.
    resolve_query: Cell<bool>,

    /// 0 for none. If they are not set, those of the netdev apply.
    pub route_table: Option<u32>,
    pub route_priority: Option<u32>,

    pub ipmasks: VecDeque<InAddrPrefix>,
}

pub struct Wireguard {
    pub private_key: Erased,
    pub private_key_file: Option<String>,
    pub port: u16,
    pub fwmark: u32,

    /// Once verified, the last one in the file comes first.
    pub peers_by_section: IndexMap<ConfigSection, WireguardPeer>,

    /// To the addresses of the peers.
    pub routes: IndexSet<Rc<Route>>,
    pub route_table: u32,
    pub route_priority: u32,
}

impl NetDev {
    /// Empty if it is of another kind.
    pub fn wireguard_routes(&self) -> Vec<Rc<Route>> {
        self.wireguard()
            .map(|w| w.routes.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Returns false if there is no space left in the message.
fn wireguard_set_ipmask_one(
    netdev: &NetDev,
    message: &mut Message,
    mask: &InAddrPrefix,
    index: u16,
) -> Result<bool> {
    if message.open_array(index).is_err() {
        return Ok(false);
    }
    let r = message
        .append_u16(WGALLOWEDIP_A_FAMILY, mask.family() as u16)
        .and_then(|()| message.append_in_addr(WGALLOWEDIP_A_IPADDR, mask.address))
        .and_then(|()| message.append_u8(WGALLOWEDIP_A_CIDR_MASK, mask.prefixlen));
    if r.is_err() {
        message.cancel_array().map_err(|e| {
            log_link_error_errno!(
                netdev,
                e,
                "Could not cancel wireguard allowed ip message attribute"
            )
        })?;
        return Ok(false);
    }
    message
        .close_container()
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not add wireguard allowed ip"))?;
    Ok(true)
}

/// `mask_start` is where to continue with a peer that did not fit into the previous message.
fn append_peer_attributes(
    message: &mut Message,
    peer: &WireguardPeer,
    mask_start: Option<usize>,
) -> Result {
    message.append_data(WGPEER_A_PUBLIC_KEY, &peer.public_key)?;
    if mask_start.is_none() {
        message.append_data(WGPEER_A_PRESHARED_KEY, &peer.preshared_key)?;
        message.append_u32(WGPEER_A_FLAGS, WGPEER_F_REPLACE_ALLOWEDIPS)?;
        message.append_u16(
            WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL,
            peer.persistent_keepalive_interval,
        )?;
        if let Some(endpoint) = peer.endpoint.get() {
            message.append_sockaddr(WGPEER_A_ENDPOINT, endpoint)?;
        }
    }
    message.open_container(WGPEER_A_ALLOWEDIPS)
}

/// Returns false if there is no space left in the message.
fn wireguard_set_peer_one(
    netdev: &NetDev,
    message: &mut Message,
    peer: &WireguardPeer,
    index: u16,
    mask_start: &mut Option<usize>,
) -> Result<bool> {
    if message.open_array(index).is_err() {
        return Ok(false);
    }
    if append_peer_attributes(message, peer, *mask_start).is_err() {
        message
            .cancel_array()
            .map_err(|e| log_link_error_errno!(netdev, e, "Could not cancel wireguard peers"))?;
        return Ok(false);
    }

    let mut last = None;
    for (index, (i, mask)) in (1..).zip(
        peer.ipmasks
            .iter()
            .enumerate()
            .skip(mask_start.unwrap_or(0)),
    ) {
        if !wireguard_set_ipmask_one(netdev, message, mask, index)? {
            last = Some(i);
            break;
        }
    }
    message
        .close_container()
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not add wireguard allowed ip"))?;
    message
        .close_container()
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not add wireguard peer"))?;
    *mask_start = last;
    Ok(last.is_none())
}

/// With as many of the peers as fit, beginning with `peer_start`. Returns the one to begin the next message with.
pub(super) fn wireguard_fill_message(
    netdev: &NetDev,
    message: &mut Message,
    first: bool,
    peer_start: usize,
    mask_start: &mut Option<usize>,
) -> Result<Option<usize>> {
    let w = netdev.wireguard()?;
    message
        .append_string(WGDEVICE_A_IFNAME, &netdev.ifname)
        .map_err(|e| {
            log_link_error_errno!(netdev, e, "Could not append wireguard interface name")
        })?;
    // Upstream also does this for the second message if the first peer does not fit into one. Its flag to replace all peers then
    // removes what the first message was about.
    if first {
        message
            .append_data(WGDEVICE_A_PRIVATE_KEY, &w.private_key)
            .map_err(|e| {
                log_link_error_errno!(netdev, e, "Could not append wireguard private key")
            })?;
        message
            .append_u16(WGDEVICE_A_LISTEN_PORT, w.port)
            .map_err(|e| log_link_error_errno!(netdev, e, "Could not append wireguard port"))?;
        message
            .append_u32(WGDEVICE_A_FWMARK, w.fwmark)
            .map_err(|e| log_link_error_errno!(netdev, e, "Could not append wireguard fwmark"))?;
        message
            .append_u32(WGDEVICE_A_FLAGS, WGDEVICE_F_REPLACE_PEERS)
            .map_err(|e| log_link_error_errno!(netdev, e, "Could not append wireguard flags"))?;
    }
    message.open_container(WGDEVICE_A_PEERS).map_err(|e| {
        log_link_error_errno!(netdev, e, "Could not append wireguard peer attributes")
    })?;

    let mut next = None;
    for (index, (i, peer)) in (1..).zip(w.peers_by_section.values().enumerate().skip(peer_start)) {
        if !wireguard_set_peer_one(netdev, message, peer, index, mask_start)? {
            next = Some(i);
            break;
        }
    }
    message
        .close_container()
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not close wireguard container"))?;
    Ok(next)
}

fn wireguard_set_interface(m: &Manager, netdev: &Rc<NetDev>) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let genl = manager_genl(m)?;
    let (mut first, mut peer_start, mut mask_start) = (true, 0, None);
    loop {
        let mut message = genl
            .genl_message_new(WG_GENL_NAME, WG_CMD_SET_DEVICE)
            .map_err(|e| {
                log_link_error_errno!(netdev, e, "Failed to allocate generic netlink message")
            })?;
        let next =
            wireguard_fill_message(netdev, &mut message, first, peer_start, &mut mask_start)?;
        genl.send(&mut message)
            .map_err(|e| log_link_error_errno!(netdev, e, "Could not set wireguard device"))?;
        let Some(next) = next else { return Ok(()) };
        (first, peer_start) = (false, next);
    }
}

/// Calls the handler once. The event source does not outlive that.
fn resolve_endpoint(
    m: &mut Manager,
    host: &str,
    port: &str,
    handler: impl Fn(&mut Manager, ResolveReply) + 'static,
) -> Result {
    if QUERIES.get() >= QUERIES_MAX {
        return Err(Errno::ENOBUFS);
    }
    let source: Rc<Cell<Option<SourceId>>> = Rc::default();
    let s = Rc::clone(&source);
    let hints = ResolveHints {
        flags: 0,
        family: AF_UNSPEC,
        socktype: libc::SOCK_DGRAM,
    };
    let once = move |m: &mut Manager, reply: ResolveReply| {
        if let Some(id) = s.take() {
            m.event_loop().remove(id);
            QUERIES.set(QUERIES.get().saturating_sub(1));
            handler(m, reply);
        }
    };
    source.set(Some(resolve_getaddrinfo(
        m.event_loop(),
        host,
        port,
        hints,
        Rc::new(once),
    )?));
    QUERIES.set(QUERIES.get() + 1);
    Ok(())
}

/// How long to wait after so many tries: from 200 ms, twice as long every time, to 25 seconds.
fn peer_next_resolve_usec(n_retries: u32) -> Usec {
    let usec = (2 << n_retries.min(7)) * 100 * USEC_PER_MSEC;
    random_u64_range(usec / 10) + usec * 9 / 10
}

/// A callback for peer `i`, unless the netdev is gone or was replaced by then.
fn with_peer<T: 'static>(
    netdev: &Rc<NetDev>,
    i: usize,
    f: fn(&mut Manager, &Rc<NetDev>, usize, &WireguardPeer, T),
) -> impl Fn(&mut Manager, T) + 'static {
    let netdev = Rc::downgrade(netdev);
    move |m, argument| {
        if let Some(netdev) = netdev
            .upgrade()
            .filter(|netdev| netdev_is_managed(m, netdev))
            && let Ok(w) = netdev.wireguard()
            && let Some((_, peer)) = w.peers_by_section.get_index(i)
        {
            f(m, &netdev, i, peer, argument);
        }
    }
}

fn on_resolve_retry(m: &mut Manager, netdev: &Rc<NetDev>, i: usize, peer: &WireguardPeer, (): ()) {
    peer.resolve_query.set(false);
    let _ = peer_resolve_endpoint(m, netdev, i, peer);
}

fn wireguard_peer_resolve_handler(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    i: usize,
    peer: &WireguardPeer,
    reply: ResolveReply,
) {
    let host = peer.endpoint_host.as_deref().unwrap_or_default();
    let port = peer.endpoint_port.as_deref().unwrap_or_default();
    let endpoint = |addresses: Vec<Sockaddr>| {
        addresses.into_iter().find_map(|a| match a {
            Sockaddr::Inet(a) => Some(SocketAddr::V4(a)),
            Sockaddr::Inet6(a) => Some(SocketAddr::V6(a)),
            _ => None,
        })
    };
    let n_retries = match reply.map(endpoint) {
        Ok(Some(a)) => {
            peer.endpoint.set(Some(a));
            let _ = wireguard_set_interface(m, netdev);
            0
        }
        Ok(None) => {
            log_link_warning!(
                netdev,
                "Neither IPv4 nor IPv6 address found for peer endpoint {host}:{port}, ignoring the endpoint."
            );
            peer.n_retries.get().saturating_add(1)
        }
        Err(e) => {
            log_link_warning!(
                netdev,
                "Failed to resolve host '{host}:{port}', ignoring: {}",
                gai_strerror(e)
            );
            peer.n_retries.get().saturating_add(1)
        }
    };
    peer.n_retries.set(n_retries);

    if n_retries > 0 {
        let retry = with_peer(netdev, i, on_resolve_retry);
        let r = event_reset_time_relative(
            m.event_loop(),
            &peer.resolve_retry_event_source,
            libc::CLOCK_BOOTTIME,
            peer_next_resolve_usec(n_retries),
            0,
            Rc::new(move |m, _, _| {
                retry(m, ());
                Ok(())
            }),
            0,
            "wireguard-resolve-retry",
        );
        if let Err(e) = r {
            log_link_warning_errno!(
                netdev,
                e,
                "Could not arm resolve retry handler for endpoint {host}:{port}, ignoring"
            );
        }
    }

    wireguard_resolve_endpoints(m, netdev);
}

fn peer_resolve_endpoint(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    i: usize,
    peer: &WireguardPeer,
) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let (Some(host), Some(port)) = (&peer.endpoint_host, &peer.endpoint_port) else {
        return Ok(());
    };
    if let Some(timer) = peer.resolve_retry_event_source.get()
        && m.event_loop().enabled(timer) != Enabled::Off
    {
        // The endpoint will be resolved later.
        return Ok(());
    }
    if peer.resolve_query.get() {
        return Ok(());
    }

    resolve_endpoint(
        m,
        host,
        port,
        with_peer(netdev, i, wireguard_peer_resolve_handler),
    )
    .map_err(|e| {
        let level = if e == Errno::ENOBUFS {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_link_full_errno!(
            netdev,
            level,
            e,
            "Failed to create endpoint resolver for {host}:{port}, ignoring"
        )
    })?;
    peer.resolve_query.set(true);
    Ok(())
}

fn wireguard_resolve_endpoints(m: &mut Manager, netdev: &Rc<NetDev>) {
    for (i, peer) in netdev
        .wireguard()
        .into_iter()
        .flat_map(|w| w.peers_by_section.values().enumerate())
    {
        if peer_resolve_endpoint(m, netdev, i, peer) == Err(Errno::ENOBUFS) {
            // Too many requests. Resolve the remaining endpoints later.
            break;
        }
    }
}

fn netdev_wireguard_post_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    let _ = wireguard_set_interface(m, netdev);
    wireguard_resolve_endpoints(m, netdev);
    Ok(())
}

/// C does this once the last reference to the netdev is gone. Nothing uses the timers after it is detached.
fn wireguard_detach(m: &mut Manager, netdev: &Rc<NetDev>) {
    for peer in netdev
        .wireguard()
        .into_iter()
        .flat_map(|w| w.peers_by_section.values())
    {
        event_source_disable_unref(m.event_loop(), &peer.resolve_retry_event_source);
    }
}

pub fn config_parse_wireguard_listen_port(c: &ParseContext<'_>, port: &mut u16) -> Result<bool> {
    match c.rvalue {
        "" | "auto" => *port = 0,
        rvalue => match parse_ip_port(rvalue) {
            Ok(p) => *port = p,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid port specification, ignoring assignment: {rvalue}"
                );
            }
        },
    }
    Ok(false)
}

/// The value itself, or that of a credential.
fn wireguard_decode_key_and_warn(c: &ParseContext<'_>, key: &mut Erased) {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    if rvalue.is_empty() {
        *key = null_key();
        return;
    }

    let encoded = match rvalue.strip_prefix('@') {
        Some(cred_name) => match read_credential(cred_name) {
            Ok(cred) => Erased::from(cred),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to read credential for wireguard key ({lvalue}=), ignoring assignment"
                );
                return;
            }
        },
        None => {
            if lvalue != "PublicKey" {
                let _ = warn_file_is_world_accessible(c.filename, None);
            }
            Erased::from(rvalue.as_bytes().to_vec())
        }
    };

    match unbase64mem(&encoded).map(Erased::from) {
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to decode wireguard key provided by {lvalue}=, ignoring assignment"
            );
        }
        Ok(k) if k.len() != WG_KEY_LEN => conf_log!(
            c,
            LOG_WARNING,
            "Wireguard key provided by {lvalue}= has invalid length ({} bytes), ignoring assignment.",
            k.len()
        ),
        Ok(k) => *key = k,
    }
}

pub fn config_parse_wireguard_private_key(
    c: &ParseContext<'_>,
    private_key: &mut Erased,
) -> Result<bool> {
    wireguard_decode_key_and_warn(c, private_key);
    Ok(false)
}

/// Returns whether it is valid.
fn parse_key_file(c: &ParseContext<'_>, key_file: &mut Option<String>) -> bool {
    if c.rvalue.is_empty() {
        *key_file = None;
        return true;
    }
    let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::CHECK_NON_API_VFS;
    let path = path_simplify_and_warn(c.rvalue, flags, c, c.lvalue).ok();
    let valid = path.is_some();
    *key_file = path.or(key_file.take());
    valid
}

pub fn config_parse_wireguard_private_key_file(
    c: &ParseContext<'_>,
    key_file: &mut Option<String>,
) -> Result<bool> {
    parse_key_file(c, key_file);
    Ok(false)
}

/// If `parse` returns `false`, which it explained then, the whole section is not used.
fn parse_in_peer(
    c: &ParseContext<'_>,
    w: &mut Wireguard,
    parse: impl FnOnce(&ParseContext<'_>, &mut WireguardPeer) -> bool,
) -> Result<bool> {
    let section = ConfigSection::new(c.filename, c.section_line);
    let peer = w
        .peers_by_section
        .entry(section)
        .or_insert_with(|| WireguardPeer {
            invalid: false,
            public_key: null_key(),
            preshared_key: null_key(),
            public_key_file: None,
            preshared_key_file: None,
            persistent_keepalive_interval: 0,
            endpoint: Cell::new(None),
            endpoint_host: None,
            endpoint_port: None,
            n_retries: Cell::new(0),
            resolve_retry_event_source: Cell::new(None),
            resolve_query: Cell::new(false),
            route_table: None,
            route_priority: None,
            ipmasks: VecDeque::new(),
        });
    if !parse(c, peer) {
        peer.invalid = true;
    }
    Ok(false)
}

pub fn config_parse_wireguard_peer_key(c: &ParseContext<'_>, w: &mut Wireguard) -> Result<bool> {
    parse_in_peer(c, w, |c, peer| {
        let key = if c.lvalue == "PublicKey" {
            &mut peer.public_key
        } else {
            &mut peer.preshared_key
        };
        wireguard_decode_key_and_warn(c, key);
        true
    })
}

pub fn config_parse_wireguard_peer_key_file(
    c: &ParseContext<'_>,
    w: &mut Wireguard,
) -> Result<bool> {
    parse_in_peer(c, w, |c, peer| {
        let key_file = if c.lvalue == "PublicKeyFile" {
            &mut peer.public_key_file
        } else {
            &mut peer.preshared_key_file
        };
        parse_key_file(c, key_file)
    })
}

pub fn config_parse_wireguard_allowed_ips(c: &ParseContext<'_>, w: &mut Wireguard) -> Result<bool> {
    parse_in_peer(c, w, |c, peer| {
        if c.rvalue.is_empty() {
            peer.ipmasks.clear();
            return true;
        }
        let mut p = Some(c.rvalue);
        loop {
            let word = match extract_first_word(&mut p, Some(", \t\n\r"), ExtractFlags::empty()) {
                Ok(Some(word)) => word,
                Ok(None) => return true,
                Err(e) => {
                    conf_log_errno!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to split allowed ips \"{}\" option",
                        c.rvalue
                    );
                    return true;
                }
            };
            let prefix = match in_addr_prefix_from_string_auto(&word) {
                Ok(v) => v,
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Network address is invalid, ignoring assignment: {word}"
                    );
                    continue;
                }
            };
            let masked = InAddrPrefix::new(
                in_addr_mask(prefix.address, prefix.prefixlen),
                prefix.prefixlen,
            );
            if masked.address != prefix.address {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Specified address '{word}' is not properly masked, assuming '{}'.",
                    in_addr_prefix_to_string(masked.address, masked.prefixlen.into())
                );
            }
            peer.ipmasks.push_front(masked);
        }
    })
}

pub fn config_parse_wireguard_endpoint(c: &ParseContext<'_>, w: &mut Wireguard) -> Result<bool> {
    parse_in_peer(c, w, parse_endpoint)
}

fn parse_endpoint(c: &ParseContext<'_>, peer: &mut WireguardPeer) -> bool {
    // Messages have the original assignment instead of what the credential says, as that may have been encrypted.
    let rvalue = c.rvalue;
    let cred;
    let endpoint = match rvalue.strip_prefix('@').map(read_credential_string) {
        None => rvalue,
        Some(Ok(s)) => {
            cred = s;
            strstrip(&cred)
        }
        Some(Err(e)) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to read credential for wireguard endpoint, ignoring assignment"
            );
            return false;
        }
    };

    if let Ok((address, port)) = in_addr_port_from_string_auto(endpoint) {
        peer.endpoint.set(Some(SocketAddr::new(address, port)));
        peer.endpoint_host = None;
        peer.endpoint_port = None;
        return true;
    }

    let Some((host, port)) = endpoint.rsplit_once(':') else {
        conf_log!(
            c,
            LOG_WARNING,
            "Unable to find port of endpoint, ignoring assignment: {rvalue}"
        );
        return false;
    };
    if !dns_name_is_valid(host) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid domain name of endpoint, ignoring assignment: {rvalue}"
        );
        return false;
    }
    if let Err(e) = parse_ip_port(port) {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Invalid port of endpoint, ignoring assignment: {rvalue}"
        );
        return false;
    }
    peer.endpoint.set(None);
    peer.endpoint_host = Some(host.into());
    peer.endpoint_port = Some(port.into());
    true
}

pub fn config_parse_wireguard_keepalive(c: &ParseContext<'_>, w: &mut Wireguard) -> Result<bool> {
    parse_in_peer(c, w, |c, peer| {
        let rvalue = c.rvalue;
        let keepalive = if rvalue == "off" {
            Ok(0)
        } else {
            safe_atou16(rvalue)
        };
        match keepalive {
            Ok(keepalive) => peer.persistent_keepalive_interval = keepalive,
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse \"{rvalue}\" as keepalive interval (range 0–65535), ignoring assignment"
                );
            }
        }
        keepalive.is_ok()
    })
}

/// A false value stands for no table, 0. `None` if it is invalid.
fn parse_route_table(c: &ParseContext<'_>, m: &Manager) -> Option<u32> {
    if parse_boolean(c.rvalue) == Ok(false) {
        return Some(0);
    }
    let table = manager_get_route_table_from_string(&m.route_table_numbers_by_name, c.rvalue);
    if let Err(e) = table {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse {}=, ignoring assignment: {}",
            c.lvalue,
            c.rvalue
        );
    }
    table.ok()
}

pub fn config_parse_wireguard_route_table(
    c: &ParseContext<'_>,
    p: &mut NetDevParser<'_>,
) -> Result<bool> {
    let table = if c.rvalue.is_empty() {
        Some(0)
    } else {
        parse_route_table(c, p.m)
    };
    let w = p.data.wireguard_mut()?;
    w.route_table = table.unwrap_or(w.route_table);
    Ok(false)
}

pub fn config_parse_wireguard_peer_route_table(
    c: &ParseContext<'_>,
    p: &mut NetDevParser<'_>,
) -> Result<bool> {
    let m = p.m;
    parse_in_peer(c, p.data.wireguard_mut()?, |c, peer| {
        if c.rvalue.is_empty() {
            peer.route_table = None;
            return true;
        }
        let table = parse_route_table(c, m);
        peer.route_table = table.or(peer.route_table);
        table.is_some()
    })
}

fn parse_route_priority(c: &ParseContext<'_>) -> Option<u32> {
    let rvalue = c.rvalue;
    safe_atou(rvalue)
        .map_err(|e| {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Could not parse route priority \"{rvalue}\", ignoring assignment"
            )
        })
        .ok()
}

pub fn config_parse_wireguard_route_priority(
    c: &ParseContext<'_>,
    priority: &mut u32,
) -> Result<bool> {
    let p = if c.rvalue.is_empty() {
        Some(0)
    } else {
        parse_route_priority(c)
    };
    *priority = p.unwrap_or(*priority);
    Ok(false)
}

pub fn config_parse_wireguard_peer_route_priority(
    c: &ParseContext<'_>,
    w: &mut Wireguard,
) -> Result<bool> {
    parse_in_peer(c, w, |c, peer| {
        if c.rvalue.is_empty() {
            peer.route_priority = None;
            return true;
        }
        let priority = parse_route_priority(c);
        peer.route_priority = priority.or(peer.route_priority);
        priority.is_some()
    })
}

fn wireguard_read_key_file(filename: Option<&str>, key: &mut Erased) -> Result {
    let Some(filename) = filename else {
        return Ok(());
    };
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::UNBASE64
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET
        | ReadFullFileFlags::FAIL_WHEN_LARGER;
    let k = read_full_file_full(
        nix::fcntl::AT_FDCWD,
        filename,
        None,
        Some(WG_KEY_LEN),
        flags,
        None,
    )?;
    let k = Erased::from(k);
    if k.len() != WG_KEY_LEN {
        return Err(Errno::EINVAL);
    }
    *key = k;
    Ok(())
}

fn wireguard_peer_verify(
    ifname: &Rc<str>,
    section: &ConfigSection,
    peer: &mut WireguardPeer,
) -> Result {
    let ConfigSection { filename, line } = section;
    if peer.invalid {
        return Err(Errno::EINVAL);
    }
    let public_key_file = peer.public_key_file.as_deref();
    wireguard_read_key_file(public_key_file, &mut peer.public_key).map_err(|e| {
        log_link_full_errno_field!(
            ifname,
            LOG_ERR,
            e,
            "{filename}: Failed to read public key from '{}'. Ignoring [WireGuardPeer] section from line {line}.",
            public_key_file.unwrap_or_default()
        )
    })?;
    if key_is_null(&peer.public_key) {
        return Err(log_netdev_synthetic!(
            ifname,
            LOG_ERR,
            Errno::EINVAL,
            "{filename}: WireGuardPeer section without PublicKey= configured. Ignoring [WireGuardPeer] section from line {line}."
        ));
    }
    let preshared_key_file = peer.preshared_key_file.as_deref();
    wireguard_read_key_file(preshared_key_file, &mut peer.preshared_key).map_err(|e| {
        log_link_full_errno_field!(
            ifname,
            LOG_ERR,
            e,
            "{filename}: Failed to read preshared key from '{}'. Ignoring [WireGuardPeer] section from line {line}.",
            preshared_key_file.unwrap_or_default()
        )
    })
}

/// The key that is used if none is configured.
fn wireguard_read_default_key_cred(ifname: &Rc<str>, filename: &str) -> Result<Erased> {
    let config_name = path_extract_filename(filename).map_err(|e| {
        log_link_error_errno!(
            ifname,
            e,
            "{filename}: Failed to extract config name, ignoring network device"
        )
    })?;
    let Some(config_name) = config_name.strip_suffix(".netdev") else {
        return Err(log_netdev_synthetic!(
            ifname,
            LOG_ERR,
            Errno::EINVAL,
            "{filename}: Invalid netdev config name, refusing default key lookup."
        ));
    };
    let cred = read_credential(&format!("network.wireguard.private.{config_name}")).map(Erased::from).map_err(|e| {
        log_link_error_errno!(
            ifname,
            e,
            "{filename}: No private key specified and default key isn't available, ignoring network device"
        )
    })?;
    let key = unbase64mem(&cred).map(Erased::from).map_err(|e| {
        log_link_error_errno!(
            ifname,
            e,
            "{filename}: No private key specified and default key cannot be parsed, ignoring network device"
        )
    })?;
    if key.len() != WG_KEY_LEN || key_is_null(&key) {
        return Err(log_netdev_synthetic!(
            ifname,
            LOG_ERR,
            Errno::EINVAL,
            "{filename}: No private key specified and default key is invalid. Ignoring network device."
        ));
    }
    Ok(key)
}

/// `None` if there is something wrong with it.
fn wireguard_route(
    section: &ConfigSection,
    ipmask: &InAddrPrefix,
    table: u32,
    priority: u32,
) -> Option<Rc<Route>> {
    let mut route = Route {
        section: Some(section.clone()),
        source: Cell::new(NetworkConfigSource::Static),
        family: ipmask.family(),
        dst: ipmask.address,
        dst_prefixlen: ipmask.prefixlen,
        protocol: RTPROT_STATIC,
        protocol_set: true,
        table,
        table_set: true,
        priority,
        priority_set: true,
        ..Route::default()
    };
    route_section_verify(&mut route, None).ok()?;
    Some(Rc::new(route))
}

fn wireguard_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let ifname = &netdev.ifname;
    let w = netdev.data.wireguard_mut()?;
    let private_key_file = w.private_key_file.as_deref();
    wireguard_read_key_file(private_key_file, &mut w.private_key).map_err(|e| {
        log_link_error_errno!(
            ifname,
            e,
            "Failed to read private key from '{}', ignoring network device",
            private_key_file.unwrap_or_default()
        )
    })?;
    if key_is_null(&w.private_key) {
        w.private_key = wireguard_read_default_key_cred(ifname, filename)?;
    }

    w.peers_by_section.reverse();
    w.peers_by_section
        .retain(|section, peer| wireguard_peer_verify(ifname, section, peer).is_ok());

    for (section, peer) in &w.peers_by_section {
        let table = peer.route_table.unwrap_or(w.route_table);
        if table == 0 {
            continue;
        }
        let priority = peer.route_priority.unwrap_or(w.route_priority);
        w.routes.extend(
            peer.ipmasks
                .iter()
                .filter_map(|ipmask| wireguard_route(section, ipmask, table, priority)),
        );
    }
    Ok(())
}

fn wireguard_init() -> Wireguard {
    Wireguard {
        private_key: null_key(),
        private_key_file: None,
        port: 0,
        fwmark: 0,
        peers_by_section: IndexMap::new(),
        routes: IndexSet::new(),
        route_table: 0,
        route_priority: 0,
    }
}

pub static WIREGUARD_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "WireGuard", "WireGuardPeer"],
    init: |_| NetDevData::Wireguard(wireguard_init()),
    post_create: Some(netdev_wireguard_post_create),
    config_verify: Some(wireguard_verify),
    detach: Some(wireguard_detach),
    iftype: ARPHRD_NONE,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};
