//! `netdev/tunnel.c`: tunnels over IP.

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{config_parse_enum, config_parse_unsigned_bounded};
use sd_basic::hexdecoct::urlsafe_base64char;
use sd_basic::id128::Id128;
use sd_basic::in_addr_util::{
    in_addr_family, in_addr_from_string, in_addr_from_string_auto, in_addr_is_null, in_addr_mask,
    in_addr_prefix_from_string,
};
use sd_basic::parse_util::safe_atou;
use sd_basic::siphash24::siphash24;
use sd_basic::string_table;
use sd_netlink::linux::{
    ARPHRD_ETHER, ARPHRD_IP6GRE, ARPHRD_IPGRE, ARPHRD_SIT, ARPHRD_TUNNEL, ARPHRD_TUNNEL6, GRE_KEY,
    GRE_SEQ, IP6_TNL_F_ALLOW_LOCAL_REMOTE, IP6_TNL_F_IGN_ENCAP_LIMIT, IP6_TNL_F_RCV_DSCP_COPY,
    IP6_TNL_F_USE_ORIG_FLOWLABEL, IPV6_DEFAULT_TNL_ENCAP_LIMIT, SIT_ISATAP,
};
use sd_netlink::netlink_types_rtnl::{
    IFLA_GRE_COLLECT_METADATA, IFLA_GRE_ENCAP_DPORT, IFLA_GRE_ENCAP_SPORT, IFLA_GRE_ENCAP_TYPE,
    IFLA_GRE_ERSPAN_DIR, IFLA_GRE_ERSPAN_HWID, IFLA_GRE_ERSPAN_INDEX, IFLA_GRE_ERSPAN_VER,
    IFLA_GRE_FLAGS, IFLA_GRE_FLOWINFO, IFLA_GRE_IFLAGS, IFLA_GRE_IGNORE_DF, IFLA_GRE_IKEY,
    IFLA_GRE_LINK, IFLA_GRE_LOCAL, IFLA_GRE_OFLAGS, IFLA_GRE_OKEY, IFLA_GRE_PMTUDISC,
    IFLA_GRE_REMOTE, IFLA_GRE_TOS, IFLA_GRE_TTL, IFLA_IFNAME, IFLA_INFO_DATA,
    IFLA_IPTUN_6RD_PREFIX, IFLA_IPTUN_6RD_PREFIXLEN, IFLA_IPTUN_6RD_RELAY_PREFIX,
    IFLA_IPTUN_6RD_RELAY_PREFIXLEN, IFLA_IPTUN_COLLECT_METADATA, IFLA_IPTUN_ENCAP_DPORT,
    IFLA_IPTUN_ENCAP_LIMIT, IFLA_IPTUN_ENCAP_SPORT, IFLA_IPTUN_ENCAP_TYPE, IFLA_IPTUN_FLAGS,
    IFLA_IPTUN_FLOWINFO, IFLA_IPTUN_LINK, IFLA_IPTUN_LOCAL, IFLA_IPTUN_PMTUDISC, IFLA_IPTUN_PROTO,
    IFLA_IPTUN_REMOTE, IFLA_IPTUN_TTL, IFLA_LINKINFO, IFLA_VTI_IKEY, IFLA_VTI_LINK, IFLA_VTI_LOCAL,
    IFLA_VTI_OKEY, IFLA_VTI_REMOTE, RTM_NEWLINK,
};

use super::fou_tunnel::FooOverUdpEncapType;
use super::{
    LOOPBACK_IFINDEX, NetDevCreateType, NetDevData, NetDevVTable, config_parse_bounded,
    link_get_local_address,
};
use crate::networkd_link::link_get_by_name;
use crate::prelude::*;

const DEFAULT_IPV6_TTL: u32 = 64;
const IP6_FLOWINFO_FLOWLABEL: u32 = 0x000FFFFFu32.to_be();

const HASH_KEY: Id128 = Id128::make("74c4de12f3d94134bb3dc1a442935087");

string_table! {
    /// What is transported.
    pub enum TunnelMode {
        Any = "any",
        /// For ipip and sit.
        Ipip = "ipip",
        /// For sit.
        Ip6Ip = "ip6ip",
        /// For ip6tnl, as the next one.
        IpIp6 = "ipip6",
        Ip6Ip6 = "ip6ip6",
    }
}

