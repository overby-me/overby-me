//! `netdev/vlan.c`

use sd_basic::conf_log_errno_field;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::parse_util::parse_range;
use sd_netlink::linux::{
    ARPHRD_ETHER, VLAN_FLAG_GVRP, VLAN_FLAG_LOOSE_BINDING, VLAN_FLAG_MVRP, VLAN_FLAG_REORDER_HDR,
};
use sd_netlink::netlink_types_rtnl::{
    IFLA_VLAN_EGRESS_QOS, IFLA_VLAN_FLAGS, IFLA_VLAN_ID, IFLA_VLAN_INGRESS_QOS, IFLA_VLAN_PROTOCOL,
    IFLA_VLAN_QOS_MAPPING,
};

use super::{NetDevCreateType, NetDevData, NetDevVTable};
use crate::prelude::*;
use crate::vlan_util::VLANID_INVALID;

/// From and to.
pub type VLanQosMaps = IndexSet<(u32, u32)>;

pub struct VLan {
    pub id: u16,
    /// `ETH_P_*`
    pub protocol: Option<u16>,
    pub gvrp: Option<bool>,
    pub mvrp: Option<bool>,
    pub loose_binding: Option<bool>,
    pub reorder_hdr: Option<bool>,
    pub egress_qos_maps: VLanQosMaps,
    pub ingress_qos_maps: VLanQosMaps,
}

fn append_u32s(message: &mut Message, attribute: u16, a: u32, b: u32) -> Result {
    message.append_data(attribute, [a.to_ne_bytes(), b.to_ne_bytes()].as_flattened())
}

fn append_qos_maps(message: &mut Message, attribute: u16, maps: &VLanQosMaps) -> Result {
    if maps.is_empty() {
        return Ok(());
    }
    message.open_container(attribute)?;
    for (from, to) in maps {
        append_u32s(message, IFLA_VLAN_QOS_MAPPING, *from, *to)?;
    }
    message.close_container()
}

fn netdev_vlan_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.vlan()?;
    message.append_u16(IFLA_VLAN_ID, v.id)?;
    if let Some(protocol) = v.protocol {
        message.append_u16(IFLA_VLAN_PROTOCOL, protocol.to_be())?;
    }

    let settings = [
        (v.gvrp, VLAN_FLAG_GVRP),
        (v.mvrp, VLAN_FLAG_MVRP),
        (v.reorder_hdr, VLAN_FLAG_REORDER_HDR),
        (v.loose_binding, VLAN_FLAG_LOOSE_BINDING),
    ];
    let (mut flags, mut mask) = (0, 0);
    for (setting, flag) in settings {
        if let Some(b) = setting {
            mask |= flag;
            flags |= if b { flag } else { 0 };
        }
    }
    append_u32s(message, IFLA_VLAN_FLAGS, flags, mask)?;

    append_qos_maps(message, IFLA_VLAN_EGRESS_QOS, &v.egress_qos_maps)?;
    append_qos_maps(message, IFLA_VLAN_INGRESS_QOS, &v.ingress_qos_maps)
}

pub fn config_parse_vlan_qos_maps(c: &ParseContext<'_>, maps: &mut VLanQosMaps) -> Result<bool> {
    if c.rvalue.is_empty() {
        maps.clear();
        return Ok(false);
    }
    let failed = |e: Errno, s: &str| {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse {}, ignoring: {s}",
            c.lvalue
        );
    };
    let mut p = Some(c.rvalue);
    loop {
        match extract_first_word(
            &mut p,
            None,
            ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE,
        ) {
            Ok(Some(w)) => match parse_range(&w) {
                Ok(map) => {
                    maps.insert(map);
                }
                Err(e) => failed(e, &w),
            },
            Ok(None) => return Ok(false),
            Err(e) => {
                failed(e, c.rvalue);
                return Ok(false);
            }
        }
    }
}

fn netdev_vlan_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let id = netdev.vlan()?.id;
    if id == VLANID_INVALID {
        log_link_warning!(
            netdev,
            "VLAN without valid Id ({id}) configured in {filename}."
        );
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn vlan_init() -> VLan {
    VLan {
        id: VLANID_INVALID,
        protocol: None,
        gvrp: None,
        mvrp: None,
        loose_binding: None,
        reorder_hdr: None,
        egress_qos_maps: IndexSet::new(),
        ingress_qos_maps: IndexSet::new(),
    }
}

pub static VLAN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "VLAN"],
    init: |_| NetDevData::VLan(vlan_init()),
    fill_message_create: Some(netdev_vlan_fill_message_create),
    create_type: NetDevCreateType::Stacked,
    config_verify: Some(netdev_vlan_verify),
    iftype: ARPHRD_ETHER,
    ..NetDevVTable::DEFAULT
};
