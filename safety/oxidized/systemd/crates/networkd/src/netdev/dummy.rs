//! `netdev/dummy.c`

use sd_netlink::linux::ARPHRD_ETHER;

use super::NetDevVTable;

pub static DUMMY_VTABLE: NetDevVTable = NetDevVTable {
    can_set_mac: Some(|_| true),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
