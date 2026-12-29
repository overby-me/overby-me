//! `netdev/l2tp-tunnel.c`: a tunnel, which is no interface, with sessions, which are.

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::{
    in_addr_family, in_addr_from_string_auto, in_addr_is_null, in_addr_to_string,
};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid, ifname_valid_full};
use sd_basic::string_table;
use sd_netlink::linux::{
    ARPHRD_ETHER, L2TP_CMD_SESSION_CREATE, L2TP_CMD_TUNNEL_CREATE, L2TP_ENCAPTYPE_IP,
    L2TP_ENCAPTYPE_UDP, L2TP_L2SPECTYPE_DEFAULT, L2TP_L2SPECTYPE_NONE, L2TP_PWTYPE_ETH,
};
use sd_netlink::netlink_types_genl::{
    L2TP_ATTR_CONN_ID, L2TP_ATTR_ENCAP_TYPE, L2TP_ATTR_IFNAME, L2TP_ATTR_IP_DADDR,
    L2TP_ATTR_IP_SADDR, L2TP_ATTR_IP6_DADDR, L2TP_ATTR_IP6_SADDR, L2TP_ATTR_L2SPEC_LEN,
    L2TP_ATTR_L2SPEC_TYPE, L2TP_ATTR_PEER_CONN_ID, L2TP_ATTR_PEER_SESSION_ID,
    L2TP_ATTR_PROTO_VERSION, L2TP_ATTR_PW_TYPE, L2TP_ATTR_SESSION_ID, L2TP_ATTR_UDP_CSUM,
    L2TP_ATTR_UDP_DPORT, L2TP_ATTR_UDP_SPORT, L2TP_ATTR_UDP_ZERO_CSUM6_RX,
    L2TP_ATTR_UDP_ZERO_CSUM6_TX, L2TP_GENL_NAME,
};

use super::{
    NetDevData, NetDevVTable, config_parse_bounded, log_unexpected_name, manager_genl,
    netdev_attach_name, netdev_call_async, netdev_detach_name, netdev_enter_failed,
    netdev_enter_ready, netdev_is_managed,
};
use crate::networkd_address::{Address, address_is_ready, link_get_address, manager_get_address};
use crate::networkd_link::{link_get_by_name, link_is_ready_to_configure};
use crate::networkd_route_util::{link_address_is_reachable, manager_address_is_reachable};
use crate::prelude::*;

string_table! {
    pub enum L2tpL2specType {
        None = "none",
        Default = "default",
    }
}

string_table! {
    pub enum L2tpEncapType {
        Udp = "udp",
        Ip = "ip",
    }
}

string_table! {
    /// Which local address to use if none is specified.
    pub enum L2tpLocalAddressType {
        Auto = "auto",
        /// Without a lifetime.
        Static = "static",
        Dynamic = "dynamic",
    }
}

impl L2tpLocalAddressType {
    fn accepts(self, a: &Address) -> bool {
        let permanent = a.flags.get() & libc::IFA_F_PERMANENT != 0;
        match self {
            Self::Auto => true,
            Self::Static => permanent,
            Self::Dynamic => !permanent,
        }
    }
}

pub struct L2tpSession {
    /// Something in the section could not be parsed, so that it is not used.
    invalid: bool,
    pub name: Option<String>,
    pub ifindex: Cell<i32>,
    pub session_id: u32,
    pub peer_session_id: u32,
    pub l2tp_l2spec_type: L2tpL2specType,
}

impl L2tpSession {
    /// Verified to be there.
    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or_default()
    }
}

pub struct L2tpTunnel {
    pub l2tp_udp_sport: u16,
    pub l2tp_udp_dport: u16,

    pub tunnel_id: u32,
    pub peer_tunnel_id: u32,

    pub udp_csum: bool,
    pub udp6_csum_rx: bool,
    pub udp6_csum_tx: bool,

    pub local_ifname: Option<String>,
    /// `None` if `local` is specified.
    pub local_address_type: Option<L2tpLocalAddressType>,
    pub local: Option<IpAddr>,
    pub remote: Option<IpAddr>,

    pub l2tp_encap_type: L2tpEncapType,

    pub sessions_by_section: IndexMap<ConfigSection, L2tpSession>,
}

