//! `netdev/ifb.c`: intermediate functional blocks.

use sd_netlink::linux::ARPHRD_ETHER;

use super::NetDevVTable;

pub static IFB_VTABLE: NetDevVTable = NetDevVTable {
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