impl TunnelMode {
    /// For IFLA_IPTUN_PROTO.
    fn protocol(self) -> u8 {
        match self {
            Self::Any => 0,
            Self::Ipip | Self::IpIp6 => libc::IPPROTO_IPIP as u8,
            Self::Ip6Ip | Self::Ip6Ip6 => libc::IPPROTO_IPV6 as u8,
        }
    }
}

pub struct Tunnel {
    pub encap_limit: u8,

    /// Of both addresses. AF_UNSPEC as long as it is not known.
    pub family: i32,
    /// In network byte order.
    pub ipv6_flowlabel: Option<u32>,
    pub allow_localremote: Option<bool>,
    pub gre_erspan_sequence: Option<bool>,
    pub isatap: Option<bool>,

    pub ttl: u32,
    pub tos: u32,
    pub flags: u32,

    pub key: u32,
    pub ikey: u32,
    pub okey: u32,

    pub erspan_version: u8,
    /// Of version 1.
    pub erspan_index: u32,
    /// Of version 2, as the next one.
    pub erspan_direction: u8,
    pub erspan_hwid: u16,

    /// If it is not `local`.
    pub local_type: Option<NetDevLocalAddressType>,
    pub local: Option<IpAddr>,
    pub remote: Option<IpAddr>,

    pub mode: Option<TunnelMode>,
    pub fou_encap_type: FooOverUdpEncapType,

    pub pmtudisc: Option<bool>,
    pub ignore_df: bool,
    pub copy_dscp: bool,
    pub independent: bool,
    pub fou_tunnel: bool,
    pub assign_to_loopback: bool,
    /// Also known as collect metadata mode.
    pub external: bool,

    pub encap_src_port: u16,
    pub fou_destination_port: u16,

    pub sixrd_prefix: Ipv6Addr,
    pub sixrd_prefixlen: u8,
}

pub fn config_parse_tunnel_mode(
    c: &ParseContext<'_>,
    data: &mut Option<TunnelMode>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| TunnelMode::from_string(s).map(Some))
}

fn dhcp4_pd_create_6rd_tunnel_name(link: &Link) -> Result<String> {
    if let Some(name) = &*link.dhcp4_6rd_tunnel_name.borrow() {
        // Do not change it even if the 6rd option is changed.
        return Ok(name.clone());
    }
    let lease = link.dhcp_lease.borrow().clone().ok_or(Errno::ENODATA)?;
    let sixrd = lease.get_6rd()?;
    let buf = [
        [sixrd.ipv4masklen].as_slice(),
        &lease.get_address()?.octets(),
        &[sixrd.prefixlen],
        &sixrd.prefix.octets(),
    ]
    .concat();
    let result = siphash24(buf, &HASH_KEY.bytes);
    let digits = (0..10)
        .rev()
        .map(|i| char::from(urlsafe_base64char((result >> (6 * i)) as u8)));
    let name: String = "6rd-".chars().chain(digits).collect();
    *link.dhcp4_6rd_tunnel_name.borrow_mut() = Some(name.clone());
    Ok(name)
}

/// Makes or updates the interface for the 6rd option of the DHCP lease.
pub fn dhcp4_pd_create_6rd_tunnel(
    m: &mut Manager,
    link: &Rc<Link>,
    callback: fn(&mut Manager, &mut Message, &Rc<Link>) -> Result,
) -> Result {
    let lease = link.dhcp_lease.borrow().clone().ok_or(Errno::ENODATA)?;
    let ipv4address = lease.get_address()?;
    let sixrd = lease.get_6rd()?;
    let ifname = dhcp4_pd_create_6rd_tunnel_name(link)?;
    let ifindex = link_get_by_name(m, &ifname).map_or(0, |sit| sit.ifindex);

    let rtnl = m.rtnl()?;
    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, ifindex)?;
    message.append_string(IFLA_IFNAME, &ifname)?;
    message.open_container(IFLA_LINKINFO)?;
    message.open_container_union(IFLA_INFO_DATA, "sit")?;
    message.append_in_addr(IFLA_IPTUN_LOCAL, ipv4address.into())?;
    message.append_u8(IFLA_IPTUN_TTL, 64)?;
    message.append_in_addr(IFLA_IPTUN_6RD_PREFIX, sixrd.prefix.into())?;
    message.append_u16(IFLA_IPTUN_6RD_PREFIXLEN, sixrd.prefixlen.into())?;
    if let IpAddr::V4(relay_prefix) = in_addr_mask(ipv4address.into(), sixrd.ipv4masklen) {
        message.append_u32(
            IFLA_IPTUN_6RD_RELAY_PREFIX,
            u32::from_ne_bytes(relay_prefix.octets()),
        )?;
    }
    message.append_u16(IFLA_IPTUN_6RD_RELAY_PREFIXLEN, sixrd.ipv4masklen.into())?;
    message.close_container()?;
    message.close_container()?;

    let link = Rc::clone(link);
    rtnl.call_async(
        &mut message,
        Rc::new(move |m, message| callback(m, message, &link)),
        0,
        "",
    )
    .map(drop)
}

