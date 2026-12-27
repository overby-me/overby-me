//! `netdev/nlmon.c`

use sd_netlink::linux::ARPHRD_NETLINK;

use super::NetDevVTable;
use crate::prelude::*;

fn netdev_nlmon_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    if netdev.hw_addr.take().is_some() {
        log_link_warning!(netdev, "{filename}: MACAddress= is not supported. Ignoring");
    }
    Ok(())
}

pub static NLMON_VTABLE: NetDevVTable = NetDevVTable {
    config_verify: Some(netdev_nlmon_verify),
    iftype: ARPHRD_NETLINK,
    ..NetDevVTable::DEFAULT
};
