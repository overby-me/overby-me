//! `netlink-types-rtnl.c`: the attributes of `NETLINK_ROUTE`.

use crate::netlink_types::Policy::*;
use crate::netlink_types::{EMPTY, PolicySet, PolicySetUnionByFamily, PolicySetUnionByString};

/// Has no policy, since it is an array of `struct nexthop_grp`.
pub const NHA_GROUP: u16 = 2;

const AF_INET: u16 = libc::AF_INET as u16;
const AF_INET6: u16 = libc::AF_INET6 as u16;

static RTNL_LINK_INFO_DATA: PolicySetUnionByString = PolicySetUnionByString {
    match_attribute: IFLA_INFO_KIND,
    elements: &[
        ("bareudp", &RTNL_LINK_INFO_DATA_BAREUDP),
        ("batadv", &RTNL_LINK_INFO_DATA_BATADV),
        ("bond", &RTNL_LINK_INFO_DATA_BOND),
        ("bridge", &RTNL_LINK_INFO_DATA_BRIDGE),
        ("can", &RTNL_LINK_INFO_DATA_CAN),
        ("erspan", &RTNL_LINK_INFO_DATA_GRE),
        ("geneve", &RTNL_LINK_INFO_DATA_GENEVE),
        ("gre", &RTNL_LINK_INFO_DATA_GRE),
        ("gretap", &RTNL_LINK_INFO_DATA_GRE),
        ("hsr", &RTNL_LINK_INFO_DATA_HSR),
        ("ip6erspan", &RTNL_LINK_INFO_DATA_GRE),
        ("ip6gre", &RTNL_LINK_INFO_DATA_GRE),
        ("ip6gretap", &RTNL_LINK_INFO_DATA_GRE),
        ("ip6tnl", &RTNL_LINK_INFO_DATA_IPTUN),
        ("ipoib", &RTNL_LINK_INFO_DATA_IPOIB),
        ("ipip", &RTNL_LINK_INFO_DATA_IPTUN),
        ("ipvlan", &RTNL_LINK_INFO_DATA_IPVLAN),
        ("ipvtap", &RTNL_LINK_INFO_DATA_IPVLAN),
        ("macsec", &RTNL_LINK_INFO_DATA_MACSEC),
        ("macvlan", &RTNL_LINK_INFO_DATA_MACVLAN),
        ("macvtap", &RTNL_LINK_INFO_DATA_MACVLAN),
        ("sit", &RTNL_LINK_INFO_DATA_SIT),
        ("tun", &RTNL_LINK_INFO_DATA_TUN),
        ("veth", &RTNL_LINK_INFO_DATA_VETH),
        ("vlan", &RTNL_LINK_INFO_DATA_VLAN),
        ("vrf", &RTNL_LINK_INFO_DATA_VRF),
        ("vti", &RTNL_LINK_INFO_DATA_VTI),
        ("vti6", &RTNL_LINK_INFO_DATA_VTI),
        ("vxcan", &RTNL_LINK_INFO_DATA_VXCAN),
        ("vxlan", &RTNL_LINK_INFO_DATA_VXLAN),
        ("xfrm", &RTNL_LINK_INFO_DATA_XFRM),
    ],
};

static RTNL_LINK_INFO_SLAVE_DATA: PolicySetUnionByString = PolicySetUnionByString {
    match_attribute: IFLA_INFO_SLAVE_KIND,
    elements: &[("bridge", &RTNL_BRIDGE_PORT)],
};

static RTNL_PROT_INFO: PolicySetUnionByFamily = PolicySetUnionByFamily(&[
    (libc::AF_BRIDGE, &RTNL_BRIDGE_PORT),
    (libc::AF_INET6, &RTNL_INET6),
]);

static RTNL_AF_SPEC: PolicySetUnionByFamily = PolicySetUnionByFamily(&[
    (libc::AF_UNSPEC, &RTNL_AF_SPEC_UNSPEC),
    (libc::AF_BRIDGE, &RTNL_AF_SPEC_BRIDGE),
]);

static RTNL_TCA_OPTION_DATA: PolicySetUnionByString = PolicySetUnionByString {
    match_attribute: TCA_KIND,
    elements: &[
        ("cake", &RTNL_TCA_OPTION_DATA_CAKE),
        ("codel", &RTNL_TCA_OPTION_DATA_CODEL),
        ("drr", &RTNL_TCA_OPTION_DATA_DRR),
        ("ets", &RTNL_TCA_OPTION_DATA_ETS),
        ("fq", &RTNL_TCA_OPTION_DATA_FQ),
        ("fq_codel", &RTNL_TCA_OPTION_DATA_FQ_CODEL),
        ("fq_pie", &RTNL_TCA_OPTION_DATA_FQ_PIE),
        ("gred", &RTNL_TCA_OPTION_DATA_GRED),
        ("hhf", &RTNL_TCA_OPTION_DATA_HHF),
        ("htb", &RTNL_TCA_OPTION_DATA_HTB),
        ("pie", &RTNL_TCA_OPTION_DATA_PIE),
        ("qfq", &RTNL_TCA_OPTION_DATA_QFQ),
        ("sfb", &RTNL_TCA_OPTION_DATA_SFB),
        ("tbf", &RTNL_TCA_OPTION_DATA_TBF),
    ],
};