/// The null address if none was configured.
fn tunnel_get_local_address(m: &Manager, t: &Tunnel, link: Option<&Rc<Link>>) -> Result<IpAddr> {
    match t.local_type {
        None => Ok(t.address_or_null(t.local)),
        Some(address_type) => link_get_local_address(m, link.ok_or(Errno::ENXIO)?, address_type),
    }
}

impl Tunnel {
    fn address_or_null(&self, a: Option<IpAddr>) -> IpAddr {
        let null = if self.family == AF_INET6 {
            Ipv6Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::UNSPECIFIED.into()
        };
        a.unwrap_or(null)
    }

    fn append_link(
        &self,
        message: &mut Message,
        attribute: u16,
        link: Option<&Rc<Link>>,
    ) -> Result {
        match link {
            Some(link) => message.append_u32(attribute, link.ifindex as u32),
            None if self.assign_to_loopback => message.append_u32(attribute, LOOPBACK_IFINDEX),
            None => Ok(()),
        }
    }

    fn append_addresses(
        &self,
        message: &mut Message,
        (local_attribute, remote_attribute): (u16, u16),
        m: &Manager,
        netdev: &NetDev,
        link: Option<&Rc<Link>>,
    ) -> Result {
        let local = tunnel_get_local_address(m, self, link)
            .map_err(|e| log_link_error_errno!(netdev, e, "Could not find local address"))?;
        message.append_in_addr(local_attribute, local)?;
        message.append_in_addr(remote_attribute, self.address_or_null(self.remote))
    }

    /// Keys for both directions, with the flags of GRE that say whether there are any.
    fn keys(&self) -> [(u32, u16); 2] {
        [self.ikey, self.okey].map(|own| match if own != 0 { own } else { self.key } {
            0 => (0, 0),
            key => (key.to_be(), GRE_KEY),
        })
    }

    fn append_gre_keys(&self, message: &mut Message, more_flags: u16) -> Result {
        let [(ikey, iflags), (okey, oflags)] = self.keys();
        message.append_u32(IFLA_GRE_IKEY, ikey)?;
        message.append_u32(IFLA_GRE_OKEY, okey)?;
        message.append_u16(IFLA_GRE_IFLAGS, iflags | more_flags)?;
        message.append_u16(IFLA_GRE_OFLAGS, oflags | more_flags)
    }

    fn append_fou(&self, message: &mut Message, encap_type: u16, sport: u16, dport: u16) -> Result {
        if !self.fou_tunnel {
            return Ok(());
        }
        message.append_u16(encap_type, self.fou_encap_type.number().into())?;
        message.append_u16(sport, self.encap_src_port.to_be())?;
        message.append_u16(dport, self.fou_destination_port.to_be())
    }

    /// Verified to be set.
    fn pmtudisc(&self) -> u8 {
        self.pmtudisc.unwrap_or(true).into()
    }
}

fn netdev_ipip_sit_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let t = netdev.tunnel()?;
    if let Some(mode) = t.mode {
        message.append_u8(IFLA_IPTUN_PROTO, mode.protocol())?;
    }
    if t.external {
        // Nothing else must be set in this mode.
        return message.append_flag(IFLA_IPTUN_COLLECT_METADATA);
    }

    t.append_link(message, IFLA_IPTUN_LINK, link)?;
    t.append_addresses(
        message,
        (IFLA_IPTUN_LOCAL, IFLA_IPTUN_REMOTE),
        m,
        netdev,
        link,
    )?;
    message.append_u8(IFLA_IPTUN_TTL, t.ttl as u8)?;
    message.append_u8(IFLA_IPTUN_PMTUDISC, t.pmtudisc())?;
    t.append_fou(
        message,
        IFLA_IPTUN_ENCAP_TYPE,
        IFLA_IPTUN_ENCAP_SPORT,
        IFLA_IPTUN_ENCAP_DPORT,
    )?;

    if netdev.kind == NetDevKind::Sit {
        if t.sixrd_prefixlen > 0 {
            message.append_in_addr(IFLA_IPTUN_6RD_PREFIX, t.sixrd_prefix.into())?;
            message.append_u16(IFLA_IPTUN_6RD_PREFIXLEN, t.sixrd_prefixlen.into())?;
        }
        if let Some(isatap) = t.isatap {
            message.append_u16(IFLA_IPTUN_FLAGS, if isatap { SIT_ISATAP } else { 0 })?;
        }
    }
    Ok(())
}

