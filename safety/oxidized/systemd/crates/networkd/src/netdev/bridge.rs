//! `netdev/bridge.c`

use sd_basic::conf_parser::config_parse_enum;
use sd_basic::parse_util::parse_boolean;
use sd_basic::string_table;
use sd_basic::time::usec_to_jiffies;
use sd_netlink::linux::{ARPHRD_ETHER, BR_BOOLOPT_NO_LL_LEARN};
use sd_netlink::netlink_types_rtnl::{
    IFLA_BR_AGEING_TIME, IFLA_BR_FDB_MAX_LEARNED, IFLA_BR_FORWARD_DELAY, IFLA_BR_GROUP_FWD_MASK,
    IFLA_BR_HELLO_TIME, IFLA_BR_MAX_AGE, IFLA_BR_MCAST_IGMP_VERSION, IFLA_BR_MCAST_QUERIER,
    IFLA_BR_MCAST_SNOOPING, IFLA_BR_MULTI_BOOLOPT, IFLA_BR_PRIORITY, IFLA_BR_STP_STATE,
    IFLA_BR_VLAN_DEFAULT_PVID, IFLA_BR_VLAN_FILTERING, IFLA_BR_VLAN_PROTOCOL, IFLA_INFO_DATA,
    IFLA_LINKINFO, RTM_NEWLINK,
};

use super::{NetDevData, NetDevVTable, config_parse_bounded, netdev_call_async, netdev_is_managed};
use crate::prelude::*;
use crate::vlan_util::VLANID_INVALID;

const LINK_BRIDGE_PORT_PRIORITY_MAX: u16 = 63;

string_table! {
    /// Numbered as by the kernel.
    pub enum MulticastRouter {
        None = "no",
        TemporaryQuery = "query",
        Permanent = "permanent",
        Temporary = "temporary",
    }
}

pub struct Bridge {
    pub mcast_querier: Option<bool>,
    pub mcast_snooping: Option<bool>,
    pub vlan_filtering: Option<bool>,
    /// `ETH_P_*`
    pub vlan_protocol: Option<u16>,
    pub stp: Option<bool>,
    pub priority: u16,
    pub group_fwd_mask: u16,
    pub default_pvid: u16,
    /// 0 if it is not set.
    pub igmp_version: u8,
    pub fdb_max_learned: Option<u32>,
    pub linklocal_learn: Option<bool>,
    pub forward_delay: Usec,
    pub hello_time: Usec,
    pub max_age: Usec,
    pub ageing_time: Usec,
}

/// Any port of the bridge. A boolean true is not understood.
pub fn config_parse_multicast_router(
    c: &ParseContext<'_>,
    data: &mut Option<MulticastRouter>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| match parse_boolean(s) {
        Ok(true) => None,
        Ok(false) => Some(Some(MulticastRouter::None)),
        Err(_) => MulticastRouter::from_string(s).map(Some),
    })
}

fn netdev_bridge_set_handler(_m: &mut Manager, message: &mut Message, netdev: &Rc<NetDev>) {
    match message.errno() {
        Ok(()) => log_link_debug!(netdev, "Bridge parameters set success"),
        Err(e) => {
            log_link_warning_errno!(netdev, e, "Bridge parameters could not be set");
        }
    }
}