pub(super) fn netdev_l2tp_create_message_tunnel(
    genl: &Netlink,
    t: &L2tpTunnel,
    local_address: IpAddr,
) -> Result<Message> {
    let remote = t.remote.ok_or(Errno::EINVAL)?;
    let encap_type = match t.l2tp_encap_type {
        L2tpEncapType::Ip => L2TP_ENCAPTYPE_IP,
        L2tpEncapType::Udp => L2TP_ENCAPTYPE_UDP,
    };
    let (saddr, daddr) = if remote.is_ipv4() {
        (L2TP_ATTR_IP_SADDR, L2TP_ATTR_IP_DADDR)
    } else {
        (L2TP_ATTR_IP6_SADDR, L2TP_ATTR_IP6_DADDR)
    };

    let mut message = genl.genl_message_new(L2TP_GENL_NAME, L2TP_CMD_TUNNEL_CREATE)?;
    message.append_u32(L2TP_ATTR_CONN_ID, t.tunnel_id)?;
    message.append_u32(L2TP_ATTR_PEER_CONN_ID, t.peer_tunnel_id)?;
    message.append_u8(L2TP_ATTR_PROTO_VERSION, 3)?;
    message.append_u16(L2TP_ATTR_ENCAP_TYPE, encap_type)?;
    message.append_in_addr(saddr, local_address)?;
    message.append_in_addr(daddr, remote)?;

    if t.l2tp_encap_type == L2tpEncapType::Udp {
        message.append_u16(L2TP_ATTR_UDP_SPORT, t.l2tp_udp_sport)?;
        message.append_u16(L2TP_ATTR_UDP_DPORT, t.l2tp_udp_dport)?;
        if t.udp_csum {
            message.append_u8(L2TP_ATTR_UDP_CSUM, 1)?;
        }
        if t.udp6_csum_tx {
            message.append_flag(L2TP_ATTR_UDP_ZERO_CSUM6_TX)?;
        }
        if t.udp6_csum_rx {
            message.append_flag(L2TP_ATTR_UDP_ZERO_CSUM6_RX)?;
        }
    }
    Ok(message)
}

pub(super) fn netdev_l2tp_create_message_session(
    genl: &Netlink,
    t: &L2tpTunnel,
    session: &L2tpSession,
) -> Result<Message> {
    let (l2_spec_type, l2_spec_len) = match session.l2tp_l2spec_type {
        L2tpL2specType::None => (L2TP_L2SPECTYPE_NONE, 0),
        L2tpL2specType::Default => (L2TP_L2SPECTYPE_DEFAULT, 4),
    };
    let mut message = genl.genl_message_new(L2TP_GENL_NAME, L2TP_CMD_SESSION_CREATE)?;
    message.append_u32(L2TP_ATTR_CONN_ID, t.tunnel_id)?;
    message.append_u32(L2TP_ATTR_PEER_CONN_ID, t.peer_tunnel_id)?;
    message.append_u32(L2TP_ATTR_SESSION_ID, session.session_id)?;
    message.append_u32(L2TP_ATTR_PEER_SESSION_ID, session.peer_session_id)?;
    message.append_u16(L2TP_ATTR_PW_TYPE, L2TP_PWTYPE_ETH)?;
    message.append_u8(L2TP_ATTR_L2SPEC_TYPE, l2_spec_type)?;
    message.append_u8(L2TP_ATTR_L2SPEC_LEN, l2_spec_len)?;
    message.append_string(L2TP_ATTR_IFNAME, session.name())?;
    Ok(message)
}

fn link_get_l2tp_local_address(link: &Link, t: &L2tpTunnel) -> Result<IpAddr> {
    let family = t.remote.map(in_addr_family);
    let accepts = |a: &Address| {
        t.local_address_type
            .is_none_or(|address_type| address_type.accepts(a))
    };
    let addresses = link.addresses_set.borrow();
    addresses
        .iter()
        .find(|a| {
            address_is_ready(link, a)
                && Some(a.family) == family
                && a.in_addr_peer.get().is_none_or(in_addr_is_null)
                && accepts(a)
        })
        .map(|a| a.in_addr)
        .ok_or(Errno::ENOENT)
}

