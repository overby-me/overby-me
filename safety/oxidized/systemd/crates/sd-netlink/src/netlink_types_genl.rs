//! `netlink-types-genl.c`: the attributes of the families of `NETLINK_GENERIC`.

use crate::netlink_types::Policy::*;
use crate::netlink_types::PolicySet;

pub const CTRL_GENL_NAME: &str = "nlctrl";
pub const BATADV_NL_NAME: &str = "batadv";
pub const FOU_GENL_NAME: &str = "fou";
pub const L2TP_GENL_NAME: &str = "l2tp";
pub const MACSEC_GENL_NAME: &str = "macsec";
pub const NETLBL_NLTYPE_UNLABELED_NAME: &str = "NLBL_UNLBL";
pub const NFC_GENL_NAME: &str = "nfc";
pub const NL80211_GENL_NAME: &str = "nl80211";
pub const WG_GENL_NAME: &str = "wireguard";

pub(crate) static GENL: &[(&str, &PolicySet)] = &[
    (CTRL_GENL_NAME, &GENL_CTRL),
    (BATADV_NL_NAME, &GENL_BATADV),
    (FOU_GENL_NAME, &GENL_FOU),
    (L2TP_GENL_NAME, &GENL_L2TP),
    (MACSEC_GENL_NAME, &GENL_MACSEC),
    (NETLBL_NLTYPE_UNLABELED_NAME, &GENL_NETLABEL),
    (NL80211_GENL_NAME, &GENL_NL80211),
    (WG_GENL_NAME, &GENL_WIREGUARD),
];

/// Upstream does not have these. NFC is for sd-fido2.
pub(crate) static GENL_OF_OTHERS: &[(&str, &PolicySet)] = &[(NFC_GENL_NAME, &GENL_NFC)];

