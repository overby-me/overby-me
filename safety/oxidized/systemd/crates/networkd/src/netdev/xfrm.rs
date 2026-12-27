//! `netdev/xfrm.c`

use sd_netlink::linux::ARPHRD_NONE;
use sd_netlink::netlink_types_rtnl::{IFLA_XFRM_IF_ID, IFLA_XFRM_LINK};

use super::{LOOPBACK_IFINDEX, NetDevCreateType, NetDevData, NetDevVTable};
use crate::prelude::*;

#[derive(Default)]
pub struct Xfrm {
    pub if_id: u32,
    pub independent: bool,
}

fn xfrm_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    message.append_u32(
        IFLA_XFRM_LINK,
        link.map_or(LOOPBACK_IFINDEX, |l| l.ifindex as u32),
    )?;
    message.append_u32(IFLA_XFRM_IF_ID, netdev.xfrm()?.if_id)
}

fn xfrm_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    if netdev.xfrm()?.if_id == 0 {
        return Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "{filename}: Xfrm interface ID cannot be zero."
        ));
    }
    Ok(())
}

pub static XFRM_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Xfrm"],
    init: |_| NetDevData::Xfrm(Xfrm::default()),
    fill_message_create: Some(xfrm_fill_message_create),
    config_verify: Some(xfrm_verify),
    create_type: NetDevCreateType::Stacked,
    iftype: ARPHRD_NONE,
    ..NetDevVTable::DEFAULT
};