fn netdev_gre_erspan_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let t = netdev.tunnel()?;
    if t.external {
        // Nothing else must be set in this mode.
        return message.append_flag(IFLA_GRE_COLLECT_METADATA);
    }

    t.append_link(message, IFLA_GRE_LINK, link)?;
    if netdev.kind == NetDevKind::Erspan {
        message.append_u8(IFLA_GRE_ERSPAN_VER, t.erspan_version)?;
        match t.erspan_version {
            1 => message.append_u32(IFLA_GRE_ERSPAN_INDEX, t.erspan_index)?,
            2 => {
                message.append_u8(IFLA_GRE_ERSPAN_DIR, t.erspan_direction)?;
                message.append_u16(IFLA_GRE_ERSPAN_HWID, t.erspan_hwid)?;
            }
            _ => {}
        }
    }

    t.append_addresses(message, (IFLA_GRE_LOCAL, IFLA_GRE_REMOTE), m, netdev, link)?;
    message.append_u8(IFLA_GRE_TTL, t.ttl as u8)?;
    message.append_u8(IFLA_GRE_TOS, t.tos as u8)?;
    message.append_u8(IFLA_GRE_PMTUDISC, t.pmtudisc())?;
    message.append_u8(IFLA_GRE_IGNORE_DF, t.ignore_df.into())?;
    t.append_gre_keys(
        message,
        if t.gre_erspan_sequence == Some(true) {
            GRE_SEQ
        } else {
            0
        },
    )?;
    t.append_fou(
        message,
        IFLA_GRE_ENCAP_TYPE,
        IFLA_GRE_ENCAP_SPORT,
        IFLA_GRE_ENCAP_DPORT,
    )
}

fn netdev_ip6gre_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let t = netdev.tunnel()?;
    if t.external {
        // Nothing else must be set in this mode.
        return message.append_flag(IFLA_GRE_COLLECT_METADATA);
    }

    t.append_link(message, IFLA_GRE_LINK, link)?;
    t.append_addresses(message, (IFLA_GRE_LOCAL, IFLA_GRE_REMOTE), m, netdev, link)?;
    message.append_u8(IFLA_GRE_TTL, t.ttl as u8)?;
    if let Some(label) = t.ipv6_flowlabel {
        message.append_u32(IFLA_GRE_FLOWINFO, label)?;
    }
    message.append_u32(IFLA_GRE_FLAGS, t.flags)?;
    t.append_gre_keys(message, 0)
}

fn netdev_vti_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let t = netdev.tunnel()?;
    t.append_link(message, IFLA_VTI_LINK, link)?;
    // Unlike for GRE, Key= takes precedence.
    let [ikey, okey] = if t.key != 0 {
        [t.key; 2]
    } else {
        [t.ikey, t.okey]
    };
    message.append_u32(IFLA_VTI_IKEY, ikey.to_be())?;
    message.append_u32(IFLA_VTI_OKEY, okey.to_be())?;
    t.append_addresses(message, (IFLA_VTI_LOCAL, IFLA_VTI_REMOTE), m, netdev, link)
}

