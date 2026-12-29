//! `netdev/vxlan.c`

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{config_parse_enum, config_parse_unsigned_bounded};
use sd_basic::in_addr_util::{in_addr_from_string_auto, in_addr_is_multicast, in_addr_is_null};
use sd_basic::parse_util::{parse_ip_port_range, safe_atou};
use sd_basic::string_table;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::{
    IFLA_VXLAN_AGEING, IFLA_VXLAN_COLLECT_METADATA, IFLA_VXLAN_DF, IFLA_VXLAN_GBP, IFLA_VXLAN_GPE,
    IFLA_VXLAN_GROUP, IFLA_VXLAN_GROUP6, IFLA_VXLAN_ID, IFLA_VXLAN_L2MISS, IFLA_VXLAN_L3MISS,
    IFLA_VXLAN_LABEL, IFLA_VXLAN_LEARNING, IFLA_VXLAN_LIMIT, IFLA_VXLAN_LINK, IFLA_VXLAN_LOCAL,
    IFLA_VXLAN_LOCAL6, IFLA_VXLAN_PORT, IFLA_VXLAN_PORT_RANGE, IFLA_VXLAN_PROXY,
    IFLA_VXLAN_REMCSUM_RX, IFLA_VXLAN_REMCSUM_TX, IFLA_VXLAN_RSC, IFLA_VXLAN_TOS, IFLA_VXLAN_TTL,
    IFLA_VXLAN_TTL_INHERIT, IFLA_VXLAN_UDP_CSUM, IFLA_VXLAN_UDP_ZERO_CSUM6_RX,
    IFLA_VXLAN_UDP_ZERO_CSUM6_TX, IFLA_VXLAN_VNIFILTER,
};

use super::{NetDevCreateType, NetDevData, NetDevVTable, link_get_local_address};
use crate::prelude::*;

const VXLAN_VID_MAX: u32 = (1 << 24) - 1;
const VXLAN_FLOW_LABEL_MAX_MASK: u32 = 0xFFFFF;

string_table! {
    /// Numbered as by the kernel.
    pub enum VxLanDf {
        No = "no",
        Yes = "yes",
        Inherit = "inherit",
    }
}

pub struct VxLan {
    pub vni: u32,

    pub df: Option<VxLanDf>,

    /// If it is not `local`.
    pub local_type: Option<NetDevLocalAddressType>,
    pub local: Option<IpAddr>,
    pub remote: Option<IpAddr>,
    pub group: Option<IpAddr>,

    pub tos: u32,
    pub ttl: u32,
    pub max_fdb: u32,
    pub flow_label: u32,

    pub dest_port: u16,

    pub fdb_ageing: Usec,

    pub learning: bool,
    pub arp_proxy: bool,
    pub route_short_circuit: bool,
    pub l2miss: bool,
    pub l3miss: bool,
    pub udpcsum: bool,
    pub udp6zerocsumtx: bool,
    pub udp6zerocsumrx: bool,
    pub remote_csum_tx: bool,
    pub remote_csum_rx: bool,
    pub group_policy: bool,
    pub generic_protocol_extension: bool,
    /// The TTL, from the inner protocol.
    pub inherit: bool,
    pub independent: bool,
    /// Also known as collect metadata mode.
    pub external: bool,
    pub vnifilter: bool,

    /// The lowest and the highest.
    pub port_range: (u16, u16),
}

pub fn config_parse_df(c: &ParseContext<'_>, data: &mut Option<VxLanDf>) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        VxLanDf::from_string_with_boolean(s, VxLanDf::Yes).map(Some)
    })
}

fn vxlan_get_local_address(
    m: &Manager,
    v: &VxLan,
    link: Option<&Rc<Link>>,
) -> Result<Option<IpAddr>> {
    match v.local_type {
        None => Ok(v.local),
        Some(t) => link_get_local_address(m, link.ok_or(Errno::ENXIO)?, t).map(Some),
    }
}

/// Nothing if there is no address.
fn append_address(
    message: &mut Message,
    attributes: (u16, u16),
    address: Option<IpAddr>,
) -> Result<bool> {
    let Some(a) = address.filter(|a| !in_addr_is_null(*a)) else {
        return Ok(false);
    };
    message.append_in_addr(
        if a.is_ipv4() {
            attributes.0
        } else {
            attributes.1
        },
        a,
    )?;
    Ok(true)
}