policies! {
    RTNL_LINK_INFO_DATA_BAREUDP = {
        IFLA_BAREUDP_PORT = 1 => U16,
        IFLA_BAREUDP_ETHERTYPE = 2 => U16,
        IFLA_BAREUDP_SRCPORT_MIN = 3 => U16,
        IFLA_BAREUDP_MULTIPROTO_MODE = 4 => Flag,
    }
    RTNL_LINK_INFO_DATA_BATADV = {
        IFLA_BATADV_ALGO_NAME = 1 => String(20),
    }
    RTNL_BOND_ARP_IP_TARGET = {
        BOND_ARP_TARGETS_0 = 0 => U32,
        BOND_ARP_TARGETS_1 = 1 => U32,
        BOND_ARP_TARGETS_2 = 2 => U32,
        BOND_ARP_TARGETS_3 = 3 => U32,
        BOND_ARP_TARGETS_4 = 4 => U32,
        BOND_ARP_TARGETS_5 = 5 => U32,
        BOND_ARP_TARGETS_6 = 6 => U32,
        BOND_ARP_TARGETS_7 = 7 => U32,
        BOND_ARP_TARGETS_8 = 8 => U32,
        BOND_ARP_TARGETS_9 = 9 => U32,
        BOND_ARP_TARGETS_10 = 10 => U32,
        BOND_ARP_TARGETS_11 = 11 => U32,
        BOND_ARP_TARGETS_12 = 12 => U32,
        BOND_ARP_TARGETS_13 = 13 => U32,
        BOND_ARP_TARGETS_14 = 14 => U32,
        BOND_ARP_TARGETS_15 = 15 => U32,
    }
    RTNL_BOND_AD_INFO = {
        IFLA_BOND_AD_INFO_AGGREGATOR = 1 => U16,
        IFLA_BOND_AD_INFO_NUM_PORTS = 2 => U16,
        IFLA_BOND_AD_INFO_ACTOR_KEY = 3 => U16,
        IFLA_BOND_AD_INFO_PARTNER_KEY = 4 => U16,
        IFLA_BOND_AD_INFO_PARTNER_MAC = 5 => EtherAddr,
    }
    RTNL_LINK_INFO_DATA_BOND = {
        IFLA_BOND_MODE = 1 => U8,
        IFLA_BOND_ACTIVE_SLAVE = 2 => U32,
        IFLA_BOND_MIIMON = 3 => U32,
        IFLA_BOND_UPDELAY = 4 => U32,
        IFLA_BOND_DOWNDELAY = 5 => U32,
        IFLA_BOND_USE_CARRIER = 6 => U8,
        IFLA_BOND_ARP_INTERVAL = 7 => U32,
        IFLA_BOND_ARP_IP_TARGET = 8 => Nested(&RTNL_BOND_ARP_IP_TARGET, 0),
        IFLA_BOND_ARP_VALIDATE = 9 => U32,
        IFLA_BOND_ARP_ALL_TARGETS = 10 => U32,
        IFLA_BOND_PRIMARY = 11 => U32,
        IFLA_BOND_PRIMARY_RESELECT = 12 => U8,
        IFLA_BOND_FAIL_OVER_MAC = 13 => U8,
        IFLA_BOND_XMIT_HASH_POLICY = 14 => U8,
        IFLA_BOND_RESEND_IGMP = 15 => U32,
        IFLA_BOND_NUM_PEER_NOTIF = 16 => U8,
        IFLA_BOND_ALL_SLAVES_ACTIVE = 17 => U8,
        IFLA_BOND_MIN_LINKS = 18 => U32,
        IFLA_BOND_LP_INTERVAL = 19 => U32,
        IFLA_BOND_PACKETS_PER_SLAVE = 20 => U32,
        IFLA_BOND_AD_LACP_RATE = 21 => U8,
        IFLA_BOND_AD_SELECT = 22 => U8,
        IFLA_BOND_AD_INFO = 23 => Nested(&RTNL_BOND_AD_INFO, 0),
        IFLA_BOND_AD_ACTOR_SYS_PRIO = 24 => U16,
        IFLA_BOND_AD_USER_PORT_KEY = 25 => U16,
        IFLA_BOND_AD_ACTOR_SYSTEM = 26 => EtherAddr,
        IFLA_BOND_TLB_DYNAMIC_LB = 27 => U8,
        IFLA_BOND_PEER_NOTIF_DELAY = 28 => U32,
        IFLA_BOND_MISSED_MAX = 30 => U8,
    }
    RTNL_LINK_INFO_DATA_BRIDGE = {
        IFLA_BR_FORWARD_DELAY = 1 => U32,
        IFLA_BR_HELLO_TIME = 2 => U32,
        IFLA_BR_MAX_AGE = 3 => U32,
        IFLA_BR_AGEING_TIME = 4 => U32,
        IFLA_BR_STP_STATE = 5 => U32,
        IFLA_BR_PRIORITY = 6 => U16,
        IFLA_BR_VLAN_FILTERING = 7 => U8,
        IFLA_BR_VLAN_PROTOCOL = 8 => U16,
        IFLA_BR_GROUP_FWD_MASK = 9 => U16,
        IFLA_BR_ROOT_ID = 10 => Binary,
        IFLA_BR_BRIDGE_ID = 11 => Binary,
        IFLA_BR_ROOT_PORT = 12 => U16,
        IFLA_BR_ROOT_PATH_COST = 13 => U32,
        IFLA_BR_TOPOLOGY_CHANGE = 14 => U8,
        IFLA_BR_TOPOLOGY_CHANGE_DETECTED = 15 => U8,
        IFLA_BR_HELLO_TIMER = 16 => U64,
        IFLA_BR_TCN_TIMER = 17 => U64,
        IFLA_BR_TOPOLOGY_CHANGE_TIMER = 18 => U64,
        IFLA_BR_GC_TIMER = 19 => U64,
        IFLA_BR_GROUP_ADDR = 20 => EtherAddr,
        IFLA_BR_FDB_FLUSH = 21 => Flag,
        IFLA_BR_MCAST_ROUTER = 22 => U8,
        IFLA_BR_MCAST_SNOOPING = 23 => U8,
        IFLA_BR_MCAST_QUERY_USE_IFADDR = 24 => U8,
        IFLA_BR_MCAST_QUERIER = 25 => U8,
        IFLA_BR_MCAST_HASH_ELASTICITY = 26 => U32,
        IFLA_BR_MCAST_HASH_MAX = 27 => U32,
        IFLA_BR_MCAST_LAST_MEMBER_CNT = 28 => U32,
        IFLA_BR_MCAST_STARTUP_QUERY_CNT = 29 => U32,
        IFLA_BR_MCAST_LAST_MEMBER_INTVL = 30 => U64,
        IFLA_BR_MCAST_MEMBERSHIP_INTVL = 31 => U64,
        IFLA_BR_MCAST_QUERIER_INTVL = 32 => U64,
        IFLA_BR_MCAST_QUERY_INTVL = 33 => U64,
        IFLA_BR_MCAST_QUERY_RESPONSE_INTVL = 34 => U64,
        IFLA_BR_MCAST_STARTUP_QUERY_INTVL = 35 => U64,
        IFLA_BR_NF_CALL_IPTABLES = 36 => U8,
        IFLA_BR_NF_CALL_IP6TABLES = 37 => U8,
        IFLA_BR_NF_CALL_ARPTABLES = 38 => U8,
        IFLA_BR_VLAN_DEFAULT_PVID = 39 => U16,
        IFLA_BR_VLAN_STATS_ENABLED = 41 => U8,
        IFLA_BR_MCAST_STATS_ENABLED = 42 => U8,
        IFLA_BR_MCAST_IGMP_VERSION = 43 => U8,
        IFLA_BR_MCAST_MLD_VERSION = 44 => U8,
        IFLA_BR_VLAN_STATS_PER_PORT = 45 => U8,
        IFLA_BR_MULTI_BOOLOPT = 46 => Binary,
        IFLA_BR_FDB_N_LEARNED = 48 => U32,
        IFLA_BR_FDB_MAX_LEARNED = 49 => U32,
    }
    RTNL_LINK_INFO_DATA_CAN = {
        IFLA_CAN_BITTIMING = 1 => Binary,
        IFLA_CAN_BITTIMING_CONST = 2 => Binary,
        IFLA_CAN_CLOCK = 3 => Binary,
        IFLA_CAN_STATE = 4 => U32,
        IFLA_CAN_CTRLMODE = 5 => Binary,
        IFLA_CAN_RESTART_MS = 6 => U32,
        IFLA_CAN_RESTART = 7 => U32,
        IFLA_CAN_BERR_COUNTER = 8 => Binary,
        IFLA_CAN_DATA_BITTIMING = 9 => Binary,
        IFLA_CAN_DATA_BITTIMING_CONST = 10 => Binary,
        IFLA_CAN_TERMINATION = 11 => U16,
        IFLA_CAN_TERMINATION_CONST = 12 => Binary,
        IFLA_CAN_BITRATE_CONST = 13 => Binary,
        IFLA_CAN_DATA_BITRATE_CONST = 14 => Binary,
        IFLA_CAN_BITRATE_MAX = 15 => U32,
    }
    RTNL_LINK_INFO_DATA_GENEVE = {
        IFLA_GENEVE_ID = 1 => U32,
        IFLA_GENEVE_REMOTE = 2 => InAddr,
        IFLA_GENEVE_TTL = 3 => U8,
        IFLA_GENEVE_TOS = 4 => U8,
        IFLA_GENEVE_PORT = 5 => U16,
        IFLA_GENEVE_COLLECT_METADATA = 6 => Flag,
        IFLA_GENEVE_REMOTE6 = 7 => InAddr,
        IFLA_GENEVE_UDP_CSUM = 8 => U8,
        IFLA_GENEVE_UDP_ZERO_CSUM6_TX = 9 => U8,
        IFLA_GENEVE_UDP_ZERO_CSUM6_RX = 10 => U8,
        IFLA_GENEVE_LABEL = 11 => U32,
        IFLA_GENEVE_TTL_INHERIT = 12 => U8,
        IFLA_GENEVE_DF = 13 => U8,
        IFLA_GENEVE_INNER_PROTO_INHERIT = 14 => Flag,
    }
    RTNL_LINK_INFO_DATA_GRE = {
        IFLA_GRE_LINK = 1 => U32,
        IFLA_GRE_IFLAGS = 2 => U16,
        IFLA_GRE_OFLAGS = 3 => U16,
        IFLA_GRE_IKEY = 4 => U32,
        IFLA_GRE_OKEY = 5 => U32,
        IFLA_GRE_LOCAL = 6 => InAddr,
        IFLA_GRE_REMOTE = 7 => InAddr,
        IFLA_GRE_TTL = 8 => U8,
        IFLA_GRE_TOS = 9 => U8,
        IFLA_GRE_PMTUDISC = 10 => U8,
        IFLA_GRE_ENCAP_LIMIT = 11 => U8,
        IFLA_GRE_FLOWINFO = 12 => U32,
        IFLA_GRE_FLAGS = 13 => U32,
        IFLA_GRE_ENCAP_TYPE = 14 => U16,
        IFLA_GRE_ENCAP_FLAGS = 15 => U16,
        IFLA_GRE_ENCAP_SPORT = 16 => U16,
        IFLA_GRE_ENCAP_DPORT = 17 => U16,
        IFLA_GRE_COLLECT_METADATA = 18 => Flag,
        IFLA_GRE_IGNORE_DF = 19 => U8,
        IFLA_GRE_FWMARK = 20 => U32,
        IFLA_GRE_ERSPAN_INDEX = 21 => U32,
        IFLA_GRE_ERSPAN_VER = 22 => U8,
        IFLA_GRE_ERSPAN_DIR = 23 => U8,
        IFLA_GRE_ERSPAN_HWID = 24 => U16,
    }
    RTNL_LINK_INFO_DATA_HSR = {
        IFLA_HSR_SLAVE1 = 1 => U32,
        IFLA_HSR_SLAVE2 = 2 => U32,
        IFLA_HSR_MULTICAST_SPEC = 3 => U8,
        IFLA_HSR_PROTOCOL = 7 => U8,
    }
    RTNL_LINK_INFO_DATA_IPOIB = {
        IFLA_IPOIB_PKEY = 1 => U16,
        IFLA_IPOIB_MODE = 2 => U16,
        IFLA_IPOIB_UMCAST = 3 => U16,
    }
    RTNL_LINK_INFO_DATA_IPVLAN = {
        IFLA_IPVLAN_MODE = 1 => U16,
        IFLA_IPVLAN_FLAGS = 2 => U16,
    }
    RTNL_LINK_INFO_DATA_MACSEC = {
        IFLA_MACSEC_SCI = 1 => U64,
        IFLA_MACSEC_PORT = 2 => U16,
        IFLA_MACSEC_ICV_LEN = 3 => U8,
        IFLA_MACSEC_CIPHER_SUITE = 4 => U64,
        IFLA_MACSEC_WINDOW = 5 => U32,
        IFLA_MACSEC_ENCODING_SA = 6 => U8,
        IFLA_MACSEC_ENCRYPT = 7 => U8,
        IFLA_MACSEC_PROTECT = 8 => U8,
        IFLA_MACSEC_INC_SCI = 9 => U8,
        IFLA_MACSEC_ES = 10 => U8,
        IFLA_MACSEC_SCB = 11 => U8,
        IFLA_MACSEC_REPLAY_PROTECT = 12 => U8,
        IFLA_MACSEC_VALIDATION = 13 => U8,
        IFLA_MACSEC_OFFLOAD = 15 => U8,
    }
    RTNL_MACVLAN_MACADDR = {
        IFLA_MACVLAN_MACADDR = 4 => EtherAddr,
    }
    RTNL_LINK_INFO_DATA_MACVLAN = {
        IFLA_MACVLAN_MODE = 1 => U32,
        IFLA_MACVLAN_FLAGS = 2 => U16,
        IFLA_MACVLAN_MACADDR_MODE = 3 => U32,
        IFLA_MACVLAN_MACADDR_DATA = 5 => Nested(&RTNL_MACVLAN_MACADDR, 0),
        IFLA_MACVLAN_MACADDR_COUNT = 6 => U32,
        IFLA_MACVLAN_BC_QUEUE_LEN = 7 => U32,
        IFLA_MACVLAN_BC_QUEUE_LEN_USED = 8 => U32,
        IFLA_MACVLAN_BC_CUTOFF = 9 => S32,
    }
    RTNL_LINK_INFO_DATA_TUN = {
        IFLA_TUN_OWNER = 1 => U32,
        IFLA_TUN_GROUP = 2 => U32,
        IFLA_TUN_TYPE = 3 => U8,
        IFLA_TUN_PI = 4 => U8,
        IFLA_TUN_VNET_HDR = 5 => U8,
        IFLA_TUN_PERSIST = 6 => U8,
        IFLA_TUN_MULTI_QUEUE = 7 => U8,
        IFLA_TUN_NUM_QUEUES = 8 => U32,
        IFLA_TUN_NUM_DISABLED_QUEUES = 9 => U32,
    }
    RTNL_LINK_INFO_DATA_VETH = {
        VETH_INFO_PEER = 1 => Nested(&RTNL_LINK, 16),
    }
    RTNL_VLAN_QOS_MAP = {
        IFLA_VLAN_QOS_MAPPING = 1 => Binary,
    }
    RTNL_LINK_INFO_DATA_VLAN = {
        IFLA_VLAN_ID = 1 => U16,
        IFLA_VLAN_FLAGS = 2 => Binary,
        IFLA_VLAN_EGRESS_QOS = 3 => Nested(&RTNL_VLAN_QOS_MAP, 0),
        IFLA_VLAN_INGRESS_QOS = 4 => Nested(&RTNL_VLAN_QOS_MAP, 0),
        IFLA_VLAN_PROTOCOL = 5 => U16,
    }
    RTNL_LINK_INFO_DATA_VRF = {
        IFLA_VRF_TABLE = 1 => U32,
    }
    RTNL_LINK_INFO_DATA_VTI = {
        IFLA_VTI_LINK = 1 => U32,
        IFLA_VTI_IKEY = 2 => U32,
        IFLA_VTI_OKEY = 3 => U32,
        IFLA_VTI_LOCAL = 4 => InAddr,
        IFLA_VTI_REMOTE = 5 => InAddr,
        IFLA_VTI_FWMARK = 6 => U32,
    }
    RTNL_LINK_INFO_DATA_VXCAN = {
        VXCAN_INFO_PEER = 1 => Nested(&RTNL_LINK, 16),
    }
    RTNL_LINK_INFO_DATA_VXLAN = {
        IFLA_VXLAN_ID = 1 => U32,
        IFLA_VXLAN_GROUP = 2 => InAddr,
        IFLA_VXLAN_LINK = 3 => U32,
        IFLA_VXLAN_LOCAL = 4 => InAddr,
        IFLA_VXLAN_TTL = 5 => U8,
        IFLA_VXLAN_TOS = 6 => U8,
        IFLA_VXLAN_LEARNING = 7 => U8,
        IFLA_VXLAN_AGEING = 8 => U32,
        IFLA_VXLAN_LIMIT = 9 => U32,
        IFLA_VXLAN_PORT_RANGE = 10 => Binary,
        IFLA_VXLAN_PROXY = 11 => U8,
        IFLA_VXLAN_RSC = 12 => U8,
        IFLA_VXLAN_L2MISS = 13 => U8,
        IFLA_VXLAN_L3MISS = 14 => U8,
        IFLA_VXLAN_PORT = 15 => U16,
        IFLA_VXLAN_GROUP6 = 16 => InAddr,
        IFLA_VXLAN_LOCAL6 = 17 => InAddr,
        IFLA_VXLAN_UDP_CSUM = 18 => U8,
        IFLA_VXLAN_UDP_ZERO_CSUM6_TX = 19 => U8,
        IFLA_VXLAN_UDP_ZERO_CSUM6_RX = 20 => U8,
        IFLA_VXLAN_REMCSUM_TX = 21 => U8,
        IFLA_VXLAN_REMCSUM_RX = 22 => U8,
        IFLA_VXLAN_GBP = 23 => Flag,
        IFLA_VXLAN_REMCSUM_NOPARTIAL = 24 => Flag,
        IFLA_VXLAN_COLLECT_METADATA = 25 => U8,
        IFLA_VXLAN_LABEL = 26 => U32,
        IFLA_VXLAN_GPE = 27 => Flag,
        IFLA_VXLAN_TTL_INHERIT = 28 => Flag,
        IFLA_VXLAN_DF = 29 => U8,
        IFLA_VXLAN_VNIFILTER = 30 => U8,
    }
    RTNL_LINK_INFO_DATA_XFRM = {
        IFLA_XFRM_LINK = 1 => U32,
        IFLA_XFRM_IF_ID = 2 => U32,
    }
    RTNL_BRIDGE_PORT = {
        IFLA_BRPORT_STATE = 1 => U8,
        IFLA_BRPORT_COST = 3 => U32,
        IFLA_BRPORT_PRIORITY = 2 => U16,
        IFLA_BRPORT_MODE = 4 => U8,
        IFLA_BRPORT_GUARD = 5 => U8,
        IFLA_BRPORT_PROTECT = 6 => U8,
        IFLA_BRPORT_FAST_LEAVE = 7 => U8,
        IFLA_BRPORT_LEARNING = 8 => U8,
        IFLA_BRPORT_UNICAST_FLOOD = 9 => U8,
        IFLA_BRPORT_PROXYARP = 10 => U8,
        IFLA_BRPORT_LEARNING_SYNC = 11 => U8,
        IFLA_BRPORT_PROXYARP_WIFI = 12 => U8,
        IFLA_BRPORT_ROOT_ID = 13 => U8,
        IFLA_BRPORT_BRIDGE_ID = 14 => U8,
        IFLA_BRPORT_DESIGNATED_PORT = 15 => U16,
        IFLA_BRPORT_DESIGNATED_COST = 16 => U16,
        IFLA_BRPORT_ID = 17 => U16,
        IFLA_BRPORT_NO = 18 => U16,
        IFLA_BRPORT_TOPOLOGY_CHANGE_ACK = 19 => U8,
        IFLA_BRPORT_CONFIG_PENDING = 20 => U8,
        IFLA_BRPORT_MESSAGE_AGE_TIMER = 21 => U64,
        IFLA_BRPORT_FORWARD_DELAY_TIMER = 22 => U64,
        IFLA_BRPORT_HOLD_TIMER = 23 => U64,
        IFLA_BRPORT_FLUSH = 24 => U8,
        IFLA_BRPORT_MULTICAST_ROUTER = 25 => U8,
        IFLA_BRPORT_PAD = 26 => U8,
        IFLA_BRPORT_MCAST_FLOOD = 27 => U8,
        IFLA_BRPORT_MCAST_TO_UCAST = 28 => U8,
        IFLA_BRPORT_VLAN_TUNNEL = 29 => U8,
        IFLA_BRPORT_BCAST_FLOOD = 30 => U8,
        IFLA_BRPORT_GROUP_FWD_MASK = 31 => U16,
        IFLA_BRPORT_NEIGH_SUPPRESS = 32 => U8,
        IFLA_BRPORT_ISOLATED = 33 => U8,
        IFLA_BRPORT_BACKUP_PORT = 34 => U32,
        IFLA_BRPORT_MRP_RING_OPEN = 35 => U8,
        IFLA_BRPORT_MRP_IN_OPEN = 36 => U8,
        IFLA_BRPORT_MCAST_EHT_HOSTS_LIMIT = 37 => U32,
        IFLA_BRPORT_MCAST_EHT_HOSTS_CNT = 38 => U32,
        IFLA_BRPORT_LOCKED = 39 => U8,
        IFLA_BRPORT_MAB = 40 => U8,
    }
    RTNL_LINK_INFO = {
        IFLA_INFO_KIND = 1 => String(0),
        IFLA_INFO_DATA = 2 => NestedUnionByString(&RTNL_LINK_INFO_DATA),
        IFLA_INFO_XSTATS = 3 => Binary,
        IFLA_INFO_SLAVE_KIND = 4 => String(0),
        IFLA_INFO_SLAVE_DATA = 5 => NestedUnionByString(&RTNL_LINK_INFO_SLAVE_DATA),
    }
    RTNL_INET = {
        IFLA_INET_CONF = 1 => Binary,
    }
    RTNL_INET6 = {
        IFLA_INET6_FLAGS = 1 => U32,
        IFLA_INET6_CONF = 2 => Binary,
        IFLA_INET6_STATS = 3 => Binary,
        IFLA_INET6_CACHEINFO = 5 => Binary,
        IFLA_INET6_ICMP6STATS = 6 => Binary,
        IFLA_INET6_TOKEN = 7 => InAddr,
        IFLA_INET6_ADDR_GEN_MODE = 8 => U8,
    }
    RTNL_AF_SPEC_UNSPEC = {
        AF_INET => Nested(&RTNL_INET, 0),
        AF_INET6 => Nested(&RTNL_INET6, 0),
    }
    RTNL_BRIDGE_VLAN_TUNNEL_INFO = {
        IFLA_BRIDGE_VLAN_TUNNEL_ID = 1 => U32,
        IFLA_BRIDGE_VLAN_TUNNEL_VID = 2 => U16,
        IFLA_BRIDGE_VLAN_TUNNEL_FLAGS = 3 => U16,
    }
    RTNL_BRIDGE_MRP_INSTANCE = {
        IFLA_BRIDGE_MRP_INSTANCE_RING_ID = 1 => U32,
        IFLA_BRIDGE_MRP_INSTANCE_P_IFINDEX = 2 => U32,
        IFLA_BRIDGE_MRP_INSTANCE_S_IFINDEX = 3 => U32,
        IFLA_BRIDGE_MRP_INSTANCE_PRIO = 4 => U16,
    }
    RTNL_BRIDGE_MRP_PORT_STATE = {
        IFLA_BRIDGE_MRP_PORT_STATE_STATE = 1 => U32,
    }
    RTNL_BRIDGE_MRP_PORT_ROLE = {
        IFLA_BRIDGE_MRP_PORT_ROLE_ROLE = 1 => U32,
    }
    RTNL_BRIDGE_MRP_RING_STATE = {
        IFLA_BRIDGE_MRP_RING_STATE_RING_ID = 1 => U32,
        IFLA_BRIDGE_MRP_RING_STATE_STATE = 2 => U32,
    }
    RTNL_BRIDGE_MRP_RING_ROLE = {
        IFLA_BRIDGE_MRP_RING_ROLE_RING_ID = 1 => U32,
        IFLA_BRIDGE_MRP_RING_ROLE_ROLE = 2 => U32,
    }
    RTNL_BRIDGE_MRP_START_TEST = {
        IFLA_BRIDGE_MRP_START_TEST_RING_ID = 1 => U32,
        IFLA_BRIDGE_MRP_START_TEST_INTERVAL = 2 => U32,
        IFLA_BRIDGE_MRP_START_TEST_MAX_MISS = 3 => U32,
        IFLA_BRIDGE_MRP_START_TEST_PERIOD = 4 => U32,
        IFLA_BRIDGE_MRP_START_TEST_MONITOR = 5 => U32,
    }
    RTNL_BRIDGE_MRP_INFO = {
        IFLA_BRIDGE_MRP_INFO_RING_ID = 1 => U32,
        IFLA_BRIDGE_MRP_INFO_P_IFINDEX = 2 => U32,
        IFLA_BRIDGE_MRP_INFO_S_IFINDEX = 3 => U32,
        IFLA_BRIDGE_MRP_INFO_PRIO = 4 => U16,
        IFLA_BRIDGE_MRP_INFO_RING_STATE = 5 => U32,
        IFLA_BRIDGE_MRP_INFO_RING_ROLE = 6 => U32,
        IFLA_BRIDGE_MRP_INFO_TEST_INTERVAL = 7 => U32,
        IFLA_BRIDGE_MRP_INFO_TEST_MAX_MISS = 8 => U32,
        IFLA_BRIDGE_MRP_INFO_TEST_MONITOR = 9 => U32,
        IFLA_BRIDGE_MRP_INFO_I_IFINDEX = 10 => U32,
        IFLA_BRIDGE_MRP_INFO_IN_STATE = 11 => U32,
        IFLA_BRIDGE_MRP_INFO_IN_ROLE = 12 => U32,
        IFLA_BRIDGE_MRP_INFO_IN_TEST_INTERVAL = 13 => U32,
        IFLA_BRIDGE_MRP_INFO_IN_TEST_MAX_MISS = 14 => U32,
    }
    RTNL_BRIDGE_MRP_IN_ROLE = {
        IFLA_BRIDGE_MRP_IN_ROLE_RING_ID = 1 => U32,
        IFLA_BRIDGE_MRP_IN_ROLE_IN_ID = 2 => U16,
        IFLA_BRIDGE_MRP_IN_ROLE_ROLE = 3 => U32,
        IFLA_BRIDGE_MRP_IN_ROLE_I_IFINDEX = 4 => U32,
    }
    RTNL_BRIDGE_MRP_IN_STATE = {
        IFLA_BRIDGE_MRP_IN_STATE_IN_ID = 1 => U32,
        IFLA_BRIDGE_MRP_IN_STATE_STATE = 2 => U32,
    }
    RTNL_BRIDGE_MRP_START_IN_TEST = {
        IFLA_BRIDGE_MRP_START_IN_TEST_IN_ID = 1 => U32,
        IFLA_BRIDGE_MRP_START_IN_TEST_INTERVAL = 2 => U32,
        IFLA_BRIDGE_MRP_START_IN_TEST_MAX_MISS = 3 => U32,
        IFLA_BRIDGE_MRP_START_IN_TEST_PERIOD = 4 => U32,
    }
    RTNL_BRIDGE_MRP = {
        IFLA_BRIDGE_MRP_INSTANCE = 1 => Nested(&RTNL_BRIDGE_MRP_INSTANCE, 0),
        IFLA_BRIDGE_MRP_PORT_STATE = 2 => Nested(&RTNL_BRIDGE_MRP_PORT_STATE, 0),
        IFLA_BRIDGE_MRP_PORT_ROLE = 3 => Nested(&RTNL_BRIDGE_MRP_PORT_ROLE, 0),
        IFLA_BRIDGE_MRP_RING_STATE = 4 => Nested(&RTNL_BRIDGE_MRP_RING_STATE, 0),
        IFLA_BRIDGE_MRP_RING_ROLE = 5 => Nested(&RTNL_BRIDGE_MRP_RING_ROLE, 0),
        IFLA_BRIDGE_MRP_START_TEST = 6 => Nested(&RTNL_BRIDGE_MRP_START_TEST, 0),
        IFLA_BRIDGE_MRP_INFO = 7 => Nested(&RTNL_BRIDGE_MRP_INFO, 0),
        IFLA_BRIDGE_MRP_IN_ROLE = 8 => Nested(&RTNL_BRIDGE_MRP_IN_ROLE, 0),
        IFLA_BRIDGE_MRP_IN_STATE = 9 => Nested(&RTNL_BRIDGE_MRP_IN_STATE, 0),
        IFLA_BRIDGE_MRP_START_IN_TEST = 10 => Nested(&RTNL_BRIDGE_MRP_START_IN_TEST, 0),
    }
    RTNL_BRIDGE_CFM_MEP_CREATE = {
        IFLA_BRIDGE_CFM_MEP_CREATE_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_MEP_CREATE_DOMAIN = 2 => U32,
        IFLA_BRIDGE_CFM_MEP_CREATE_DIRECTION = 3 => U32,
        IFLA_BRIDGE_CFM_MEP_CREATE_IFINDEX = 4 => U32,
    }
    RTNL_BRIDGE_CFM_MEP_DELETE = {
        IFLA_BRIDGE_CFM_MEP_DELETE_INSTANCE = 1 => U32,
    }
    RTNL_BRIDGE_CFM_MEP_CONFIG = {
        IFLA_BRIDGE_CFM_MEP_CONFIG_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_MEP_CONFIG_UNICAST_MAC = 2 => EtherAddr,
        IFLA_BRIDGE_CFM_MEP_CONFIG_MDLEVEL = 3 => U32,
        IFLA_BRIDGE_CFM_MEP_CONFIG_MEPID = 4 => U32,
    }
    RTNL_BRIDGE_CFM_CC_CONFIG = {
        IFLA_BRIDGE_CFM_CC_CONFIG_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_CC_CONFIG_ENABLE = 2 => U32,
        IFLA_BRIDGE_CFM_CC_CONFIG_EXP_INTERVAL = 3 => U32,
        IFLA_BRIDGE_CFM_CC_CONFIG_EXP_MAID = 4 => Binary,
    }
    RTNL_BRIDGE_CFM_CC_PEER_MEP = {
        IFLA_BRIDGE_CFM_CC_PEER_MEP_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_MEPID = 2 => U32,
    }
    RTNL_BRIDGE_CFM_CC_RDI = {
        IFLA_BRIDGE_CFM_CC_RDI_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_CC_RDI_RDI = 2 => U32,
    }
    RTNL_BRIDGE_CFM_CC_CCM_TX = {
        IFLA_BRIDGE_CFM_CC_CCM_TX_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_CC_CCM_TX_DMAC = 2 => EtherAddr,
        IFLA_BRIDGE_CFM_CC_CCM_TX_SEQ_NO_UPDATE = 3 => U32,
        IFLA_BRIDGE_CFM_CC_CCM_TX_PERIOD = 4 => U32,
        IFLA_BRIDGE_CFM_CC_CCM_TX_IF_TLV = 5 => U32,
        IFLA_BRIDGE_CFM_CC_CCM_TX_IF_TLV_VALUE = 6 => U8,
        IFLA_BRIDGE_CFM_CC_CCM_TX_PORT_TLV = 7 => U32,
        IFLA_BRIDGE_CFM_CC_CCM_TX_PORT_TLV_VALUE = 8 => U8,
    }
    RTNL_BRIDGE_CFM_MEP_STATUS = {
        IFLA_BRIDGE_CFM_MEP_STATUS_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_MEP_STATUS_OPCODE_UNEXP_SEEN = 2 => U32,
        IFLA_BRIDGE_CFM_MEP_STATUS_VERSION_UNEXP_SEEN = 3 => U32,
        IFLA_BRIDGE_CFM_MEP_STATUS_RX_LEVEL_LOW_SEEN = 4 => U32,
    }
    RTNL_BRIDGE_CFM_CC_PEER_STATUS = {
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_INSTANCE = 1 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_PEER_MEPID = 2 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_CCM_DEFECT = 3 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_RDI = 4 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_PORT_TLV_VALUE = 5 => U8,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_IF_TLV_VALUE = 6 => U8,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_SEEN = 7 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_TLV_SEEN = 8 => U32,
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_SEQ_UNEXP_SEEN = 9 => U32,
    }
    RTNL_BRIDGE_CFM = {
        IFLA_BRIDGE_CFM_MEP_CREATE = 1 => Nested(&RTNL_BRIDGE_CFM_MEP_CREATE, 0),
        IFLA_BRIDGE_CFM_MEP_DELETE = 2 => Nested(&RTNL_BRIDGE_CFM_MEP_DELETE, 0),
        IFLA_BRIDGE_CFM_MEP_CONFIG = 3 => Nested(&RTNL_BRIDGE_CFM_MEP_CONFIG, 0),
        IFLA_BRIDGE_CFM_CC_CONFIG = 4 => Nested(&RTNL_BRIDGE_CFM_CC_CONFIG, 0),
        IFLA_BRIDGE_CFM_CC_PEER_MEP_ADD = 5 => Nested(&RTNL_BRIDGE_CFM_CC_PEER_MEP, 0),
        IFLA_BRIDGE_CFM_CC_PEER_MEP_REMOVE = 6 => Nested(&RTNL_BRIDGE_CFM_CC_PEER_MEP, 0),
        IFLA_BRIDGE_CFM_CC_RDI = 7 => Nested(&RTNL_BRIDGE_CFM_CC_RDI, 0),
        IFLA_BRIDGE_CFM_CC_CCM_TX = 8 => Nested(&RTNL_BRIDGE_CFM_CC_CCM_TX, 0),
        IFLA_BRIDGE_CFM_MEP_CREATE_INFO = 9 => Nested(&RTNL_BRIDGE_CFM_MEP_CREATE, 0),
        IFLA_BRIDGE_CFM_MEP_CONFIG_INFO = 10 => Nested(&RTNL_BRIDGE_CFM_MEP_CONFIG, 0),
        IFLA_BRIDGE_CFM_CC_CONFIG_INFO = 11 => Nested(&RTNL_BRIDGE_CFM_CC_CONFIG, 0),
        IFLA_BRIDGE_CFM_CC_RDI_INFO = 12 => Nested(&RTNL_BRIDGE_CFM_CC_RDI, 0),
        IFLA_BRIDGE_CFM_CC_CCM_TX_INFO = 13 => Nested(&RTNL_BRIDGE_CFM_CC_CCM_TX, 0),
        IFLA_BRIDGE_CFM_CC_PEER_MEP_INFO = 14 => Nested(&RTNL_BRIDGE_CFM_CC_PEER_MEP, 0),
        IFLA_BRIDGE_CFM_MEP_STATUS_INFO = 15 => Nested(&RTNL_BRIDGE_CFM_MEP_STATUS, 0),
        IFLA_BRIDGE_CFM_CC_PEER_STATUS_INFO = 16 => Nested(&RTNL_BRIDGE_CFM_CC_PEER_STATUS, 0),
    }
    RTNL_AF_SPEC_BRIDGE = {
        IFLA_BRIDGE_FLAGS = 0 => U16,
        IFLA_BRIDGE_MODE = 1 => U16,
        IFLA_BRIDGE_VLAN_INFO = 2 => Binary,
        IFLA_BRIDGE_VLAN_TUNNEL_INFO = 3 => Nested(&RTNL_BRIDGE_VLAN_TUNNEL_INFO, 0),
        IFLA_BRIDGE_MRP = 4 => Nested(&RTNL_BRIDGE_MRP, 0),
        IFLA_BRIDGE_CFM = 5 => Nested(&RTNL_BRIDGE_CFM, 0),
    }
    RTNL_PROP_LIST = {
        IFLA_ALT_IFNAME = 53 => String(127),
    }
    RTNL_VF_VLAN_LIST = {
        IFLA_VF_VLAN_INFO = 1 => Binary,
    }
    RTNL_VF_INFO = {
        IFLA_VF_MAC = 1 => Binary,
        IFLA_VF_VLAN = 2 => Binary,
        IFLA_VF_VLAN_LIST = 12 => Nested(&RTNL_VF_VLAN_LIST, 0),
        IFLA_VF_TX_RATE = 3 => Binary,
        IFLA_VF_SPOOFCHK = 4 => Binary,
        IFLA_VF_RATE = 6 => Binary,
        IFLA_VF_LINK_STATE = 5 => Binary,
        IFLA_VF_RSS_QUERY_EN = 7 => Binary,
        IFLA_VF_TRUST = 9 => Binary,
        IFLA_VF_IB_NODE_GUID = 10 => Binary,
        IFLA_VF_IB_PORT_GUID = 11 => Binary,
    }
    RTNL_VFINFO_LIST = {
        IFLA_VF_INFO = 1 => Nested(&RTNL_VF_INFO, 0),
    }
    RTNL_VF_PORT = {
        IFLA_PORT_VF = 1 => U32,
        IFLA_PORT_PROFILE = 2 => String(0),
        IFLA_PORT_VSI_TYPE = 3 => Binary,
        IFLA_PORT_INSTANCE_UUID = 4 => Binary,
        IFLA_PORT_HOST_UUID = 5 => Binary,
        IFLA_PORT_REQUEST = 6 => U8,
        IFLA_PORT_RESPONSE = 7 => U16,
    }
    RTNL_VF_PORTS = {
        IFLA_VF_PORT = 1 => Nested(&RTNL_VF_PORT, 0),
    }
    RTNL_XDP = {
        IFLA_XDP_FD = 1 => S32,
        IFLA_XDP_ATTACHED = 2 => U8,
        IFLA_XDP_FLAGS = 3 => U32,
        IFLA_XDP_PROG_ID = 4 => U32,
        IFLA_XDP_DRV_PROG_ID = 5 => U32,
        IFLA_XDP_SKB_PROG_ID = 6 => U32,
        IFLA_XDP_HW_PROG_ID = 7 => U32,
        IFLA_XDP_EXPECTED_FD = 8 => S32,
    }
    RTNL_PROTO_DOWN_REASON = {
        IFLA_PROTO_DOWN_REASON_MASK = 1 => U32,
        IFLA_PROTO_DOWN_REASON_VALUE = 2 => U32,
    }
    RTNL_LINK = {
        IFLA_ADDRESS = 1 => EtherAddr,
        IFLA_BROADCAST = 2 => EtherAddr,
        IFLA_IFNAME = 3 => String(15),
        IFLA_MTU = 4 => U32,
        IFLA_LINK = 5 => U32,
        IFLA_QDISC = 6 => String(0),
        IFLA_STATS = 7 => Binary,
        IFLA_MASTER = 10 => U32,
        IFLA_PROTINFO = 12 => NestedUnionByFamily(&RTNL_PROT_INFO),
        IFLA_TXQLEN = 13 => U32,
        IFLA_MAP = 14 => Binary,
        IFLA_WEIGHT = 15 => U32,
        IFLA_OPERSTATE = 16 => U8,
        IFLA_LINKMODE = 17 => U8,
        IFLA_LINKINFO = 18 => Nested(&RTNL_LINK_INFO, 0),
        IFLA_NET_NS_PID = 19 => U32,
        IFLA_IFALIAS = 20 => String(255),
        IFLA_NUM_VF = 21 => U32,
        IFLA_VFINFO_LIST = 22 => Nested(&RTNL_VFINFO_LIST, 0),
        IFLA_STATS64 = 23 => Binary,
        IFLA_VF_PORTS = 24 => Nested(&RTNL_VF_PORTS, 0),
        IFLA_PORT_SELF = 25 => Nested(&RTNL_VF_PORT, 0),
        IFLA_AF_SPEC = 26 => NestedUnionByFamily(&RTNL_AF_SPEC),
        IFLA_GROUP = 27 => U32,
        IFLA_NET_NS_FD = 28 => U32,
        IFLA_EXT_MASK = 29 => U32,
        IFLA_PROMISCUITY = 30 => U32,
        IFLA_NUM_TX_QUEUES = 31 => U32,
        IFLA_NUM_RX_QUEUES = 32 => U32,
        IFLA_CARRIER = 33 => U8,
        IFLA_PHYS_PORT_ID = 34 => Binary,
        IFLA_CARRIER_CHANGES = 35 => U32,
        IFLA_PHYS_SWITCH_ID = 36 => Binary,
        IFLA_LINK_NETNSID = 37 => S32,
        IFLA_PHYS_PORT_NAME = 38 => String(15),
        IFLA_PROTO_DOWN = 39 => U8,
        IFLA_GSO_MAX_SEGS = 40 => U32,
        IFLA_GSO_MAX_SIZE = 41 => U32,
        IFLA_XDP = 43 => Nested(&RTNL_XDP, 0),
        IFLA_EVENT = 44 => U32,
        IFLA_NEW_NETNSID = 45 => S32,
        IFLA_TARGET_NETNSID = 46 => S32,
        IFLA_CARRIER_UP_COUNT = 47 => U32,
        IFLA_CARRIER_DOWN_COUNT = 48 => U32,
        IFLA_NEW_IFINDEX = 49 => S32,
        IFLA_MIN_MTU = 50 => U32,
        IFLA_MAX_MTU = 51 => U32,
        IFLA_PROP_LIST = 52 => Nested(&RTNL_PROP_LIST, 0),
        IFLA_ALT_IFNAME => String(127),
        IFLA_PERM_ADDRESS = 54 => EtherAddr,
        IFLA_PROTO_DOWN_REASON = 55 => Nested(&RTNL_PROTO_DOWN_REASON, 0),
        IFLA_PARENT_DEV_NAME = 56 => String(0),
        IFLA_PARENT_DEV_BUS_NAME = 57 => String(0),
    }
    RTNL_ADDRESS = {
        IFA_ADDRESS = 1 => InAddr,
        IFA_LOCAL = 2 => InAddr,
        IFA_LABEL = 3 => String(15),
        IFA_BROADCAST = 4 => InAddr,
        IFA_ANYCAST = 5 => InAddr,
        IFA_CACHEINFO = 6 => CacheInfo,
        IFA_MULTICAST = 7 => InAddr,
        IFA_FLAGS = 8 => U32,
        IFA_RT_PRIORITY = 9 => U32,
        IFA_TARGET_NETNSID = 10 => S32,
    }
    RTNL_ROUTE_METRICS = {
        RTAX_MTU = 2 => U32,
        RTAX_WINDOW = 3 => U32,
        RTAX_RTT = 4 => U32,
        RTAX_RTTVAR = 5 => U32,
        RTAX_SSTHRESH = 6 => U32,
        RTAX_CWND = 7 => U32,
        RTAX_ADVMSS = 8 => U32,
        RTAX_REORDERING = 9 => U32,
        RTAX_HOPLIMIT = 10 => U32,
        RTAX_INITCWND = 11 => U32,
        RTAX_FEATURES = 12 => U32,
        RTAX_RTO_MIN = 13 => U32,
        RTAX_INITRWND = 14 => U32,
        RTAX_QUICKACK = 15 => U32,
        RTAX_CC_ALGO = 16 => String(0),
        RTAX_FASTOPEN_NO_COOKIE = 17 => U32,
    }
    RTNL_ROUTE = {
        RTA_DST = 1 => InAddr,
        RTA_SRC = 2 => InAddr,
        RTA_IIF = 3 => U32,
        RTA_OIF = 4 => U32,
        RTA_GATEWAY = 5 => InAddr,
        RTA_PRIORITY = 6 => U32,
        RTA_PREFSRC = 7 => InAddr,
        RTA_METRICS = 8 => Nested(&RTNL_ROUTE_METRICS, 0),
        RTA_MULTIPATH = 9 => Binary,
        RTA_FLOW = 11 => U32,
        RTA_CACHEINFO = 12 => Binary,
        RTA_TABLE = 15 => U32,
        RTA_MARK = 16 => U32,
        RTA_MFC_STATS = 17 => U64,
        RTA_VIA = 18 => Binary,
        RTA_NEWDST = 19 => U32,
        RTA_PREF = 20 => U8,
        RTA_ENCAP_TYPE = 21 => U16,
        RTA_ENCAP = 22 => Nested(&EMPTY, 0),
        RTA_EXPIRES = 23 => U32,
        RTA_UID = 25 => U32,
        RTA_TTL_PROPAGATE = 26 => U8,
        RTA_IP_PROTO = 27 => U8,
        RTA_SPORT = 28 => U16,
        RTA_DPORT = 29 => U16,
        RTA_NH_ID = 30 => U32,
    }
    RTNL_NEIGH = {
        NDA_DST = 1 => InAddr,
        NDA_LLADDR = 2 => EtherAddr,
        NDA_CACHEINFO = 3 => Binary,
        NDA_PROBES = 4 => U32,
        NDA_VLAN = 5 => U16,
        NDA_PORT = 6 => U16,
        NDA_VNI = 7 => U32,
        NDA_IFINDEX = 8 => U32,
    }
    RTNL_ADDRLABEL = {
        IFAL_ADDRESS = 1 => InAddr,
        IFAL_LABEL = 2 => U32,
    }
    RTNL_ROUTING_POLICY_RULE = {
        FRA_DST = 1 => InAddr,
        FRA_SRC = 2 => InAddr,
        FRA_IIFNAME = 3 => String(0),
        FRA_GOTO = 4 => U32,
        FRA_PRIORITY = 6 => U32,
        FRA_FWMARK = 10 => U32,
        FRA_FLOW = 11 => U32,
        FRA_TUN_ID = 12 => U64,
        FRA_SUPPRESS_IFGROUP = 13 => U32,
        FRA_SUPPRESS_PREFIXLEN = 14 => U32,
        FRA_TABLE = 15 => U32,
        FRA_FWMASK = 16 => U32,
        FRA_OIFNAME = 17 => String(0),
        FRA_PAD = 18 => U32,
        FRA_L3MDEV = 19 => U8,
        FRA_UID_RANGE = 20 => Binary,
        FRA_PROTOCOL = 21 => U8,
        FRA_IP_PROTO = 22 => U8,
        FRA_SPORT_RANGE = 23 => Binary,
        FRA_DPORT_RANGE = 24 => Binary,
    }
    RTNL_NEXTHOP = {
        NHA_ID = 1 => U32,
        NHA_GROUP_TYPE = 3 => U16,
        NHA_BLACKHOLE = 4 => Flag,
        NHA_OIF = 5 => U32,
        NHA_GATEWAY = 6 => InAddr,
        NHA_ENCAP_TYPE = 7 => U16,
        NHA_ENCAP = 8 => Nested(&EMPTY, 0),
        NHA_GROUPS = 9 => Flag,
        NHA_MASTER = 10 => U32,
        NHA_FDB = 11 => Flag,
    }
    RTNL_TCA_OPTION_DATA_CAKE = {
        TCA_CAKE_BASE_RATE64 = 2 => U64,
        TCA_CAKE_DIFFSERV_MODE = 3 => U32,
        TCA_CAKE_ATM = 4 => U32,
        TCA_CAKE_FLOW_MODE = 5 => U32,
        TCA_CAKE_OVERHEAD = 6 => S32,
        TCA_CAKE_RTT = 7 => U32,
        TCA_CAKE_TARGET = 8 => U32,
        TCA_CAKE_AUTORATE = 9 => U32,
        TCA_CAKE_MEMORY = 10 => U32,
        TCA_CAKE_NAT = 11 => U32,
        TCA_CAKE_RAW = 12 => U32,
        TCA_CAKE_WASH = 13 => U32,
        TCA_CAKE_MPU = 14 => U32,
        TCA_CAKE_INGRESS = 15 => U32,
        TCA_CAKE_ACK_FILTER = 16 => U32,
        TCA_CAKE_SPLIT_GSO = 17 => U32,
        TCA_CAKE_FWMARK = 18 => U32,
    }
    RTNL_TCA_OPTION_DATA_CODEL = {
        TCA_CODEL_TARGET = 1 => U32,
        TCA_CODEL_LIMIT = 2 => U32,
        TCA_CODEL_INTERVAL = 3 => U32,
        TCA_CODEL_ECN = 4 => U32,
        TCA_CODEL_CE_THRESHOLD = 5 => U32,
    }
    RTNL_TCA_OPTION_DATA_DRR = {
        TCA_DRR_QUANTUM = 1 => U32,
    }
    RTNL_TCA_OPTION_DATA_ETS_QUANTA = {
        TCA_ETS_QUANTA_BAND = 4 => U32,
    }
    RTNL_TCA_OPTION_DATA_ETS_PRIO = {
        TCA_ETS_PRIOMAP_BAND = 6 => U8,
    }
    RTNL_TCA_OPTION_DATA_ETS = {
        TCA_ETS_NBANDS = 1 => U8,
        TCA_ETS_NSTRICT = 2 => U8,
        TCA_ETS_QUANTA = 3 => Nested(&RTNL_TCA_OPTION_DATA_ETS_QUANTA, 0),
        TCA_ETS_PRIOMAP = 5 => Nested(&RTNL_TCA_OPTION_DATA_ETS_PRIO, 0),
        TCA_ETS_QUANTA_BAND => U32,
    }
    RTNL_TCA_OPTION_DATA_FQ = {
        TCA_FQ_PLIMIT = 1 => U32,
        TCA_FQ_FLOW_PLIMIT = 2 => U32,
        TCA_FQ_QUANTUM = 3 => U32,
        TCA_FQ_INITIAL_QUANTUM = 4 => U32,
        TCA_FQ_RATE_ENABLE = 5 => U32,
        TCA_FQ_FLOW_DEFAULT_RATE = 6 => U32,
        TCA_FQ_FLOW_MAX_RATE = 7 => U32,
        TCA_FQ_BUCKETS_LOG = 8 => U32,
        TCA_FQ_FLOW_REFILL_DELAY = 9 => U32,
        TCA_FQ_LOW_RATE_THRESHOLD = 11 => U32,
        TCA_FQ_CE_THRESHOLD = 12 => U32,
        TCA_FQ_ORPHAN_MASK = 10 => U32,
    }
    RTNL_TCA_OPTION_DATA_FQ_CODEL = {
        TCA_FQ_CODEL_TARGET = 1 => U32,
        TCA_FQ_CODEL_LIMIT = 2 => U32,
        TCA_FQ_CODEL_INTERVAL = 3 => U32,
        TCA_FQ_CODEL_ECN = 4 => U32,
        TCA_FQ_CODEL_FLOWS = 5 => U32,
        TCA_FQ_CODEL_QUANTUM = 6 => U32,
        TCA_FQ_CODEL_CE_THRESHOLD = 7 => U32,
        TCA_FQ_CODEL_DROP_BATCH_SIZE = 8 => U32,
        TCA_FQ_CODEL_MEMORY_LIMIT = 9 => U32,
    }
    RTNL_TCA_OPTION_DATA_FQ_PIE = {
        TCA_FQ_PIE_LIMIT = 1 => U32,
    }
    RTNL_TCA_OPTION_DATA_GRED = {
        TCA_GRED_DPS = 3 => Binary,
    }
    RTNL_TCA_OPTION_DATA_HHF = {
        TCA_HHF_BACKLOG_LIMIT = 1 => U32,
    }
    RTNL_TCA_OPTION_DATA_HTB = {
        TCA_HTB_PARMS = 1 => Binary,
        TCA_HTB_INIT = 2 => Binary,
        TCA_HTB_CTAB = 3 => Binary,
        TCA_HTB_RTAB = 4 => Binary,
        TCA_HTB_RATE64 = 6 => U64,
        TCA_HTB_CEIL64 = 7 => U64,
    }
    RTNL_TCA_OPTION_DATA_PIE = {
        TCA_PIE_LIMIT = 2 => U32,
    }
    RTNL_TCA_OPTION_DATA_QFQ = {
        TCA_QFQ_WEIGHT = 1 => U32,
        TCA_QFQ_LMAX = 2 => U32,
    }
    RTNL_TCA_OPTION_DATA_SFB = {
        TCA_SFB_PARMS = 1 => Binary,
    }
    RTNL_TCA_OPTION_DATA_TBF = {
        TCA_TBF_PARMS = 1 => Binary,
        TCA_TBF_RTAB = 2 => Binary,
        TCA_TBF_PTAB = 3 => Binary,
        TCA_TBF_RATE64 = 4 => U64,
        TCA_TBF_PRATE64 = 5 => U64,
        TCA_TBF_BURST = 6 => U32,
        TCA_TBF_PBURST = 7 => U32,
    }
    RTNL_TCA = {
        TCA_KIND = 1 => String(0),
        TCA_OPTIONS = 2 => NestedUnionByString(&RTNL_TCA_OPTION_DATA),
        TCA_INGRESS_BLOCK = 13 => U32,
        TCA_EGRESS_BLOCK = 14 => U32,
    }
    RTNL_MDB = {
        MDBA_SET_ENTRY = 1 => Binary,
    }
    RTNL_NSID = {
        NETNSA_FD = 3 => S32,
        NETNSA_NSID = 1 => U32,
    }
    RTNL = {
        RTM_NEWLINK = 16 => Nested(&RTNL_LINK, 16),
        RTM_DELLINK = 17 => Nested(&RTNL_LINK, 16),
        RTM_GETLINK = 18 => Nested(&RTNL_LINK, 16),
        RTM_SETLINK = 19 => Nested(&RTNL_LINK, 16),
        RTM_NEWLINKPROP = 108 => Nested(&RTNL_LINK, 16),
        RTM_DELLINKPROP = 109 => Nested(&RTNL_LINK, 16),
        RTM_GETLINKPROP = 110 => Nested(&RTNL_LINK, 16),
        RTM_NEWADDR = 20 => Nested(&RTNL_ADDRESS, 8),
        RTM_DELADDR = 21 => Nested(&RTNL_ADDRESS, 8),
        RTM_GETADDR = 22 => Nested(&RTNL_ADDRESS, 8),
        RTM_NEWROUTE = 24 => Nested(&RTNL_ROUTE, 12),
        RTM_DELROUTE = 25 => Nested(&RTNL_ROUTE, 12),
        RTM_GETROUTE = 26 => Nested(&RTNL_ROUTE, 12),
        RTM_NEWNEIGH = 28 => Nested(&RTNL_NEIGH, 12),
        RTM_DELNEIGH = 29 => Nested(&RTNL_NEIGH, 12),
        RTM_GETNEIGH = 30 => Nested(&RTNL_NEIGH, 12),
        RTM_NEWADDRLABEL = 72 => Nested(&RTNL_ADDRLABEL, 12),
        RTM_DELADDRLABEL = 73 => Nested(&RTNL_ADDRLABEL, 12),
        RTM_GETADDRLABEL = 74 => Nested(&RTNL_ADDRLABEL, 12),
        RTM_NEWRULE = 32 => Nested(&RTNL_ROUTING_POLICY_RULE, 12),
        RTM_DELRULE = 33 => Nested(&RTNL_ROUTING_POLICY_RULE, 12),
        RTM_GETRULE = 34 => Nested(&RTNL_ROUTING_POLICY_RULE, 12),
        RTM_NEWNEXTHOP = 104 => Nested(&RTNL_NEXTHOP, 8),
        RTM_DELNEXTHOP = 105 => Nested(&RTNL_NEXTHOP, 8),
        RTM_GETNEXTHOP = 106 => Nested(&RTNL_NEXTHOP, 8),
        RTM_NEWQDISC = 36 => Nested(&RTNL_TCA, 20),
        RTM_DELQDISC = 37 => Nested(&RTNL_TCA, 20),
        RTM_GETQDISC = 38 => Nested(&RTNL_TCA, 20),
        RTM_NEWTCLASS = 40 => Nested(&RTNL_TCA, 20),
        RTM_DELTCLASS = 41 => Nested(&RTNL_TCA, 20),
        RTM_GETTCLASS = 42 => Nested(&RTNL_TCA, 20),
        RTM_NEWMDB = 84 => Nested(&RTNL_MDB, 8),
        RTM_DELMDB = 85 => Nested(&RTNL_MDB, 8),
        RTM_GETMDB = 86 => Nested(&RTNL_MDB, 8),
        RTM_NEWNSID = 88 => Nested(&RTNL_NSID, 1),
        RTM_DELNSID = 89 => Nested(&RTNL_NSID, 1),
        RTM_GETNSID = 90 => Nested(&RTNL_NSID, 1),
    }
    RTNL_LINK_INFO_DATA_IPTUN = {
        IFLA_IPTUN_LINK = 1 => U32,
        IFLA_IPTUN_LOCAL = 2 => InAddr,
        IFLA_IPTUN_REMOTE = 3 => InAddr,
        IFLA_IPTUN_TTL = 4 => U8,
        IFLA_IPTUN_TOS = 5 => U8,
        IFLA_IPTUN_ENCAP_LIMIT = 6 => U8,
        IFLA_IPTUN_FLOWINFO = 7 => U32,
        IFLA_IPTUN_FLAGS = 8 => U32,
        IFLA_IPTUN_PROTO = 9 => U8,
        IFLA_IPTUN_PMTUDISC = 10 => U8,
        IFLA_IPTUN_6RD_PREFIX = 11 => InAddr,
        IFLA_IPTUN_6RD_RELAY_PREFIX = 12 => U32,
        IFLA_IPTUN_6RD_PREFIXLEN = 13 => U16,
        IFLA_IPTUN_6RD_RELAY_PREFIXLEN = 14 => U16,
        IFLA_IPTUN_ENCAP_TYPE = 15 => U16,
        IFLA_IPTUN_ENCAP_FLAGS = 16 => U16,
        IFLA_IPTUN_ENCAP_SPORT = 17 => U16,
        IFLA_IPTUN_ENCAP_DPORT = 18 => U16,
        IFLA_IPTUN_COLLECT_METADATA = 19 => Flag,
        IFLA_IPTUN_FWMARK = 20 => U32,
    }
    RTNL_LINK_INFO_DATA_SIT = {
        IFLA_IPTUN_LINK => U32,
        IFLA_IPTUN_LOCAL => InAddr,
        IFLA_IPTUN_REMOTE => InAddr,
        IFLA_IPTUN_TTL => U8,
        IFLA_IPTUN_TOS => U8,
        IFLA_IPTUN_ENCAP_LIMIT => U8,
        IFLA_IPTUN_FLOWINFO => U32,
        IFLA_IPTUN_FLAGS => U16,
        IFLA_IPTUN_PROTO => U8,
        IFLA_IPTUN_PMTUDISC => U8,
        IFLA_IPTUN_6RD_PREFIX => InAddr,
        IFLA_IPTUN_6RD_RELAY_PREFIX => U32,
        IFLA_IPTUN_6RD_PREFIXLEN => U16,
        IFLA_IPTUN_6RD_RELAY_PREFIXLEN => U16,
        IFLA_IPTUN_ENCAP_TYPE => U16,
        IFLA_IPTUN_ENCAP_FLAGS => U16,
        IFLA_IPTUN_ENCAP_SPORT => U16,
        IFLA_IPTUN_ENCAP_DPORT => U16,
        IFLA_IPTUN_COLLECT_METADATA => Flag,
        IFLA_IPTUN_FWMARK => U32,
    }
}