fn netdev_ip6tnl_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let t = netdev.tunnel()?;
    if let Some(mode) = t.mode {
        message.append_u8(IFLA_IPTUN_PROTO, mode.protocol())?;
    }
    if t.external {
        // Nothing else must be set in this mode.
        return message.append_flag(IFLA_IPTUN_COLLECT_METADATA);
    }

    t.append_link(message, IFLA_IPTUN_LINK, link)?;
    t.append_addresses(
        message,
        (IFLA_IPTUN_LOCAL, IFLA_IPTUN_REMOTE),
        m,
        netdev,
        link,
    )?;
    message.append_u8(IFLA_IPTUN_TTL, t.ttl as u8)?;
    if let Some(label) = t.ipv6_flowlabel {
        message.append_u32(IFLA_IPTUN_FLOWINFO, label)?;
    }

    let mut flags = t.flags;
    if t.copy_dscp {
        flags |= IP6_TNL_F_RCV_DSCP_COPY;
    }
    if t.allow_localremote == Some(true) {
        flags |= IP6_TNL_F_ALLOW_LOCAL_REMOTE;
    }
    message.append_u32(IFLA_IPTUN_FLAGS, flags)?;

    if t.encap_limit != 0 {
        message.append_u8(IFLA_IPTUN_ENCAP_LIMIT, t.encap_limit)?;
    }
    Ok(())
}

fn netdev_tunnel_is_ready_to_create(m: &Manager, netdev: &NetDev, link: Option<&Rc<Link>>) -> bool {
    netdev
        .tunnel()
        .is_ok_and(|t| t.independent || tunnel_get_local_address(m, t, link).is_ok())
}

fn netdev_tunnel_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    use NetDevKind::*;
    let (kind, ifname) = (netdev.kind, &netdev.ifname);
    let t = netdev.data.tunnel_mut()?;
    macro_rules! refuse {
        ($level:expr, $($arg:tt)+) => { return Err(log_netdev_synthetic!(ifname, $level, Errno::EINVAL, $($arg)+)) };
    }

    if t.external {
        if matches!(kind, Vti | Vti6) {
            log_link_debug!(
                ifname,
                "vti/vti6 tunnel do not support external mode, ignoring."
            );
        } else {
            // Such a tunnel requires neither an underlying interface nor any of the settings checked below.
            t.independent = true;
            return Ok(());
        }
    }

    let (family, name, end) = match kind {
        Vti6 | Ip6Tnl | Ip6Gre | Ip6Gretap => (AF_INET6, "IPv6", ','),
        _ => (AF_INET, "IPv4", '.'),
    };
    if t.family != AF_UNSPEC && t.family != family {
        refuse!(
            LOG_ERR,
            "{kind} tunnel without a local/remote {name} address configured in {filename}, ignoring{end}"
        );
    }
    t.family = family;

    if t.fou_tunnel && t.fou_destination_port == 0 {
        refuse!(
            LOG_ERR,
            "FooOverUDP missing port configured in {filename}. Ignoring"
        );
    }

    if t.assign_to_loopback {
        t.independent = true;
    }
    if let Some(address_type) = t.local_type.filter(|_| t.independent) {
        refuse!(
            LOG_ERR,
            "The local address cannot be '{address_type}' when Independent= or AssignToLoopback= is enabled, ignoring."
        );
    }

    if t.pmtudisc == Some(true) && t.ignore_df {
        refuse!(
            LOG_ERR,
            "IgnoreDontFragment= cannot be enabled when DiscoverPathMTU= is enabled"
        );
    }
    t.pmtudisc.get_or_insert(!t.ignore_df);

    if let Some(mode) = t.mode {
        use TunnelMode as M;
        let supported: &[M] = match kind {
            Ipip => &[M::Any, M::Ipip],
            Sit => &[M::Any, M::Ipip, M::Ip6Ip],
            Ip6Tnl => &[M::Any, M::IpIp6, M::Ip6Ip6],
            _ => refuse!(
                LOG_WARNING,
                "{kind} tunnel does not support Mode= setting, ignoring: {mode}"
            ),
        };
        if !supported.contains(&mode) {
            refuse!(
                LOG_WARNING,
                "Specified unsupported tunnel mode {mode}, ignoring."
            );
        }
    }
    Ok(())
}

fn tunnel_needs_reconfigure(netdev: &NetDev, address_type: NetDevLocalAddressType) -> bool {
    netdev
        .tunnel()
        .is_ok_and(|t| t.local_type == Some(address_type))
}

fn unset_local(t: &mut Tunnel) {
    t.local = None;
    t.local_type = None;
    if t.remote.is_none() {
        t.family = AF_UNSPEC;
    }
}

fn unset_remote(t: &mut Tunnel) {
    t.remote = None;
    if t.local_type.is_none() && t.local.is_none() {
        t.family = AF_UNSPEC;
    }
}

