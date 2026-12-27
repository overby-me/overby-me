//! `netdev/vxcan.c`: a pair of CAN interfaces.

use sd_netlink::linux::ARPHRD_CAN;
use sd_netlink::netlink_types_rtnl::{IFLA_IFNAME, VXCAN_INFO_PEER};

use super::{NetDevData, NetDevVTable, netdev_attach_name, netdev_detach_name};
use super::{netdev_get_ifindex_pair, netdev_set_ifindex_pair};
use crate::prelude::*;

#[derive(Default)]
pub struct VxCan {
    pub ifname_peer: Option<String>,
    pub ifindex_peer: Cell<i32>,
}

impl VxCan {
    /// Verified to be there.
    fn ifname_peer(&self) -> &str {
        self.ifname_peer.as_deref().unwrap_or_default()
    }
}

fn netdev_vxcan_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    message.open_container(VXCAN_INFO_PEER)?;
    message.append_string(IFLA_IFNAME, netdev.vxcan()?.ifname_peer())?;
    message.close_container()
}

fn netdev_vxcan_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    match &netdev.vxcan()?.ifname_peer {
        None => Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "VxCan NetDev without peer name configured in {filename}. Ignoring"
        )),
        Some(peer) if **peer == *netdev.ifname => Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "VxCan peer name cannot be the same as the main interface name."
        )),
        Some(_) => Ok(()),
    }
}

fn netdev_vxcan_attach(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    netdev_attach_name(m, netdev, netdev.vxcan()?.ifname_peer())
}

fn netdev_vxcan_detach(m: &mut Manager, netdev: &Rc<NetDev>) {
    if let Ok(v) = netdev.vxcan() {
        netdev_detach_name(m, netdev, v.ifname_peer());
    }
}

fn netdev_vxcan_set_ifindex(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    name: &str,
    ifindex: i32,
) -> Result {
    let v = netdev.vxcan()?;
    netdev_set_ifindex_pair(m, netdev, v.ifname_peer(), &v.ifindex_peer, name, ifindex)
}

fn netdev_vxcan_get_ifindex(netdev: &NetDev, name: &str) -> Option<i32> {
    let v = netdev.vxcan().ok()?;
    netdev_get_ifindex_pair(netdev, v.ifname_peer(), &v.ifindex_peer, name)
}

pub static VXCAN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "VXCAN"],
    init: |_| NetDevData::VxCan(VxCan::default()),
    fill_message_create: Some(netdev_vxcan_fill_message_create),
    config_verify: Some(netdev_vxcan_verify),
    attach: Some(netdev_vxcan_attach),
    detach: Some(netdev_vxcan_detach),
    set_ifindex: Some(netdev_vxcan_set_ifindex),
    get_ifindex: Some(netdev_vxcan_get_ifindex),
    iftype: ARPHRD_CAN,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};