fn netdev_vxlan_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.vxlan()?;
    if !append_address(message, (IFLA_VXLAN_GROUP, IFLA_VXLAN_GROUP6), v.group)? {
        append_address(message, (IFLA_VXLAN_GROUP, IFLA_VXLAN_GROUP6), v.remote)?;
    }
    let local = vxlan_get_local_address(m, v, link)?;
    append_address(message, (IFLA_VXLAN_LOCAL, IFLA_VXLAN_LOCAL6), local)?;

    message.append_u32(IFLA_VXLAN_LINK, link.map_or(0, |l| l.ifindex as u32))?;
    message.append_u8(IFLA_VXLAN_TTL, v.ttl as u8)?;
    if v.fdb_ageing != 0 {
        message.append_u32(IFLA_VXLAN_AGEING, (v.fdb_ageing / USEC_PER_SEC) as u32)?;
    }
    if v.tos != 0 {
        message.append_u8(IFLA_VXLAN_TOS, v.tos as u8)?;
    }
    message.append_u32(IFLA_VXLAN_LABEL, v.flow_label.to_be())?;
    if let Some(df) = v.df {
        message.append_u8(IFLA_VXLAN_DF, df as u8)?;
    }

    if netdev.ifindex.get() > 0 {
        return Ok(());
    }

    // What follows cannot be updated, and the kernel refuses the whole request if one of these attributes is set for an existing
    // interface.
    if !v.external && v.vni <= VXLAN_VID_MAX {
        message.append_u32(IFLA_VXLAN_ID, v.vni)?;
    }
    if v.inherit {
        message.append_flag(IFLA_VXLAN_TTL_INHERIT)?;
    }
    message.append_u8(IFLA_VXLAN_LEARNING, v.learning.into())?;
    message.append_u8(IFLA_VXLAN_RSC, v.route_short_circuit.into())?;
    message.append_u8(IFLA_VXLAN_PROXY, v.arp_proxy.into())?;
    message.append_u8(IFLA_VXLAN_L2MISS, v.l2miss.into())?;
    message.append_u8(IFLA_VXLAN_L3MISS, v.l3miss.into())?;
    if v.max_fdb != 0 {
        message.append_u32(IFLA_VXLAN_LIMIT, v.max_fdb)?;
    }
    message.append_u8(IFLA_VXLAN_UDP_CSUM, v.udpcsum.into())?;
    message.append_u8(IFLA_VXLAN_UDP_ZERO_CSUM6_TX, v.udp6zerocsumtx.into())?;
    message.append_u8(IFLA_VXLAN_UDP_ZERO_CSUM6_RX, v.udp6zerocsumrx.into())?;
    message.append_u8(IFLA_VXLAN_REMCSUM_TX, v.remote_csum_tx.into())?;
    message.append_u8(IFLA_VXLAN_REMCSUM_RX, v.remote_csum_rx.into())?;
    message.append_u16(IFLA_VXLAN_PORT, v.dest_port.to_be())?;
    let (low, high) = v.port_range;
    if low != 0 || high != 0 {
        message.append_data(
            IFLA_VXLAN_PORT_RANGE,
            [low.to_be_bytes(), high.to_be_bytes()].as_flattened(),
        )?;
    }
    if v.group_policy {
        message.append_flag(IFLA_VXLAN_GBP)?;
    }
    if v.generic_protocol_extension {
        message.append_flag(IFLA_VXLAN_GPE)?;
    }
    message.append_u8(IFLA_VXLAN_COLLECT_METADATA, v.external.into())?;
    if v.external {
        message.append_u8(IFLA_VXLAN_VNIFILTER, v.vnifilter.into())?;
    }
    Ok(())
}

pub fn config_parse_vxlan_address(c: &ParseContext<'_>, v: &mut VxLan) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    let is_local = lvalue == "Local";
    let is_group = lvalue == "Group";
    let addr = match lvalue {
        "Local" => &mut v.local,
        "Remote" => &mut v.remote,
        _ => &mut v.group,
    };

    if rvalue.is_empty() {
        // The type of local address stays.
        *addr = None;
        return Ok(false);
    }
    if is_local && let Some(t) = NetDevLocalAddressType::from_string(rvalue) {
        *addr = None;
        v.local_type = Some(t);
        return Ok(false);
    }

    let a = match in_addr_from_string_auto(rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {lvalue}=, ignoring assignment: {rvalue}"
            );
            return Ok(false);
        }
    };
    if in_addr_is_multicast(a) != is_group {
        let requirement = if is_group { "must" } else { "cannot" };
        conf_log!(
            c,
            LOG_WARNING,
            "{lvalue}= {requirement} be a multicast address, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    }
    *addr = Some(a);
    if is_local {
        v.local_type = None;
    }
    Ok(false)
}

pub fn config_parse_port_range(c: &ParseContext<'_>, port_range: &mut (u16, u16)) -> Result<bool> {
    match parse_ip_port_range(c.rvalue, false) {
        Ok(range) => *port_range = range,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse VXLAN port range '{}'. Port should be greater than 0 and less than 65535.",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_flow_label(c: &ParseContext<'_>, flow_label: &mut u32) -> Result<bool> {
    let rvalue = c.rvalue;
    match safe_atou(rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse VXLAN flow label '{rvalue}'."
            );
        }
        Ok(f) if f & !VXLAN_FLOW_LABEL_MAX_MASK != 0 => {
            conf_log!(
                c,
                LOG_WARNING,
                "VXLAN flow label '{rvalue}' not valid. Flow label range should be [0-1048575]."
            );
        }
        Ok(f) => *flow_label = f,
    }
    Ok(false)
}