/// `None` if the address is invalid.
fn parse_tunnel_address(c: &ParseContext<'_>) -> Option<IpAddr> {
    let rvalue = c.rvalue;
    in_addr_from_string_auto(rvalue)
        .map_err(|e| {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Tunnel address \"{rvalue}\" invalid, ignoring assignment"
            )
        })
        .ok()
}

fn check_tunnel_family(c: &ParseContext<'_>, t: &Tunnel, family: i32) -> bool {
    let matches = t.family == AF_UNSPEC || t.family == family;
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

pub fn config_parse_tunnel_local_address(c: &ParseContext<'_>, t: &mut Tunnel) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() || rvalue == "any" {
        unset_local(t);
        return Ok(false);
    }

    let address_type = NetDevLocalAddressType::from_string(rvalue);
    let (family, address) = match address_type {
        Some(address_type) => (address_type.family(), None),
        None => {
            let Some(a) = parse_tunnel_address(c) else {
                return Ok(false);
            };
            if in_addr_is_null(a) {
                unset_local(t);
                return Ok(false);
            }
            (in_addr_family(a), Some(a))
        }
    };
    if check_tunnel_family(c, t, family) {
        t.family = family;
        t.local = address;
        t.local_type = address_type;
    }
    Ok(false)
}

pub fn config_parse_tunnel_remote_address(c: &ParseContext<'_>, t: &mut Tunnel) -> Result<bool> {
    if c.rvalue.is_empty() || c.rvalue == "any" {
        unset_remote(t);
        return Ok(false);
    }
    let Some(a) = parse_tunnel_address(c) else {
        return Ok(false);
    };
    if in_addr_is_null(a) {
        unset_remote(t);
    } else if check_tunnel_family(c, t, in_addr_family(a)) {
        t.family = in_addr_family(a);
        t.remote = Some(a);
    }
    Ok(false)
}

/// A number, or an IPv4 address that stands for one.
pub fn config_parse_tunnel_key(c: &ParseContext<'_>, key: &mut u32) -> Result<bool> {
    let k = match in_addr_from_string(AF_INET, c.rvalue) {
        Ok(IpAddr::V4(a)) => Ok(a.to_bits()),
        _ => safe_atou(c.rvalue),
    };
    match k {
        Ok(k) => *key = k,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse tunnel key ignoring assignment: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_ipv6_flowlabel(c: &ParseContext<'_>, t: &mut Tunnel) -> Result<bool> {
    if c.rvalue == "inherit" {
        t.ipv6_flowlabel = Some(IP6_FLOWINFO_FLOWLABEL);
        t.flags |= IP6_TNL_F_USE_ORIG_FLOWLABEL;
        return Ok(false);
    }
    let mut k = 0;
    if config_parse_unsigned_bounded(c, 0, 0xFFFFF, true, &mut k)? {
        t.ipv6_flowlabel = Some(k.to_be() & IP6_FLOWINFO_FLOWLABEL);
        t.flags &= !IP6_TNL_F_USE_ORIG_FLOWLABEL;
    }
    Ok(false)
}

pub fn config_parse_encap_limit(c: &ParseContext<'_>, t: &mut Tunnel) -> Result<bool> {
    if c.rvalue == "none" {
        t.encap_limit = 0;
        t.flags |= IP6_TNL_F_IGN_ENCAP_LIMIT;
    } else if config_parse_bounded(c, 0, u8::MAX, &mut t.encap_limit)? {
        t.flags &= !IP6_TNL_F_IGN_ENCAP_LIMIT;
    }
    Ok(false)
}

pub fn config_parse_6rd_prefix(c: &ParseContext<'_>, t: &mut Tunnel) -> Result<bool> {
    let rvalue = c.rvalue;
    match in_addr_prefix_from_string(rvalue, AF_INET6) {
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse 6rd prefix \"{rvalue}\", ignoring"
            );
        }
        Ok(p) if p.prefixlen == 0 => {
            conf_log!(
                c,
                LOG_WARNING,
                "6rd prefix length of \"{rvalue}\" must be greater than zero, ignoring"
            );
        }
        Ok(p) => {
            if let IpAddr::V6(prefix) = p.address {
                t.sixrd_prefix = prefix;
                t.sixrd_prefixlen = p.prefixlen;
            }
        }
    }
    Ok(false)
}

pub fn config_parse_erspan_version(c: &ParseContext<'_>, version: &mut u8) -> Result<bool> {
    if c.rvalue.is_empty() {
        *version = 1;
        return Ok(false);
    }
    config_parse_bounded(c, 0, 2, version)
}

