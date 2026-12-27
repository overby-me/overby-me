//! `netdev/ipvlan.c`

use sd_basic::conf_parser::config_parse_enum;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::{IFLA_IPVLAN_FLAGS, IFLA_IPVLAN_MODE};

pub use super::ipvlan_util::{IpVlanFlags, IpVlanMode};
use super::{NetDevCreateType, NetDevData, NetDevVTable};
use crate::prelude::*;

#[derive(Default)]
pub struct IpVlan {
    pub mode: Option<IpVlanMode>,
    pub flags: Option<IpVlanFlags>,
}

pub fn config_parse_ipvlan_mode(
    c: &ParseContext<'_>,
    data: &mut Option<IpVlanMode>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| IpVlanMode::from_string(s).map(Some))
}

pub fn config_parse_ipvlan_flags(
    c: &ParseContext<'_>,
    data: &mut Option<IpVlanFlags>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| IpVlanFlags::from_string(s).map(Some))
}

fn netdev_ipvlan_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.ipvlan()?;
    if let Some(mode) = v.mode {
        message.append_u16(IFLA_IPVLAN_MODE, mode as u16)?;
    }
    if let Some(flags) = v.flags {
        message.append_u16(IFLA_IPVLAN_FLAGS, flags as u16)?;
    }
    Ok(())
}

pub static IPVLAN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "IPVLAN"],
    init: |_| NetDevData::IpVlan(IpVlan::default()),
    fill_message_create: Some(netdev_ipvlan_fill_message_create),
    create_type: NetDevCreateType::Stacked,
    // Even an unchanged address is refused.
    can_set_mac: Some(|netdev| netdev.ifindex.get() <= 0),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};

pub static IPVTAP_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "IPVTAP"],
    ..IPVLAN_VTABLE
};

/// `IPVLAN_MODE_*`. `None` if it is no ipvlan, or its file does not say.
pub fn link_get_ipvlan_mode(link: &Link) -> Option<u16> {
    let netdev = link.netdev().filter(|n| n.kind == NetDevKind::Ipvlan)?;
    netdev.ipvlan().ok()?.mode.map(|mode| mode as u16)
}