pub fn config_parse_vxlan_ttl(c: &ParseContext<'_>, v: &mut VxLan) -> Result<bool> {
    if c.rvalue == "inherit" {
        v.inherit = true;
        v.ttl = 0;
    } else if config_parse_unsigned_bounded(c, 0, u8::MAX.into(), true, &mut v.ttl)? {
        v.inherit = false;
    }
    Ok(false)
}

fn netdev_vxlan_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let ifname = &netdev.ifname;
    let v = netdev.data.vxlan_mut()?;
    macro_rules! refuse {
        ($level:expr, $($arg:tt)+) => { return Err(log_netdev_synthetic!(ifname, $level, Errno::EINVAL, $($arg)+)) };
    }

    if v.ttl > 255 {
        refuse!(
            LOG_WARNING,
            "{filename}: VXLAN TTL must be <= 255. Ignoring."
        );
    }
    if v.dest_port == 0 && v.generic_protocol_extension {
        v.dest_port = 4790;
    }
    let is_set = |a: Option<IpAddr>| a.is_some_and(|a| !in_addr_is_null(a));
    if is_set(v.group) && is_set(v.remote) {
        refuse!(
            LOG_WARNING,
            "{filename}: VXLAN both 'Group=' and 'Remote=' cannot be specified. Ignoring."
        );
    }
    if let Some(t) = v.local_type.filter(|_| v.independent) {
        refuse!(
            LOG_ERR,
            "The local address cannot be '{t}' when Independent= is enabled, ignoring."
        );
    }

    if v.external {
        if v.vni <= VXLAN_VID_MAX {
            log_link_warning!(
                ifname,
                "VNI= is set while External= is enabled. VNI= setting will be ignored."
            );
        }
    } else {
        if v.vnifilter {
            log_link_warning!(
                ifname,
                "VNIFilter= is enabled while External= is disabled. VNIFilter= setting will be ignored."
            );
        }
        if v.vni > VXLAN_VID_MAX {
            refuse!(
                LOG_WARNING,
                "{filename}: VXLAN without valid VNI (or VXLAN Segment ID) configured. Ignoring."
            );
        }
    }
    Ok(())
}

fn vxlan_needs_reconfigure(netdev: &NetDev, address_type: NetDevLocalAddressType) -> bool {
    netdev
        .vxlan()
        .is_ok_and(|v| v.local_type == Some(address_type))
}

fn netdev_vxlan_is_ready_to_create(m: &Manager, netdev: &NetDev, link: Option<&Rc<Link>>) -> bool {
    netdev
        .vxlan()
        .is_ok_and(|v| v.independent || vxlan_get_local_address(m, v, link).is_ok())
}

fn vxlan_init() -> VxLan {
    VxLan {
        vni: VXLAN_VID_MAX + 1,
        df: None,
        local_type: None,
        local: None,
        remote: None,
        group: None,
        tos: 0,
        ttl: 0,
        max_fdb: 0,
        flow_label: 0,
        dest_port: 0,
        fdb_ageing: 0,
        learning: true,
        arp_proxy: false,
        route_short_circuit: false,
        l2miss: false,
        l3miss: false,
        udpcsum: false,
        udp6zerocsumtx: false,
        udp6zerocsumrx: false,
        remote_csum_tx: false,
        remote_csum_rx: false,
        group_policy: false,
        generic_protocol_extension: false,
        inherit: false,
        independent: false,
        external: false,
        vnifilter: false,
        port_range: (0, 0),
    }
}

pub static VXLAN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "VXLAN"],
    init: |_| NetDevData::VxLan(vxlan_init()),
    fill_message_create: Some(netdev_vxlan_fill_message_create),
    create_type: NetDevCreateType::Stacked,
    is_ready_to_create: Some(netdev_vxlan_is_ready_to_create),
    config_verify: Some(netdev_vxlan_verify),
    can_set_mac: Some(|_| true),
    // Even an unchanged MTU is refused.
    can_set_mtu: Some(|netdev| netdev.ifindex.get() <= 0),
    needs_reconfigure: Some(vxlan_needs_reconfigure),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
