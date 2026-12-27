//! `netlink-util.c`: common questions and requests about network interfaces.
//!
//! All functions take a connection that is opened if there is none yet.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use bitflags::bitflags;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::parse_util::parse_ifindex;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid, ifname_valid_full};
use sd_basic::strv::strv_contains;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};

use crate::netlink_message::{ALIGNTO, RTA_HDRLEN, attributes, max_size};
use crate::netlink_types_rtnl::*;
use crate::{Message, Netlink};

bitflags! {
    /// What [`rtnl_resolve_ifname_full`] tries.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ResolveInterfaceNameFlags: u32 {
        const MAIN = 1 << 0;
        const ALTERNATIVE = 1 << 1;
        /// The number of the interface in decimal.
        const NUMERIC = 1 << 2;
    }
}

/// What [`rtnl_get_link_info_full`] finds out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    pub ifindex: i32,
    pub name: String,
    pub altnames: Vec<String>,
    /// `ARPHRD_ETHER` or alike.
    pub iftype: u16,
    pub flags: u32,
    /// Of virtual interfaces, like "bridge".
    pub kind: Option<String>,
    /// These are empty if there is none.
    pub hw_addr: HwAddrData,
    pub permanent_hw_addr: HwAddrData,
}

fn get_rtnl(rtnl: &mut Option<Netlink>) -> Result<Netlink> {
    if let Some(nl) = rtnl {
        return Ok(nl.clone());
    }
    let nl = Netlink::open()?;
    *rtnl = Some(nl.clone());
    Ok(nl)
}

fn optional<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::ENODATA) => Ok(None),
        r => r.map(Some),
    }
}

fn parse_newlink_message(message: &mut Message) -> Result<LinkInfo> {
    if message.message_type() != RTM_NEWLINK {
        return Err(Errno::EPROTO);
    }
    let ifindex = message.link_get_ifindex()?;
    if ifindex <= 0 {
        return Err(Errno::EPROTO);
    }
    let altnames =
        optional(message.read_strv(IFLA_PROP_LIST, IFLA_ALT_IFNAME))?.unwrap_or_default();
    let name = message.read_string(IFLA_IFNAME)?;

    let mut kind = None;
    if message.enter_container(IFLA_LINKINFO).is_ok() {
        kind = optional(message.read_string(IFLA_INFO_KIND))?;
        message.exit_container()?;
    }
    Ok(LinkInfo {
        ifindex,
        name,
        altnames,
        iftype: message.link_get_type()?,
        flags: message.link_get_flags()?,
        kind,
        hw_addr: optional(message.read_hw_addr(IFLA_ADDRESS))?.unwrap_or_default(),
        permanent_hw_addr: optional(message.read_hw_addr(IFLA_PERM_ADDRESS))?.unwrap_or_default(),
    })
}

/// `ENODEV` if there is no such interface.
pub fn rtnl_get_link_info_full(rtnl: &mut Option<Netlink>, ifindex: i32) -> Result<LinkInfo> {
    let rtnl = get_rtnl(rtnl)?;
    let mut message = Message::new_link(&rtnl, RTM_GETLINK, ifindex)?;
    let reply = match rtnl.call(&mut message, 0) {
        Err(Errno::EINVAL) => return Err(Errno::ENODEV),
        r => r?,
    };
    let info = parse_newlink_message(&mut reply.ok_or(Errno::EPROTO)?)?;
    if info.ifindex != ifindex {
        Err(Errno::EIO)
    } else {
        Ok(info)
    }
}

/// The name and the alternative names.
pub fn rtnl_get_ifname_full(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
) -> Result<(String, Vec<String>)> {
    rtnl_get_link_info_full(rtnl, ifindex).map(|i| (i.name, i.altnames))
}

pub fn rtnl_get_ifname(rtnl: &mut Option<Netlink>, ifindex: i32) -> Result<String> {
    rtnl_get_link_info_full(rtnl, ifindex).map(|i| i.name)
}

pub fn rtnl_get_link_alternative_names(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
) -> Result<Vec<String>> {
    rtnl_get_link_info_full(rtnl, ifindex).map(|i| i.altnames)
}

