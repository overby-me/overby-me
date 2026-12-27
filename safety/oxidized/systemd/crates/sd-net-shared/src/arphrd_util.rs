//! `src/basic/arphrd-util.c`: kinds of network interfaces.

use sd_basic::ether_addr_util::{ETH_ALEN, INFINIBAND_ALEN};

const ARPHRD_CISCO: u16 = 513;
const ARPHRD_IP6GRE: u16 = 823;

/// `ARPHRD_*` of linux/if_arp.h.
const NAMES: &[(u16, &str)] = &[
    (0, "NETROM"),
    (1, "ETHER"),
    (2, "EETHER"),
    (3, "AX25"),
    (4, "PRONET"),
    (5, "CHAOS"),
    (6, "IEEE802"),
    (7, "ARCNET"),
    (8, "APPLETLK"),
    (15, "DLCI"),
    (19, "ATM"),
    (23, "METRICOM"),
    (24, "IEEE1394"),
    (27, "EUI64"),
    (32, "INFINIBAND"),
    (256, "SLIP"),
    (257, "CSLIP"),
    (258, "SLIP6"),
    (259, "CSLIP6"),
    (260, "RSRVD"),
    (264, "ADAPT"),
    (270, "ROSE"),
    (271, "X25"),
    (272, "HWX25"),
    (280, "CAN"),
    (290, "MCTP"),
    (512, "PPP"),
    (513, "CISCO"),
    (516, "LAPB"),
    (517, "DDCMP"),
    (518, "RAWHDLC"),
    (519, "RAWIP"),
    (768, "TUNNEL"),
    (769, "TUNNEL6"),
    (770, "FRAD"),
    (771, "SKIP"),
    (772, "LOOPBACK"),
    (773, "LOCALTLK"),
    (774, "FDDI"),
    (775, "BIF"),
    (776, "SIT"),
    (777, "IPDDP"),
    (778, "IPGRE"),
    (779, "PIMREG"),
    (780, "HIPPI"),
    (781, "ASH"),
    (782, "ECONET"),
    (783, "IRDA"),
    (784, "FCPP"),
    (785, "FCAL"),
    (786, "FCPL"),
    (787, "FCFABRIC"),
    (800, "IEEE802_TR"),
    (801, "IEEE80211"),
    (802, "IEEE80211_PRISM"),
    (803, "IEEE80211_RADIOTAP"),
    (804, "IEEE802154"),
    (805, "IEEE802154_MONITOR"),
    (820, "PHONET"),
    (821, "PHONET_PIPE"),
    (822, "CAIF"),
    (823, "IP6GRE"),
    (824, "NETLINK"),
    (825, "6LOWPAN"),
    (826, "VSOCKMON"),
    (65534, "NONE"),
    (65535, "VOID"),
];

/// None for numbers that the kernel does not define.
pub fn arphrd_to_name(id: u16) -> Option<&'static str> {
    NAMES.iter().find(|n| n.0 == id).map(|n| n.1)
}

pub fn arphrd_from_name(name: &str) -> Option<u16> {
    if name == "HDLC" {
        return Some(ARPHRD_CISCO);
    }
    NAMES.iter().find(|n| n.1 == name).map(|n| n.0)
}

/// 0 if it is not known.
pub fn arphrd_to_hw_addr_len(arphrd: u16) -> usize {
    match arphrd {
        libc::ARPHRD_ETHER => ETH_ALEN,
        libc::ARPHRD_INFINIBAND => INFINIBAND_ALEN,
        libc::ARPHRD_TUNNEL | libc::ARPHRD_SIT | libc::ARPHRD_IPGRE => 4,
        libc::ARPHRD_TUNNEL6 | ARPHRD_IP6GRE => 16,
        _ => 0,
    }
}
