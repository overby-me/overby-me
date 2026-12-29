//! `netdev/geneve.c`: generic network virtualization encapsulation.

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::in_addr_util::{in_addr_from_string_auto, in_addr_is_multicast, in_addr_is_null};
use sd_basic::parse_util::safe_atou;
use sd_basic::string_table;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::{
    IFLA_GENEVE_DF, IFLA_GENEVE_ID, IFLA_GENEVE_INNER_PROTO_INHERIT, IFLA_GENEVE_LABEL,
    IFLA_GENEVE_PORT, IFLA_GENEVE_REMOTE, IFLA_GENEVE_REMOTE6, IFLA_GENEVE_TOS, IFLA_GENEVE_TTL,
    IFLA_GENEVE_TTL_INHERIT, IFLA_GENEVE_UDP_CSUM, IFLA_GENEVE_UDP_ZERO_CSUM6_RX,
    IFLA_GENEVE_UDP_ZERO_CSUM6_TX,
};

use super::{NetDevData, NetDevVTable, config_parse_bounded};
use crate::prelude::*;

const GENEVE_VID_MAX: u32 = (1 << 24) - 1;
const GENEVE_FLOW_LABEL_MAX_MASK: u32 = 0xFFFFF;
const DEFAULT_GENEVE_DESTINATION_PORT: u16 = 6081;

string_table! {
    /// Numbered as by the kernel.
    pub enum GeneveDf {
        No = "no",
        Yes = "yes",
        Inherit = "inherit",
    }
}

pub struct Geneve {
    pub id: Option<u32>,
    pub flow_label: u32,
    pub tos: u8,
    pub ttl: u8,
    pub dest_port: u16,
    pub udpcsum: bool,
    pub udp6zerocsumtx: bool,
    pub udp6zerocsumrx: bool,
    /// The TTL, from the inner protocol.
    pub inherit: bool,
    pub geneve_df: Option<GeneveDf>,
    pub remote: Option<IpAddr>,
    pub inherit_inner_protocol: bool,
}

fn netdev_geneve_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.geneve()?;
    if let Some(id) = v.id {
        message.append_u32(IFLA_GENEVE_ID, id)?;
    }
    if let Some(remote) = v.remote.filter(|a| !in_addr_is_null(*a)) {
        message.append_in_addr(
            if remote.is_ipv4() {
                IFLA_GENEVE_REMOTE
            } else {
                IFLA_GENEVE_REMOTE6
            },
            remote,
        )?;
    }
    if v.inherit {
        message.append_u8(IFLA_GENEVE_TTL_INHERIT, 1)?;
    } else {
        message.append_u8(IFLA_GENEVE_TTL, v.ttl)?;
    }
    message.append_u8(IFLA_GENEVE_TOS, v.tos)?;
    message.append_u8(IFLA_GENEVE_UDP_CSUM, v.udpcsum.into())?;
    message.append_u8(IFLA_GENEVE_UDP_ZERO_CSUM6_TX, v.udp6zerocsumtx.into())?;
    message.append_u8(IFLA_GENEVE_UDP_ZERO_CSUM6_RX, v.udp6zerocsumrx.into())?;
    if v.dest_port != DEFAULT_GENEVE_DESTINATION_PORT {
        message.append_u16(IFLA_GENEVE_PORT, v.dest_port.to_be())?;
    }
    if v.flow_label > 0 {
        message.append_u32(IFLA_GENEVE_LABEL, v.flow_label.to_be())?;
    }
    if v.inherit_inner_protocol {
        message.append_flag(IFLA_GENEVE_INNER_PROTO_INHERIT)?;
    }
    if let Some(df) = v.geneve_df {
        message.append_u8(IFLA_GENEVE_DF, df as u8)?;
    }
    Ok(())
}

pub fn config_parse_geneve_df(c: &ParseContext<'_>, data: &mut Option<GeneveDf>) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        GeneveDf::from_string_with_boolean(s, GeneveDf::Yes).map(Some)
    })
}

pub fn config_parse_geneve_vni(c: &ParseContext<'_>, id: &mut Option<u32>) -> Result<bool> {
    let mut v = 0;
    let set = config_parse_bounded(c, 0, GENEVE_VID_MAX, &mut v)?;
    if set {
        *id = Some(v);
    }
    Ok(set)
}

pub fn config_parse_geneve_address(
    c: &ParseContext<'_>,
    addr: &mut Option<IpAddr>,
) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    match in_addr_from_string_auto(rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "geneve '{lvalue}' address is invalid, ignoring assignment: {rvalue}"
            );
        }
        Ok(a) if in_addr_is_multicast(a) => {
            conf_log!(
                c,
                LOG_WARNING,
                "geneve invalid multicast '{lvalue}' address, ignoring assignment: {rvalue}"
            );
        }
        Ok(a) => *addr = Some(a),
    }
    Ok(false)
}

pub fn config_parse_geneve_flow_label(c: &ParseContext<'_>, flow_label: &mut u32) -> Result<bool> {
    let rvalue = c.rvalue;
    match safe_atou(rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse Geneve flow label '{rvalue}'."
            );
        }
        Ok(f) if f & !GENEVE_FLOW_LABEL_MAX_MASK != 0 => {
            conf_log!(
                c,
                LOG_WARNING,
                "Geneve flow label '{rvalue}' not valid. Flow label range should be [0-1048575]."
            )
        }
        Ok(f) => *flow_label = f,
    }
    Ok(false)
}

pub fn config_parse_geneve_ttl(c: &ParseContext<'_>, v: &mut Geneve) -> Result<bool> {
    if c.rvalue == "inherit" {
        v.inherit = true;
        v.ttl = 0;
    } else if config_parse_bounded(c, 0, u8::MAX, &mut v.ttl)? {
        v.inherit = false;
    }
    Ok(false)
}

fn netdev_geneve_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    if netdev.geneve()?.id.is_none() {
        return Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "{filename}: Geneve without valid VNI (or Virtual Network Identifier) configured. Ignoring."
        ));
    }
    Ok(())
}

fn geneve_init() -> Geneve {
    Geneve {
        id: None,
        flow_label: 0,
        tos: 0,
        ttl: 0,
        dest_port: DEFAULT_GENEVE_DESTINATION_PORT,
        udpcsum: false,
        udp6zerocsumtx: false,
        udp6zerocsumrx: false,
        inherit: false,
        geneve_df: None,
        remote: None,
        inherit_inner_protocol: false,
    }
}

pub static GENEVE_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "GENEVE"],
    init: |_| NetDevData::Geneve(geneve_init()),
    fill_message_create: Some(netdev_geneve_fill_message_create),
    config_verify: Some(netdev_geneve_verify),
    can_set_mac: Some(|_| true),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