pub fn rtnl_get_link_hw_addr(rtnl: &mut Option<Netlink>, ifindex: i32) -> Result<HwAddrData> {
    rtnl_get_link_info_full(rtnl, ifindex).map(|i| i.hw_addr)
}

/// Finds the interface that `name` stands for, `ENODEV` if there is none. Unlike `if_nametoindex()` this knows
/// alternative names and numbers.
pub fn rtnl_resolve_ifname_full(
    rtnl: &mut Option<Netlink>,
    flags: ResolveInterfaceNameFlags,
    name: &str,
) -> Result<LinkInfo> {
    use ResolveInterfaceNameFlags as F;
    let nl = get_rtnl(rtnl)?;

    let candidates = [
        (F::MAIN, IfnameValidFlags::empty(), IFLA_IFNAME),
        (
            F::ALTERNATIVE,
            IfnameValidFlags::ALTERNATIVE,
            IFLA_ALT_IFNAME,
        ),
    ];
    for (flag, valid, attribute) in candidates {
        if !flags.contains(flag) || !ifname_valid_full(name, valid) {
            continue;
        }
        let mut message = Message::new_link(&nl, RTM_GETLINK, 0)?;
        message.append_string(attribute, name)?;
        match nl.call(&mut message, 0) {
            Err(Errno::ENODEV) => {}
            r => return parse_newlink_message(&mut r?.ok_or(Errno::EPROTO)?),
        }
    }

    if flags.contains(F::NUMERIC)
        && let Ok(ifindex) = parse_ifindex(name)
    {
        return rtnl_get_link_info_full(rtnl, ifindex);
    }
    Err(Errno::ENODEV)
}

/// Returns the number and the main name.
pub fn rtnl_resolve_link_alternative_name(
    rtnl: &mut Option<Netlink>,
    name: &str,
) -> Result<(i32, String)> {
    rtnl_resolve_ifname_full(rtnl, ResolveInterfaceNameFlags::ALTERNATIVE, name)
        .map(|i| (i.ifindex, i.name))
}

pub fn rtnl_resolve_ifname(rtnl: &mut Option<Netlink>, name: &str) -> Result<i32> {
    use ResolveInterfaceNameFlags as F;
    rtnl_resolve_ifname_full(rtnl, F::MAIN | F::ALTERNATIVE, name).map(|i| i.ifindex)
}

pub fn rtnl_resolve_interface(rtnl: &mut Option<Netlink>, name: &str) -> Result<i32> {
    rtnl_resolve_ifname_full(rtnl, ResolveInterfaceNameFlags::all(), name).map(|i| i.ifindex)
}

pub fn rtnl_resolve_interface_or_warn(rtnl: &mut Option<Netlink>, name: &str) -> Result<i32> {
    rtnl_resolve_interface(rtnl, name)
        .map_err(|e| log_error_errno!(e, "Failed to resolve interface \"{name}\""))
}

fn set_link_name(rtnl: &Netlink, ifindex: i32, name: &str) -> Result {
    let mut message = Message::new_link(rtnl, RTM_SETLINK, ifindex)?;
    message.append_string(IFLA_IFNAME, name)?;
    rtnl.call(&mut message, 0).map(drop)
}

/// The caller has to make sure that `new_name` is not an alternative name.
pub fn rtnl_rename_link(rtnl: &mut Option<Netlink>, orig_name: &str, new_name: &str) -> Result {
    if orig_name == new_name {
        return Ok(());
    }
    if !ifname_valid(new_name) {
        return Err(Errno::EINVAL);
    }
    let ifindex = rtnl_resolve_ifname(rtnl, orig_name)?;
    set_link_name(&get_rtnl(rtnl)?, ifindex, new_name)
}