pub(super) fn netdev_bridge_post_create_message(netdev: &NetDev, req: &mut Message) -> Result {
    let b = netdev.bridge()?;
    req.open_container(IFLA_LINKINFO)?;
    req.open_container_union(IFLA_INFO_DATA, netdev.kind.as_str())?;

    if b.forward_delay != USEC_INFINITY {
        req.append_u32(IFLA_BR_FORWARD_DELAY, usec_to_jiffies(b.forward_delay))?;
    }
    if b.hello_time > 0 {
        req.append_u32(IFLA_BR_HELLO_TIME, usec_to_jiffies(b.hello_time))?;
    }
    if b.max_age > 0 {
        req.append_u32(IFLA_BR_MAX_AGE, usec_to_jiffies(b.max_age))?;
    }
    if b.ageing_time != USEC_INFINITY {
        req.append_u32(IFLA_BR_AGEING_TIME, usec_to_jiffies(b.ageing_time))?;
    }
    if b.priority > 0 {
        req.append_u16(IFLA_BR_PRIORITY, b.priority)?;
    }
    if b.group_fwd_mask > 0 {
        req.append_u16(IFLA_BR_GROUP_FWD_MASK, b.group_fwd_mask)?;
    }
    if b.default_pvid != VLANID_INVALID {
        req.append_u16(IFLA_BR_VLAN_DEFAULT_PVID, b.default_pvid)?;
    }
    if let Some(x) = b.mcast_querier {
        req.append_u8(IFLA_BR_MCAST_QUERIER, x.into())?;
    }
    if let Some(x) = b.mcast_snooping {
        req.append_u8(IFLA_BR_MCAST_SNOOPING, x.into())?;
    }
    if let Some(x) = b.vlan_filtering {
        req.append_u8(IFLA_BR_VLAN_FILTERING, x.into())?;
    }
    if let Some(protocol) = b.vlan_protocol {
        req.append_u16(IFLA_BR_VLAN_PROTOCOL, protocol.to_be())?;
    }
    if let Some(x) = b.stp {
        req.append_u32(IFLA_BR_STP_STATE, x.into())?;
    }
    if b.igmp_version > 0 {
        req.append_u8(IFLA_BR_MCAST_IGMP_VERSION, b.igmp_version)?;
    }
    if let Some(n) = b.fdb_max_learned {
        req.append_u32(IFLA_BR_FDB_MAX_LEARNED, n)?;
    }
    if let Some(learn) = b.linklocal_learn {
        // struct br_boolopt_multi, the value and the mask.
        let mask = 1u32 << BR_BOOLOPT_NO_LL_LEARN;
        let value = if learn { 0 } else { mask };
        req.append_data(
            IFLA_BR_MULTI_BOOLOPT,
            [value.to_ne_bytes(), mask.to_ne_bytes()].as_flattened(),
        )?;
    }

    req.close_container()?;
    req.close_container()
}

fn netdev_bridge_post_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let rtnl = m.rtnl()?;
    let mut req = Message::new_link(&rtnl, RTM_NEWLINK, netdev.ifindex.get())
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not allocate netlink message"))?;
    netdev_bridge_post_create_message(netdev, &mut req)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not create netlink message"))?;
    netdev_call_async(&rtnl, &mut req, netdev, netdev_bridge_set_handler)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not send netlink message"))
}

pub fn config_parse_bridge_igmp_version(
    c: &ParseContext<'_>,
    igmp_version: &mut u8,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *igmp_version = 0;
        return Ok(false);
    }
    config_parse_bounded(c, 2, 3, igmp_version)
}

/// For [Bridge] in .network files.
pub fn config_parse_bridge_port_priority(c: &ParseContext<'_>, prio: &mut u16) -> Result<bool> {
    config_parse_bounded(c, 0, LINK_BRIDGE_PORT_PRIORITY_MAX, prio)
}

pub fn config_parse_bridge_fdb_max_learned(
    c: &ParseContext<'_>,
    data: &mut Option<u32>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = None;
        return Ok(false);
    }
    let mut n = 0;
    let set = config_parse_bounded(c, 0, u32::MAX, &mut n)?;
    if set {
        *data = Some(n);
    }
    Ok(set)
}

fn bridge_init() -> Bridge {
    Bridge {
        mcast_querier: None,
        mcast_snooping: None,
        vlan_filtering: None,
        vlan_protocol: None,
        stp: None,
        priority: 0,
        group_fwd_mask: 0,
        default_pvid: VLANID_INVALID,
        igmp_version: 0,
        fdb_max_learned: None,
        linklocal_learn: None,
        forward_delay: USEC_INFINITY,
        hello_time: 0,
        max_age: 0,
        ageing_time: USEC_INFINITY,
    }
}

pub static BRIDGE_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Bridge"],
    init: |_| NetDevData::Bridge(bridge_init()),
    post_create: Some(netdev_bridge_post_create),
    can_set_mac: Some(|_| true),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