pub fn config_parse_erspan_index(c: &ParseContext<'_>, index: &mut u32) -> Result<bool> {
    if c.rvalue.is_empty() {
        *index = 0;
        return Ok(false);
    }
    config_parse_bounded(c, 0, 0x100000 - 1, index)
}

pub fn config_parse_erspan_direction(c: &ParseContext<'_>, direction: &mut u8) -> Result<bool> {
    match c.rvalue {
        "" | "ingress" => *direction = 0,
        "egress" => *direction = 1,
        rvalue => conf_log!(
            c,
            LOG_WARNING,
            "Invalid erspan direction \"{rvalue}\", which must be \"ingress\" or \"egress\", ignoring."
        ),
    }
    Ok(false)
}

pub fn config_parse_erspan_hwid(c: &ParseContext<'_>, hwid: &mut u16) -> Result<bool> {
    if c.rvalue.is_empty() {
        *hwid = 0;
        return Ok(false);
    }
    config_parse_bounded(c, 0, 63, hwid)
}

fn netdev_tunnel_init(kind: NetDevKind) -> NetDevData {
    let over_ipv6 = matches!(
        kind,
        NetDevKind::Ip6Gre | NetDevKind::Ip6Gretap | NetDevKind::Ip6Tnl
    );
    NetDevData::Tunnel(Tunnel {
        encap_limit: IPV6_DEFAULT_TNL_ENCAP_LIMIT,
        family: AF_UNSPEC,
        ipv6_flowlabel: None,
        allow_localremote: None,
        gre_erspan_sequence: None,
        isatap: None,
        ttl: if over_ipv6 { DEFAULT_IPV6_TTL } else { 0 },
        tos: 0,
        flags: 0,
        key: 0,
        ikey: 0,
        okey: 0,
        erspan_version: 1,
        erspan_index: 0,
        erspan_direction: 0,
        erspan_hwid: 0,
        local_type: None,
        local: None,
        remote: None,
        mode: None,
        fou_encap_type: FooOverUdpEncapType::Direct,
        pmtudisc: None,
        ignore_df: false,
        copy_dscp: false,
        independent: false,
        fou_tunnel: false,
        assign_to_loopback: false,
        external: false,
        encap_src_port: 0,
        fou_destination_port: 0,
        sixrd_prefix: Ipv6Addr::UNSPECIFIED,
        sixrd_prefixlen: 0,
    })
}

const TUNNEL: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Tunnel"],
    init: netdev_tunnel_init,
    create_type: NetDevCreateType::Stacked,
    is_ready_to_create: Some(netdev_tunnel_is_ready_to_create),
    config_verify: Some(netdev_tunnel_verify),
    needs_reconfigure: Some(tunnel_needs_reconfigure),
    ..NetDevVTable::DEFAULT
};

/// Those that transport ethernet frames.
const TAP_TUNNEL: NetDevVTable = NetDevVTable {
    can_set_mac: Some(|_| true),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..TUNNEL
};

pub static IPIP_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_ipip_sit_fill_message_create),
    iftype: ARPHRD_TUNNEL,
    ..TUNNEL
};

pub static SIT_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_ipip_sit_fill_message_create),
    iftype: ARPHRD_SIT,
    ..TUNNEL
};

pub static VTI_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_vti_fill_message_create),
    iftype: ARPHRD_TUNNEL,
    ..TUNNEL
};

pub static VTI6_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_vti_fill_message_create),
    iftype: ARPHRD_TUNNEL6,
    ..TUNNEL
};

pub static GRE_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_gre_erspan_fill_message_create),
    iftype: ARPHRD_IPGRE,
    ..TUNNEL
};

pub static GRETAP_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_gre_erspan_fill_message_create),
    ..TAP_TUNNEL
};

pub static IP6GRE_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_ip6gre_fill_message_create),
    iftype: ARPHRD_IP6GRE,
    ..TUNNEL
};

pub static IP6GRETAP_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_ip6gre_fill_message_create),
    ..TAP_TUNNEL
};

pub static IP6TNL_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_ip6tnl_fill_message_create),
    iftype: ARPHRD_TUNNEL6,
    ..TUNNEL
};

pub static ERSPAN_VTABLE: NetDevVTable = NetDevVTable {
    fill_message_create: Some(netdev_gre_erspan_fill_message_create),
    ..TAP_TUNNEL
};