policies! {
    GENL_CTRL_MCAST_GROUP = {
        CTRL_ATTR_MCAST_GRP_NAME = 1 => String(0),
        CTRL_ATTR_MCAST_GRP_ID = 2 => U32,
    }
    GENL_CTRL_OPS = {
        CTRL_ATTR_OP_ID = 1 => U32,
        CTRL_ATTR_OP_FLAGS = 2 => U32,
    }
    GENL_CTRL = {
        CTRL_ATTR_FAMILY_ID = 1 => U16,
        CTRL_ATTR_FAMILY_NAME = 2 => String(0),
        CTRL_ATTR_VERSION = 3 => U32,
        CTRL_ATTR_HDRSIZE = 4 => U32,
        CTRL_ATTR_MAXATTR = 5 => U32,
        CTRL_ATTR_OPS = 6 => Nested(&GENL_CTRL_OPS, 0),
        CTRL_ATTR_MCAST_GROUPS = 7 => Nested(&GENL_CTRL_MCAST_GROUP, 0),
        CTRL_ATTR_OP = 10 => U32,
    }
    GENL_NFC = {
        NFC_ATTR_DEVICE_INDEX = 1 => U32,
        NFC_ATTR_PROTOCOLS = 3 => U32,
        NFC_ATTR_TARGET_INDEX = 4 => U32,
    }
    GENL_BATADV = {
        BATADV_ATTR_VERSION = 1 => String(0),
        BATADV_ATTR_ALGO_NAME = 2 => String(0),
        BATADV_ATTR_MESH_IFINDEX = 3 => U32,
        BATADV_ATTR_MESH_IFNAME = 4 => String(16),
        BATADV_ATTR_MESH_ADDRESS = 5 => EtherAddr,
        BATADV_ATTR_HARD_IFINDEX = 6 => U32,
        BATADV_ATTR_HARD_IFNAME = 7 => String(16),
        BATADV_ATTR_HARD_ADDRESS = 8 => EtherAddr,
        BATADV_ATTR_ORIG_ADDRESS = 9 => EtherAddr,
        BATADV_ATTR_TPMETER_RESULT = 10 => U8,
        BATADV_ATTR_TPMETER_TEST_TIME = 11 => U32,
        BATADV_ATTR_TPMETER_BYTES = 12 => U64,
        BATADV_ATTR_TPMETER_COOKIE = 13 => U32,
        BATADV_ATTR_ACTIVE = 15 => Flag,
        BATADV_ATTR_TT_ADDRESS = 16 => EtherAddr,
        BATADV_ATTR_TT_TTVN = 17 => U8,
        BATADV_ATTR_TT_LAST_TTVN = 18 => U8,
        BATADV_ATTR_TT_CRC32 = 19 => U32,
        BATADV_ATTR_TT_VID = 20 => U16,
        BATADV_ATTR_TT_FLAGS = 21 => U32,
        BATADV_ATTR_FLAG_BEST = 22 => Flag,
        BATADV_ATTR_LAST_SEEN_MSECS = 23 => U32,
        BATADV_ATTR_NEIGH_ADDRESS = 24 => EtherAddr,
        BATADV_ATTR_TQ = 25 => U8,
        BATADV_ATTR_THROUGHPUT = 26 => U32,
        BATADV_ATTR_BANDWIDTH_UP = 27 => U32,
        BATADV_ATTR_BANDWIDTH_DOWN = 28 => U32,
        BATADV_ATTR_ROUTER = 29 => EtherAddr,
        BATADV_ATTR_BLA_OWN = 30 => Flag,
        BATADV_ATTR_BLA_ADDRESS = 31 => EtherAddr,
        BATADV_ATTR_BLA_VID = 32 => U16,
        BATADV_ATTR_BLA_BACKBONE = 33 => EtherAddr,
        BATADV_ATTR_BLA_CRC = 34 => U16,
        BATADV_ATTR_DAT_CACHE_IP4ADDRESS = 35 => U32,
        BATADV_ATTR_DAT_CACHE_HWADDRESS = 36 => EtherAddr,
        BATADV_ATTR_DAT_CACHE_VID = 37 => U16,
        BATADV_ATTR_MCAST_FLAGS = 38 => U32,
        BATADV_ATTR_MCAST_FLAGS_PRIV = 39 => U32,
        BATADV_ATTR_VLANID = 40 => U16,
        BATADV_ATTR_AGGREGATED_OGMS_ENABLED = 41 => U8,
        BATADV_ATTR_AP_ISOLATION_ENABLED = 42 => U8,
        BATADV_ATTR_ISOLATION_MARK = 43 => U32,
        BATADV_ATTR_ISOLATION_MASK = 44 => U32,
        BATADV_ATTR_BONDING_ENABLED = 45 => U8,
        BATADV_ATTR_BRIDGE_LOOP_AVOIDANCE_ENABLED = 46 => U8,
        BATADV_ATTR_DISTRIBUTED_ARP_TABLE_ENABLED = 47 => U8,
        BATADV_ATTR_FRAGMENTATION_ENABLED = 48 => U8,
        BATADV_ATTR_GW_BANDWIDTH_DOWN = 49 => U32,
        BATADV_ATTR_GW_BANDWIDTH_UP = 50 => U32,
        BATADV_ATTR_GW_MODE = 51 => U8,
        BATADV_ATTR_GW_SEL_CLASS = 52 => U32,
        BATADV_ATTR_HOP_PENALTY = 53 => U8,
        BATADV_ATTR_LOG_LEVEL = 54 => U32,
        BATADV_ATTR_MULTICAST_FORCEFLOOD_ENABLED = 55 => U8,
        BATADV_ATTR_MULTICAST_FANOUT = 60 => U32,
        BATADV_ATTR_NETWORK_CODING_ENABLED = 56 => U8,
        BATADV_ATTR_ORIG_INTERVAL = 57 => U32,
        BATADV_ATTR_ELP_INTERVAL = 58 => U32,
        BATADV_ATTR_THROUGHPUT_OVERRIDE = 59 => U32,
    }
    GENL_FOU = {
        FOU_ATTR_PORT = 1 => U16,
        FOU_ATTR_AF = 2 => U8,
        FOU_ATTR_IPPROTO = 3 => U8,
        FOU_ATTR_TYPE = 4 => U8,
        FOU_ATTR_REMCSUM_NOPARTIAL = 5 => Flag,
        FOU_ATTR_LOCAL_V4 = 6 => InAddr,
        FOU_ATTR_PEER_V4 = 8 => InAddr,
        FOU_ATTR_LOCAL_V6 = 7 => InAddr,
        FOU_ATTR_PEER_V6 = 9 => InAddr,
        FOU_ATTR_PEER_PORT = 10 => U16,
        FOU_ATTR_IFINDEX = 11 => U32,
    }
    GENL_L2TP = {
        L2TP_ATTR_PW_TYPE = 1 => U16,
        L2TP_ATTR_ENCAP_TYPE = 2 => U16,
        L2TP_ATTR_OFFSET = 3 => U16,
        L2TP_ATTR_DATA_SEQ = 4 => U16,
        L2TP_ATTR_L2SPEC_TYPE = 5 => U8,
        L2TP_ATTR_L2SPEC_LEN = 6 => U8,
        L2TP_ATTR_PROTO_VERSION = 7 => U8,
        L2TP_ATTR_IFNAME = 8 => String(0),
        L2TP_ATTR_CONN_ID = 9 => U32,
        L2TP_ATTR_PEER_CONN_ID = 10 => U32,
        L2TP_ATTR_SESSION_ID = 11 => U32,
        L2TP_ATTR_PEER_SESSION_ID = 12 => U32,
        L2TP_ATTR_UDP_CSUM = 13 => U8,
        L2TP_ATTR_VLAN_ID = 14 => U16,
        L2TP_ATTR_RECV_SEQ = 18 => U8,
        L2TP_ATTR_SEND_SEQ = 19 => U8,
        L2TP_ATTR_LNS_MODE = 20 => U8,
        L2TP_ATTR_USING_IPSEC = 21 => U8,
        L2TP_ATTR_FD = 23 => U32,
        L2TP_ATTR_IP_SADDR = 24 => InAddr,
        L2TP_ATTR_IP_DADDR = 25 => InAddr,
        L2TP_ATTR_UDP_SPORT = 26 => U16,
        L2TP_ATTR_UDP_DPORT = 27 => U16,
        L2TP_ATTR_IP6_SADDR = 31 => InAddr,
        L2TP_ATTR_IP6_DADDR = 32 => InAddr,
        L2TP_ATTR_UDP_ZERO_CSUM6_TX = 33 => Flag,
        L2TP_ATTR_UDP_ZERO_CSUM6_RX = 34 => Flag,
    }
    GENL_MACSEC_RXSC = {
        MACSEC_RXSC_ATTR_SCI = 1 => U64,
    }
    GENL_MACSEC_SA = {
        MACSEC_SA_ATTR_AN = 1 => U8,
        MACSEC_SA_ATTR_ACTIVE = 2 => U8,
        MACSEC_SA_ATTR_PN = 3 => U32,
        MACSEC_SA_ATTR_KEYID = 5 => Binary,
        MACSEC_SA_ATTR_KEY = 4 => Binary,
    }
    GENL_MACSEC = {
        MACSEC_ATTR_IFINDEX = 1 => U32,
        MACSEC_ATTR_RXSC_CONFIG = 2 => Nested(&GENL_MACSEC_RXSC, 0),
        MACSEC_ATTR_SA_CONFIG = 3 => Nested(&GENL_MACSEC_SA, 0),
    }
    GENL_NETLABEL = {
        NLBL_UNLABEL_A_IPV4ADDR = 4 => InAddr,
        NLBL_UNLABEL_A_IPV4MASK = 5 => InAddr,
        NLBL_UNLABEL_A_IPV6ADDR = 2 => InAddr,
        NLBL_UNLABEL_A_IPV6MASK = 3 => InAddr,
        NLBL_UNLABEL_A_IFACE = 6 => String(15),
        NLBL_UNLABEL_A_SECCTX = 7 => String(0),
    }
    GENL_NL80211 = {
        NL80211_ATTR_WIPHY = 1 => U32,
        NL80211_ATTR_WIPHY_NAME = 2 => String(0),
        NL80211_ATTR_IFINDEX = 3 => U32,
        NL80211_ATTR_IFNAME = 4 => String(15),
        NL80211_ATTR_IFTYPE = 5 => U32,
        NL80211_ATTR_MAC = 6 => EtherAddr,
        NL80211_ATTR_SSID = 52 => Binary,
        NL80211_ATTR_STATUS_CODE = 72 => U16,
        NL80211_ATTR_4ADDR = 83 => U8,
        NL80211_ATTR_NETNS_FD = 219 => U32,
    }
    GENL_WIREGUARD_ALLOWEDIP = {
        WGALLOWEDIP_A_FAMILY = 1 => U16,
        WGALLOWEDIP_A_IPADDR = 2 => InAddr,
        WGALLOWEDIP_A_CIDR_MASK = 3 => U8,
    }
    GENL_WIREGUARD_PEER = {
        WGPEER_A_PUBLIC_KEY = 1 => Binary,
        WGPEER_A_FLAGS = 3 => U32,
        WGPEER_A_PRESHARED_KEY = 2 => Binary,
        WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL = 5 => U16,
        WGPEER_A_ENDPOINT = 4 => Sockaddr,
        WGPEER_A_ALLOWEDIPS = 9 => Nested(&GENL_WIREGUARD_ALLOWEDIP, 0),
    }
    GENL_WIREGUARD = {
        WGDEVICE_A_IFINDEX = 1 => U32,
        WGDEVICE_A_IFNAME = 2 => String(15),
        WGDEVICE_A_FLAGS = 5 => U32,
        WGDEVICE_A_PRIVATE_KEY = 3 => Binary,
        WGDEVICE_A_LISTEN_PORT = 6 => U16,
        WGDEVICE_A_FWMARK = 7 => U32,
        WGDEVICE_A_PEERS = 8 => Nested(&GENL_WIREGUARD_PEER, 0),
    }
}