fn l2tp_get_local_address(m: &Manager, t: &L2tpTunnel) -> Result<IpAddr> {
    let remote = t.remote.ok_or(Errno::EINVAL)?;
    let link = match &t.local_ifname {
        Some(name) => Some(link_get_by_name(m, name)?),
        None => None,
    };
    if link
        .as_ref()
        .is_some_and(|link| !link_is_ready_to_configure(m, link, false))
    {
        return Err(Errno::EBUSY);
    }

    let reachable_from = match &link {
        _ if !m.manage_foreign_routes => None,
        Some(link) => link_address_is_reachable(m, link, remote, t.local)?,
        None => manager_address_is_reachable(m, remote, t.local)?.map(|(_, a)| a),
    };

    if let Some(local) = t.local {
        if let Some(a) = reachable_from {
            return Ok(a.in_addr);
        }
        let (link, a) = match link {
            Some(link) => {
                let a = link_get_address(&link, local);
                (link, a)
            }
            None => manager_get_address(m, local)
                .map(|(link, a)| (link, Some(a)))
                .ok_or(Errno::ENOENT)?,
        };
        let a = a.ok_or(Errno::ENOENT)?;
        return if address_is_ready(&link, &a) {
            Ok(a.in_addr)
        } else {
            Err(Errno::EBUSY)
        };
    }

    if let Some(a) = reachable_from {
        let accepts = t
            .local_address_type
            .is_none_or(|address_type| address_type.accepts(&a));
        return if accepts {
            Ok(a.in_addr)
        } else {
            Err(Errno::EINVAL)
        };
    }

    if let Some(link) = link {
        return link_get_l2tp_local_address(&link, t);
    }
    m.links()
        .iter()
        .filter(|link| link_is_ready_to_configure(m, link, false))
        .find_map(|link| link_get_l2tp_local_address(link, t).ok())
        .ok_or(Errno::ENOENT)
}

fn l2tp_create_session_handler(message: &Message, netdev: &NetDev, name: &str) {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            log_link_info!(
                netdev,
                "L2TP session {name} exists, using existing without changing its parameters"
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "L2TP session {name} could not be created");
            return;
        }
    }
    log_link_debug!(netdev, "L2TP session {name} created");
}

fn l2tp_create_session(m: &mut Manager, netdev: &Rc<NetDev>, session: &L2tpSession) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let genl = manager_genl(m)?;
    let mut message = netdev_l2tp_create_message_session(&genl, netdev.l2tp()?, session)
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to create netlink message"))?;
    let name = session.name().to_string();
    netdev_call_async(&genl, &mut message, netdev, move |_, message, netdev| {
        l2tp_create_session_handler(message, netdev, &name);
    })
    .map_err(|e| {
        log_link_error_errno!(
            netdev,
            e,
            "Failed to create L2TP session {}",
            session.name()
        )
    })
}

fn l2tp_create_tunnel_handler(m: &mut Manager, message: &mut Message, netdev: &Rc<NetDev>) {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            log_link_info!(
                netdev,
                "netdev exists, using existing without changing its parameters"
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "netdev could not be created");
            netdev_enter_failed(netdev);
            return;
        }
    }
    log_link_debug!(netdev, "L2TP tunnel is created");

    for session in netdev
        .l2tp()
        .into_iter()
        .flat_map(|t| t.sessions_by_section.values())
    {
        let _ = l2tp_create_session(m, netdev, session);
    }
}

fn l2tp_create_tunnel(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let t = netdev.l2tp()?;
    let local_address = l2tp_get_local_address(m, t).inspect_err(|r| {
        log_link_error_errno_field!(netdev, r, "Could not find local address.");
    })?;
    if t.local_address_type.is_some() {
        log_link_debug!(
            netdev,
            "Local address {} acquired.",
            in_addr_to_string(local_address)
        );
    }

    let genl = manager_genl(m)?;
    let mut message = netdev_l2tp_create_message_tunnel(&genl, t, local_address)
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to create netlink message"))?;
    netdev_call_async(&genl, &mut message, netdev, l2tp_create_tunnel_handler)
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to create L2TP tunnel"))
}

pub fn config_parse_l2tp_encap_type(
    c: &ParseContext<'_>,
    data: &mut L2tpEncapType,
) -> Result<bool> {
    config_parse_enum(c, data, L2tpEncapType::from_string)
}

/// Whether the address can be used together with the other one.
fn check_family(c: &ParseContext<'_>, a: IpAddr, other: Option<IpAddr>) -> bool {
    let matches = other.is_none_or(|other| in_addr_family(other) == in_addr_family(a));
    if !matches {
        conf_log!(
            c,
            LOG_WARNING,
            "Address family does not match the previous assignment, ignoring assignment: {}",
            c.rvalue
        );
    }
    matches
}

