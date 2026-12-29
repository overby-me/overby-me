//! `netdev/macvlan.c`

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::parse_util::safe_atoi;
use sd_netlink::linux::{ARPHRD_ETHER, MACVLAN_FLAG_NOPROMISC, MACVLAN_MACADDR_SET};
use sd_netlink::netlink_types_rtnl::{
    IFLA_MACVLAN_BC_CUTOFF, IFLA_MACVLAN_BC_QUEUE_LEN, IFLA_MACVLAN_FLAGS, IFLA_MACVLAN_MACADDR,
    IFLA_MACVLAN_MACADDR_DATA, IFLA_MACVLAN_MACADDR_MODE, IFLA_MACVLAN_MODE,
};

pub use super::macvlan_util::MacVlanMode;
use super::{NetDevCreateType, NetDevData, NetDevVTable, config_parse_bounded};
use crate::prelude::*;

const BC_QUEUE_THRESHOLD_DISABLE: i32 = -1;

#[derive(Default)]
pub struct MacVlan {
    pub mode: Option<MacVlanMode>,
    pub match_source_mac: IndexSet<EtherAddr>,
    pub bc_queue_length: Option<u32>,
    pub bc_queue_threshold: Option<i32>,
}

pub fn config_parse_macvlan_mode(
    c: &ParseContext<'_>,
    data: &mut Option<MacVlanMode>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| MacVlanMode::from_string(s).map(Some))
}

fn netdev_macvlan_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.macvlan()?;
    if v.mode == Some(MacVlanMode::Source) && !v.match_source_mac.is_empty() {
        message.append_u32(IFLA_MACVLAN_MACADDR_MODE, MACVLAN_MACADDR_SET)?;
        message.open_container(IFLA_MACVLAN_MACADDR_DATA)?;
        for mac_addr in &v.match_source_mac {
            message.append_ether_addr(IFLA_MACVLAN_MACADDR, mac_addr)?;
        }
        message.close_container()?;
    }
    if let Some(mode) = v.mode {
        message.append_u32(IFLA_MACVLAN_MODE, mode.number())?;
    }

    // Set the nopromisc flag if Promiscuous= of the link is explicitly set to false.
    let promiscuous = link.and_then(|l| l.network()).and_then(|n| n.promiscuous);
    if v.mode == Some(MacVlanMode::Passthru) && promiscuous == Some(false) {
        message.append_u16(IFLA_MACVLAN_FLAGS, MACVLAN_FLAG_NOPROMISC)?;
    }
    if let Some(length) = v.bc_queue_length {
        message.append_u32(IFLA_MACVLAN_BC_QUEUE_LEN, length)?;
    }
    if let Some(threshold) = v.bc_queue_threshold {
        message.append_s32(IFLA_MACVLAN_BC_CUTOFF, threshold)?;
    }
    Ok(())
}

pub fn config_parse_macvlan_broadcast_queue_size(
    c: &ParseContext<'_>,
    data: &mut Option<u32>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = None;
        return Ok(false);
    }
    let mut length = 0;
    let set = config_parse_bounded(c, 0, u32::MAX - 1, &mut length)?;
    if set {
        *data = Some(length);
    }
    Ok(set)
}

pub fn config_parse_macvlan_broadcast_queue_threshold(
    c: &ParseContext<'_>,
    threshold: &mut Option<i32>,
) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    *threshold = match rvalue {
        "" => None,
        "no" => Some(BC_QUEUE_THRESHOLD_DISABLE),
        _ => match safe_atoi(rvalue) {
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {lvalue}=, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
            Ok(v) if v < 0 => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid {lvalue}= value specified, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
            Ok(v) => Some(v),
        },
    };
    Ok(false)
}

pub static MACVLAN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "MACVLAN"],
    init: |_| NetDevData::MacVlan(MacVlan::default()),
    fill_message_create: Some(netdev_macvlan_fill_message_create),
    create_type: NetDevCreateType::Stacked,
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};

pub static MACVTAP_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "MACVTAP"],
    ..MACVLAN_VTABLE
};
