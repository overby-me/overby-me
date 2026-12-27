//! `netdev/vcan.c`

use sd_netlink::linux::ARPHRD_CAN;

use super::NetDevVTable;

pub static VCAN_VTABLE: NetDevVTable = NetDevVTable {
    iftype: ARPHRD_CAN,
    ..NetDevVTable::DEFAULT
};
