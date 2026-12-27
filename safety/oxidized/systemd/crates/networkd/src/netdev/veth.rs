//! `netdev/veth.c`: a pair of ethernet interfaces.

use sd_basic::ether_addr_util::hw_addr_to_string;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::{IFLA_ADDRESS, IFLA_IFNAME, IFLA_MTU, VETH_INFO_PEER};

use super::{
    NetDevData, NetDevVTable, netdev_attach_name, netdev_detach_name, netdev_generate_hw_addr,
};
use super::{netdev_get_ifindex_pair, netdev_set_ifindex_pair};
use crate::prelude::*;

#[derive(Default)]
pub struct Veth {
    pub ifname_peer: Option<String>,
    pub hw_addr_peer: Option<HwAddrData>,
    pub ifindex_peer: Cell<i32>,
}

impl Veth {
    /// Verified to be there.
    fn ifname_peer(&self) -> &str {
        self.ifname_peer.as_deref().unwrap_or_default()
    }
}

fn netdev_veth_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.veth()?;
    message.open_container(VETH_INFO_PEER)?;
    message.append_string(IFLA_IFNAME, v.ifname_peer())?;

    let hw_addr =
        netdev_generate_hw_addr(m, netdev, None, v.ifname_peer(), v.hw_addr_peer.as_ref())?;
    if !hw_addr.bytes().is_empty() {
        log_link_debug!(
            netdev,
            "Using MAC address for peer: {}",
            hw_addr_to_string(&hw_addr)
        );
        message.append_hw_addr(IFLA_ADDRESS, &hw_addr)?;
    }
    if netdev.mtu != 0 {
        message.append_u32(IFLA_MTU, netdev.mtu)?;
    }
    message.close_container()
}

fn netdev_veth_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    match &netdev.veth()?.ifname_peer {
        None => Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "Veth NetDev without peer name configured in {filename}. Ignoring"
        )),
        Some(peer) if **peer == *netdev.ifname => Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "Veth peer name cannot be the same as the main interface name."
        )),
        Some(_) => Ok(()),
    }
}

fn netdev_veth_attach(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    netdev_attach_name(m, netdev, netdev.veth()?.ifname_peer())
}

fn netdev_veth_detach(m: &mut Manager, netdev: &Rc<NetDev>) {
    if let Ok(v) = netdev.veth() {
        netdev_detach_name(m, netdev, v.ifname_peer());
    }
}

fn netdev_veth_set_ifindex(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    name: &str,
    ifindex: i32,
) -> Result {
    let v = netdev.veth()?;
    netdev_set_ifindex_pair(m, netdev, v.ifname_peer(), &v.ifindex_peer, name, ifindex)
}

fn netdev_veth_get_ifindex(netdev: &NetDev, name: &str) -> Option<i32> {
    let v = netdev.veth().ok()?;
    netdev_get_ifindex_pair(netdev, v.ifname_peer(), &v.ifindex_peer, name)
}

pub static VETH_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Peer"],
    init: |_| NetDevData::Veth(Veth::default()),
    fill_message_create: Some(netdev_veth_fill_message_create),
    config_verify: Some(netdev_veth_verify),
    attach: Some(netdev_veth_attach),
    detach: Some(netdev_veth_detach),
    set_ifindex: Some(netdev_veth_set_ifindex),
    get_ifindex: Some(netdev_veth_get_ifindex),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};
