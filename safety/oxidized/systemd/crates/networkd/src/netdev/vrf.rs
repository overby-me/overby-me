//! `netdev/vrf.c`: virtual routing and forwarding.

use sd_basic::conf_log_errno_field;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::IFLA_VRF_TABLE;

use super::{NetDevData, NetDevParser, NetDevVTable};
use crate::networkd_route_util::manager_get_route_table_from_string;
use crate::prelude::*;

#[derive(Default)]
pub struct Vrf {
    pub table: u32,
}

impl NetDev {
    /// `None` if it is of another kind.
    pub fn vrf_table(&self) -> Option<u32> {
        self.vrf().ok().map(|vrf| vrf.table)
    }
}

pub fn config_parse_vrf_table(c: &ParseContext<'_>, p: &mut NetDevParser<'_>) -> Result<bool> {
    match manager_get_route_table_from_string(&p.m.route_table_numbers_by_name, c.rvalue) {
        Ok(table) => p.data.vrf_mut()?.table = table,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}=, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn netdev_vrf_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    message.append_u32(IFLA_VRF_TABLE, netdev.vrf()?.table)
}

pub static VRF_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "VRF"],
    init: |_| NetDevData::Vrf(Vrf::default()),
    fill_message_create: Some(netdev_vrf_fill_message_create),
    can_set_mac: Some(|_| true),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};