/// Sets the name, if there is one, and adds alternative names. Only failures of the former are returned.
pub fn rtnl_set_link_name(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
    name: Option<&str>,
    alternative_names: &[String],
) -> Result {
    if name.unwrap_or_default().is_empty() && alternative_names.is_empty() {
        return Ok(());
    }
    if name.is_some_and(|n| !ifname_valid(n)) {
        return Err(Errno::EINVAL);
    }

    let original_altnames = rtnl_get_link_alternative_names(rtnl, ifindex).unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to get alternative names on network interface {ifindex}, ignoring"
        );
        Vec::new()
    });

    if let Some(name) = name {
        // It cannot be both.
        let is_altname = strv_contains(&original_altnames, name);
        if is_altname {
            rtnl_delete_link_alternative_names(rtnl, ifindex, &[name]).map_err(|e| {
                log_debug_errno!(e, "Failed to remove '{name}' from alternative names on network interface {ifindex}")
            })?;
        }
        if let Err(e) = get_rtnl(rtnl).and_then(|nl| set_link_name(&nl, ifindex, name)) {
            if is_altname && let Err(e) = rtnl_set_link_alternative_names(rtnl, ifindex, &[name]) {
                log_debug_errno!(
                    e,
                    "Failed to restore '{name}' as an alternative name on network interface {ifindex}, ignoring"
                );
            }
            return Err(e);
        }
    }

    let mut new_altnames: Vec<&str> = alternative_names
        .iter()
        .map(String::as_str)
        .filter(|a| {
            name != Some(a)
                && !strv_contains(&original_altnames, a)
                && ifname_valid_full(a, IfnameValidFlags::ALTERNATIVE)
        })
        .collect();
    new_altnames.sort_unstable();
    new_altnames.dedup();

    match rtnl_set_link_alternative_names(rtnl, ifindex, &new_altnames) {
        // Another interface may have one of them.
        Err(Errno::EEXIST) => {
            for a in new_altnames {
                if let Err(e) = rtnl_set_link_alternative_names(rtnl, ifindex, &[a]) {
                    log_debug_errno!(
                        e,
                        "Failed to assign '{a}' as an alternative name on network interface {ifindex}, ignoring"
                    );
                }
            }
        }
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to assign alternative names on network interface {ifindex}, ignoring"
            );
        }
        Ok(()) => {}
    }
    Ok(())
}

pub fn rtnl_append_link_alternative_names(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
    names: &[String],
) -> Result {
    rtnl_set_link_name(rtnl, ifindex, None, names)
}

/// What [`rtnl_set_link_properties`] changes; the default changes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkProperties<'a> {
    pub alias: Option<&'a str>,
    /// Empty to not change it, like 0 in the numbers.
    pub hw_addr: HwAddrData,
    pub txqueues: u32,
    pub rxqueues: u32,
    pub txqueuelen: Option<u32>,
    pub mtu: u32,
    pub gso_max_size: u32,
    pub gso_max_segments: u32,
}

pub fn rtnl_set_link_properties(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
    p: &LinkProperties<'_>,
) -> Result {
    if *p == LinkProperties::default() {
        return Ok(());
    }
    let rtnl = get_rtnl(rtnl)?;
    let mut message = Message::new_link(&rtnl, RTM_SETLINK, ifindex)?;
    if let Some(alias) = p.alias {
        message.append_string(IFLA_IFALIAS, alias)?;
    }
    if !p.hw_addr.bytes().is_empty() {
        message.append_hw_addr(IFLA_ADDRESS, &p.hw_addr)?;
    }
    let positive = |n| Some(n).filter(|n| *n > 0);
    for (attribute, value) in [
        (IFLA_NUM_TX_QUEUES, positive(p.txqueues)),
        (IFLA_NUM_RX_QUEUES, positive(p.rxqueues)),
        (IFLA_TXQLEN, p.txqueuelen),
        (IFLA_MTU, positive(p.mtu)),
        (IFLA_GSO_MAX_SIZE, positive(p.gso_max_size)),
        (IFLA_GSO_MAX_SEGS, positive(p.gso_max_segments)),
    ] {
        if let Some(value) = value {
            message.append_u32(attribute, value)?;
        }
    }
    rtnl.call(&mut message, 0).map(drop)
}