/// An address or a type of one, optionally with `@` and the name of an interface.
pub fn config_parse_l2tp_tunnel_local_address(
    c: &ParseContext<'_>,
    t: &mut L2tpTunnel,
) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    if rvalue.is_empty() {
        t.local_ifname = None;
        t.local_address_type = Some(L2tpLocalAddressType::Auto);
        t.local = None;
        return Ok(false);
    }

    let mut p = Some(rvalue);
    let Some(addr_or_type) = extract_first_word(&mut p, Some("@"), ExtractFlags::empty())? else {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid L2TP Tunnel address specified in {lvalue}=, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    };
    let ifname = p.filter(|p| !p.is_empty());
    if ifname.is_some_and(|p| !ifname_valid_full(p, IfnameValidFlags::ALTERNATIVE)) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid interface name specified in {lvalue}=, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    }

    let address_type = L2tpLocalAddressType::from_string(&addr_or_type);
    let local = if address_type.is_some() {
        None
    } else {
        match in_addr_from_string_auto(&addr_or_type) {
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid L2TP Tunnel local address \"{addr_or_type}\" specified, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
            Ok(a) if in_addr_is_null(a) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "L2TP Tunnel local address cannot be null, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
            Ok(a) if !check_family(c, a, t.remote.or(t.local)) => return Ok(false),
            Ok(a) => Some(a),
        }
    };
    t.local_ifname = ifname.map(Into::into);
    t.local_address_type = address_type;
    t.local = local;
    Ok(false)
}

pub fn config_parse_l2tp_tunnel_remote_address(
    c: &ParseContext<'_>,
    t: &mut L2tpTunnel,
) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        t.remote = None;
        return Ok(false);
    }
    match in_addr_from_string_auto(rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Invalid L2TP Tunnel remote address specified, ignoring assignment: {rvalue}"
            );
        }
        Ok(a) if in_addr_is_null(a) => {
            conf_log!(
                c,
                LOG_WARNING,
                "L2TP Tunnel remote address cannot be null, ignoring assignment: {rvalue}"
            );
        }
        Ok(a) if check_family(c, a, t.local.or(t.remote)) => t.remote = Some(a),
        Ok(_) => {}
    }
    Ok(false)
}

pub fn config_parse_l2tp_tunnel_id(c: &ParseContext<'_>, id: &mut u32) -> Result<bool> {
    config_parse_bounded(c, 1, u32::MAX, id)
}

/// If `parse` returns `false`, which it explained then, the whole section is not used.
fn parse_in_session(
    c: &ParseContext<'_>,
    t: &mut L2tpTunnel,
    parse: impl FnOnce(&ParseContext<'_>, &mut L2tpSession) -> Result<bool>,
) -> Result<bool> {
    let section = ConfigSection::new(c.filename, c.section_line);
    let session = t
        .sessions_by_section
        .entry(section)
        .or_insert_with(|| L2tpSession {
            invalid: false,
            name: None,
            ifindex: Cell::new(0),
            session_id: 0,
            peer_session_id: 0,
            l2tp_l2spec_type: L2tpL2specType::Default,
        });
    if !parse(c, session)? {
        session.invalid = true;
    }
    Ok(false)
}

pub fn config_parse_l2tp_session_id(c: &ParseContext<'_>, t: &mut L2tpTunnel) -> Result<bool> {
    parse_in_session(c, t, |c, session| {
        let id = if c.lvalue == "SessionId" {
            &mut session.session_id
        } else {
            &mut session.peer_session_id
        };
        config_parse_bounded(c, 1, u32::MAX, id)
    })
}

pub fn config_parse_l2tp_session_l2spec(c: &ParseContext<'_>, t: &mut L2tpTunnel) -> Result<bool> {
    parse_in_session(c, t, |c, session| {
        let Some(spec) = L2tpL2specType::from_string(c.rvalue) else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Failed to parse layer2 specific header type. Ignoring assignment: {}",
                c.rvalue
            );
            return Ok(false);
        };
        session.l2tp_l2spec_type = spec;
        Ok(true)
    })
}

pub fn config_parse_l2tp_session_name(c: &ParseContext<'_>, t: &mut L2tpTunnel) -> Result<bool> {
    parse_in_session(c, t, |c, session| {
        if !ifname_valid(c.rvalue) {
            conf_log!(
                c,
                LOG_WARNING,
                "Failed to parse L2TP tunnel session name. Ignoring assignment: {}",
                c.rvalue
            );
            return Ok(false);
        }
        session.name = Some(c.rvalue.into());
        Ok(true)
    })
}