fn update_link_alternative_names<T: AsRef<str>>(
    rtnl: &mut Option<Netlink>,
    nlmsg_type: u16,
    (ifindex, ifname): (i32, Option<&str>),
    alternative_names: &[T],
) -> Result {
    if alternative_names.is_empty() {
        return Ok(());
    }
    let rtnl = get_rtnl(rtnl)?;
    let mut message = Message::new_link(&rtnl, nlmsg_type, ifindex)?;
    if let Some(ifname) = ifname {
        message.append_string(IFLA_IFNAME, ifname)?;
    }
    message.open_container(IFLA_PROP_LIST)?;
    message.append_strv(IFLA_ALT_IFNAME, alternative_names)?;
    message.close_container()?;
    rtnl.call(&mut message, 0).map(drop)
}

/// Adds all of these names, or none if one of them is taken: `EEXIST`.
pub fn rtnl_set_link_alternative_names<T: AsRef<str>>(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
    alternative_names: &[T],
) -> Result {
    update_link_alternative_names(rtnl, RTM_NEWLINKPROP, (ifindex, None), alternative_names)
}

pub fn rtnl_set_link_alternative_names_by_ifname<T: AsRef<str>>(
    rtnl: &mut Option<Netlink>,
    ifname: &str,
    alternative_names: &[T],
) -> Result {
    update_link_alternative_names(rtnl, RTM_NEWLINKPROP, (0, Some(ifname)), alternative_names)
}

pub fn rtnl_delete_link_alternative_names<T: AsRef<str>>(
    rtnl: &mut Option<Netlink>,
    ifindex: i32,
    alternative_names: &[T],
) -> Result {
    update_link_alternative_names(rtnl, RTM_DELLINKPROP, (ifindex, None), alternative_names)
}

/// `struct rtvia`: the gateway of a route to addresses of another family, in the attribute [`RTA_VIA`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteVia(pub IpAddr);

impl RouteVia {
    /// The family, and enough space for all addresses, whatever the family is.
    pub const SIZE: usize = 18;

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        let family = if self.0.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        bytes[..2].copy_from_slice(&(family as u16).to_ne_bytes());
        match self.0 {
            IpAddr::V4(a) => bytes[2..6].copy_from_slice(&a.octets()),
            IpAddr::V6(a) => bytes[2..].copy_from_slice(&a.octets()),
        }
        bytes
    }

    /// The counterpart, for what [`Message::read`] returned. `EAFNOSUPPORT` for other families.
    pub fn from_bytes(bytes: [u8; Self::SIZE]) -> Result<Self> {
        let [f0, f1, address @ ..] = bytes;
        let [a, b, c, d, ..] = address;
        match i32::from(u16::from_ne_bytes([f0, f1])) {
            libc::AF_INET => Ok(Self(Ipv4Addr::new(a, b, c, d).into())),
            libc::AF_INET6 => Ok(Self(Ipv6Addr::from(address).into())),
            _ => Err(Errno::EAFNOSUPPORT),
        }
    }
}

/// `rtattr_append_attribute()`: appends an attribute to the content of another one that is not part of a message yet,
/// such as [`RTA_MULTIPATH`], where there are structures in between.
pub fn rtattr_append_attribute(rta: &mut Vec<u8>, attr_type: u16, data: &[u8]) -> Result {
    let start = rta.len().next_multiple_of(ALIGNTO);
    let size = start + (RTA_HDRLEN + data.len()).next_multiple_of(ALIGNTO);
    if RTA_HDRLEN + size > max_size() {
        return Err(Errno::ENOBUFS);
    }
    rta.resize(start, 0);
    rta.extend(((RTA_HDRLEN + data.len()) as u16).to_ne_bytes());
    rta.extend(attr_type.to_ne_bytes());
    rta.extend(data);
    rta.resize(size, 0);
    Ok(())
}

/// The counterpart, `RTA_OK()` and `RTA_NEXT()`: the types and contents of the attributes in the content of another
/// one.
pub fn rtattr_iter(rta: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    attributes(rta, 0, rta.len())
        .map(|(t, offset, len)| (t, &rta[offset + RTA_HDRLEN..offset + len]))
}

pub fn rtnl_log_parse_error(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to parse netlink message")
}

pub fn rtnl_log_create_error(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to create netlink message")
}