/// Whether the session can be used.
fn l2tp_session_verify(
    section: &ConfigSection,
    session: &L2tpSession,
    ifname: &str,
    names: &mut IndexSet<String>,
) -> bool {
    macro_rules! ignore {
        ($($arg:tt)+) => {{
            conf_log!(section, LOG_WARNING, "{} Ignoring [L2TPSession] section.", format_args!($($arg)+));
            return false
        }};
    }
    if session.invalid {
        return false;
    }
    let Some(name) = &session.name else {
        ignore!("L2TP session without name configured.")
    };
    if session.session_id == 0 || session.peer_session_id == 0 {
        ignore!("L2TP session without session IDs configured.");
    }
    if name == ifname {
        ignore!("L2TP session name {name} cannot be the same as the netdev name.");
    }
    if !names.insert(name.clone()) {
        ignore!("L2TP session name {name} is duplicated.");
    }
    true
}

fn netdev_l2tp_tunnel_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let ifname = &netdev.ifname;
    let t = netdev.data.l2tp_mut()?;
    let problem = match (t.remote, t.local) {
        (None, None) => "with invalid address family",
        (None, Some(_)) => "without a remote address",
        _ if t.tunnel_id == 0 || t.peer_tunnel_id == 0 => "without tunnel IDs",
        _ => {
            let mut names = IndexSet::new();
            t.sessions_by_section.retain(|section, session| {
                l2tp_session_verify(section, session, ifname, &mut names)
            });
            return Ok(());
        }
    };
    Err(log_netdev_synthetic!(
        ifname,
        LOG_WARNING,
        Errno::EINVAL,
        "{filename}: L2TP tunnel {problem} configured. Ignoring"
    ))
}

fn netdev_l2tp_tunnel_attach(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    netdev
        .l2tp()?
        .sessions_by_section
        .values()
        .try_for_each(|session| netdev_attach_name(m, netdev, session.name()))
}

fn netdev_l2tp_tunnel_detach(m: &mut Manager, netdev: &Rc<NetDev>) {
    for session in netdev
        .l2tp()
        .into_iter()
        .flat_map(|t| t.sessions_by_section.values())
    {
        netdev_detach_name(m, netdev, session.name());
    }
}

fn netdev_l2tp_tunnel_set_ifindex(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    name: &str,
    ifindex: i32,
) -> Result {
    let t = netdev.l2tp()?;
    let Some(session) = t
        .sessions_by_section
        .values()
        .find(|session| session.name() == name)
    else {
        return Err(log_unexpected_name(netdev, name, ifindex));
    };
    let current = session.ifindex.get();
    if current == ifindex {
        return Ok(());
    }
    if current > 0 {
        return Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EEXIST,
            "Could not set ifindex {ifindex} for session {name}, already set to {current}."
        ));
    }
    session.ifindex.set(ifindex);
    log_link_debug!(netdev, "Session {name} gained ifindex {ifindex}.");

    if t.sessions_by_section
        .values()
        .all(|session| session.ifindex.get() > 0)
    {
        netdev_enter_ready(m, netdev);
    }
    Ok(())
}

fn netdev_l2tp_tunnel_get_ifindex(netdev: &NetDev, name: &str) -> Option<i32> {
    let sessions = &netdev.l2tp().ok()?.sessions_by_section;
    sessions
        .values()
        .find(|session| session.name() == name)
        .map(|session| session.ifindex.get())
}

fn l2tp_tunnel_init() -> L2tpTunnel {
    L2tpTunnel {
        l2tp_udp_sport: 0,
        l2tp_udp_dport: 0,
        tunnel_id: 0,
        peer_tunnel_id: 0,
        udp_csum: false,
        udp6_csum_rx: true,
        udp6_csum_tx: true,
        local_ifname: None,
        local_address_type: Some(L2tpLocalAddressType::Auto),
        local: None,
        remote: None,
        l2tp_encap_type: L2tpEncapType::Udp,
        sessions_by_section: IndexMap::new(),
    }
}

pub static L2TPTNL_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "L2TP", "L2TPSession"],
    init: |_| NetDevData::L2tp(l2tp_tunnel_init()),
    create: Some(l2tp_create_tunnel),
    is_ready_to_create: Some(|m, netdev, _| {
        netdev
            .l2tp()
            .is_ok_and(|t| l2tp_get_local_address(m, t).is_ok())
    }),
    config_verify: Some(netdev_l2tp_tunnel_verify),
    attach: Some(netdev_l2tp_tunnel_attach),
    detach: Some(netdev_l2tp_tunnel_detach),
    set_ifindex: Some(netdev_l2tp_tunnel_set_ifindex),
    get_ifindex: Some(netdev_l2tp_tunnel_get_ifindex),
    iftype: ARPHRD_ETHER,
    skip_netdev_kind_check: true,
    ..NetDevVTable::DEFAULT
};
