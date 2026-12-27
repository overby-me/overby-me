//! Constants of the kernel's headers that are not attributes: the values that these have, commands and flags.
//!
//! They have the types of the attributes and header fields that they are used with, unlike those of the same name in
//! `libc`. The numbers of attributes are in [`netlink_types_rtnl`](crate::netlink_types_rtnl),
//! [`netlink_types_genl`](crate::netlink_types_genl) and [`netlink_types_nfnl`](crate::netlink_types_nfnl).

pub const ARPHRD_ETHER: u16 = 1;
pub const ARPHRD_INFINIBAND: u16 = 32;
pub const ARPHRD_CAN: u16 = 280;
pub const ARPHRD_RAWIP: u16 = 519;
pub const ARPHRD_TUNNEL: u16 = 768;
pub const ARPHRD_TUNNEL6: u16 = 769;
pub const ARPHRD_SIT: u16 = 776;
pub const ARPHRD_IPGRE: u16 = 778;
pub const ARPHRD_IP6GRE: u16 = 823;
pub const ARPHRD_NETLINK: u16 = 824;
pub const ARPHRD_NONE: u16 = 65534;

pub const AUTONEG_DISABLE: u8 = 0;
pub const AUTONEG_ENABLE: u8 = 1;

pub const BATADV_CMD_SET_MESH: u8 = 15;

pub const BATADV_GW_MODE_OFF: u8 = 0;
pub const BATADV_GW_MODE_CLIENT: u8 = 1;
pub const BATADV_GW_MODE_SERVER: u8 = 2;

pub const BOND_MODE_ROUNDROBIN: u8 = 0;
pub const BOND_MODE_ACTIVEBACKUP: u8 = 1;
pub const BOND_MODE_XOR: u8 = 2;
pub const BOND_MODE_BROADCAST: u8 = 3;
pub const BOND_MODE_8023AD: u8 = 4;
pub const BOND_MODE_TLB: u8 = 5;
pub const BOND_MODE_ALB: u8 = 6;

pub const BOND_XMIT_POLICY_LAYER2: u8 = 0;
pub const BOND_XMIT_POLICY_LAYER34: u8 = 1;
pub const BOND_XMIT_POLICY_LAYER23: u8 = 2;
pub const BOND_XMIT_POLICY_ENCAP23: u8 = 3;
pub const BOND_XMIT_POLICY_ENCAP34: u8 = 4;

// The number of a bit.
pub const BR_BOOLOPT_NO_LL_LEARN: u32 = 0;

pub const BRIDGE_FLAGS_SELF: u16 = 2;
pub const BRIDGE_VLAN_INFO_PVID: u16 = 0x2;
pub const BRIDGE_VLAN_INFO_UNTAGGED: u16 = 0x4;
pub const BRIDGE_VLAN_INFO_RANGE_BEGIN: u16 = 0x8;
pub const BRIDGE_VLAN_INFO_RANGE_END: u16 = 0x10;

pub const BR_STATE_DISABLED: u8 = 0;
pub const BR_STATE_LISTENING: u8 = 1;
pub const BR_STATE_LEARNING: u8 = 2;
pub const BR_STATE_FORWARDING: u8 = 3;
pub const BR_STATE_BLOCKING: u8 = 4;

pub const CAKE_ACK_NONE: u32 = 0;
pub const CAKE_ACK_FILTER: u32 = 1;
pub const CAKE_ACK_AGGRESSIVE: u32 = 2;

pub const CAKE_ATM_NONE: u32 = 0;
pub const CAKE_ATM_ATM: u32 = 1;
pub const CAKE_ATM_PTM: u32 = 2;

pub const CAKE_DIFFSERV_DIFFSERV3: u32 = 0;
pub const CAKE_DIFFSERV_DIFFSERV4: u32 = 1;
pub const CAKE_DIFFSERV_DIFFSERV8: u32 = 2;
pub const CAKE_DIFFSERV_BESTEFFORT: u32 = 3;
pub const CAKE_DIFFSERV_PRECEDENCE: u32 = 4;

pub const CAKE_FLOW_NONE: u32 = 0;
pub const CAKE_FLOW_SRC_IP: u32 = 1;
pub const CAKE_FLOW_DST_IP: u32 = 2;
pub const CAKE_FLOW_HOSTS: u32 = 3;
pub const CAKE_FLOW_FLOWS: u32 = 4;
pub const CAKE_FLOW_DUAL_SRC: u32 = 5;
pub const CAKE_FLOW_DUAL_DST: u32 = 6;
pub const CAKE_FLOW_TRIPLE: u32 = 7;

pub const CAN_CTRLMODE_LOOPBACK: u32 = 0x1;
pub const CAN_CTRLMODE_LISTENONLY: u32 = 0x2;
pub const CAN_CTRLMODE_3_SAMPLES: u32 = 0x4;
pub const CAN_CTRLMODE_ONE_SHOT: u32 = 0x8;
pub const CAN_CTRLMODE_BERR_REPORTING: u32 = 0x10;
pub const CAN_CTRLMODE_FD: u32 = 0x20;
pub const CAN_CTRLMODE_PRESUME_ACK: u32 = 0x40;
pub const CAN_CTRLMODE_FD_NON_ISO: u32 = 0x80;
pub const CAN_CTRLMODE_CC_LEN8_DLC: u32 = 0x100;

pub const ETH_P_IP: u16 = 0x800;
pub const ETH_P_ARP: u16 = 0x806;
pub const ETH_P_8021Q: u16 = 0x8100;
pub const ETH_P_IPV6: u16 = 0x86dd;
pub const ETH_P_MPLS_UC: u16 = 0x8847;
pub const ETH_P_MPLS_MC: u16 = 0x8848;
pub const ETH_P_8021AD: u16 = 0x88a8;
pub const ETH_P_LLDP: u16 = 0x88cc;

pub const FIB_RULE_PERMANENT: u32 = 1;
pub const FIB_RULE_INVERT: u32 = 2;

pub const FOU_CMD_ADD: u8 = 1;

pub const FOU_ENCAP_UNSPEC: u8 = 0;
pub const FOU_ENCAP_DIRECT: u8 = 1;
pub const FOU_ENCAP_GUE: u8 = 2;

pub const FR_ACT_TO_TBL: u8 = 1;
pub const FR_ACT_GOTO: u8 = 2;
pub const FR_ACT_NOP: u8 = 3;
pub const FR_ACT_BLACKHOLE: u8 = 6;
pub const FR_ACT_UNREACHABLE: u8 = 7;
pub const FR_ACT_PROHIBIT: u8 = 8;

pub const GENEVE_DF_UNSET: u8 = 0;
pub const GENEVE_DF_SET: u8 = 1;
pub const GENEVE_DF_INHERIT: u8 = 2;

// These are in network byte order.
pub const GRE_SEQ: u16 = 0x1000u16.to_be();
pub const GRE_KEY: u16 = 0x2000u16.to_be();

pub const HSR_PROTOCOL_HSR: u8 = 0;
pub const HSR_PROTOCOL_PRP: u8 = 1;

pub const IFA_F_SECONDARY: u32 = 0x1;
pub const IFA_F_NODAD: u32 = 0x2;
pub const IFA_F_OPTIMISTIC: u32 = 0x4;
pub const IFA_F_DADFAILED: u32 = 0x8;
pub const IFA_F_HOMEADDRESS: u32 = 0x10;
pub const IFA_F_DEPRECATED: u32 = 0x20;
pub const IFA_F_TENTATIVE: u32 = 0x40;
pub const IFA_F_PERMANENT: u32 = 0x80;
pub const IFA_F_MANAGETEMPADDR: u32 = 0x100;
pub const IFA_F_NOPREFIXROUTE: u32 = 0x200;
pub const IFA_F_MCAUTOJOIN: u32 = 0x400;
pub const IFA_F_STABLE_PRIVACY: u32 = 0x800;

pub const IFF_UP: u32 = 0x1;
pub const IFF_BROADCAST: u32 = 0x2;
pub const IFF_DEBUG: u32 = 0x4;
pub const IFF_LOOPBACK: u32 = 0x8;
pub const IFF_POINTOPOINT: u32 = 0x10;
pub const IFF_NOTRAILERS: u32 = 0x20;
pub const IFF_RUNNING: u32 = 0x40;
pub const IFF_NOARP: u32 = 0x80;
pub const IFF_PROMISC: u32 = 0x100;
pub const IFF_ALLMULTI: u32 = 0x200;
pub const IFF_MASTER: u32 = 0x400;
pub const IFF_SLAVE: u32 = 0x800;
pub const IFF_MULTICAST: u32 = 0x1000;
pub const IFF_PORTSEL: u32 = 0x2000;
pub const IFF_AUTOMEDIA: u32 = 0x4000;
pub const IFF_DYNAMIC: u32 = 0x8000;
pub const IFF_LOWER_UP: u32 = 0x10000;
pub const IFF_DORMANT: u32 = 0x20000;
pub const IFF_ECHO: u32 = 0x40000;

// For `ifr_flags` with TUNSETIFF and TUNSETQUEUE.
pub const IFF_TUN: u32 = 0x1;
pub const IFF_TAP: u32 = 0x2;
pub const IFF_MULTI_QUEUE: u32 = 0x100;
pub const IFF_DETACH_QUEUE: u32 = 0x400;
pub const IFF_NO_PI: u32 = 0x1000;
pub const IFF_VNET_HDR: u32 = 0x4000;

pub const IFLA_VF_LINK_STATE_AUTO: u32 = 0;
pub const IFLA_VF_LINK_STATE_ENABLE: u32 = 1;
pub const IFLA_VF_LINK_STATE_DISABLE: u32 = 2;

pub const IF_OPER_UNKNOWN: u8 = 0;
pub const IF_OPER_NOTPRESENT: u8 = 1;
pub const IF_OPER_DOWN: u8 = 2;
pub const IF_OPER_LOWERLAYERDOWN: u8 = 3;
pub const IF_OPER_TESTING: u8 = 4;
pub const IF_OPER_DORMANT: u8 = 5;
pub const IF_OPER_UP: u8 = 6;

pub const IN6_ADDR_GEN_MODE_EUI64: u8 = 0;
pub const IN6_ADDR_GEN_MODE_NONE: u8 = 1;
pub const IN6_ADDR_GEN_MODE_STABLE_PRIVACY: u8 = 2;
pub const IN6_ADDR_GEN_MODE_RANDOM: u8 = 3;

pub const INFINIBAND_ALEN: usize = 20;

pub const IP6_RT_PRIO_USER: u32 = 1024;

pub const IP6_TNL_F_IGN_ENCAP_LIMIT: u32 = 0x1;
pub const IP6_TNL_F_USE_ORIG_FLOWLABEL: u32 = 0x4;
pub const IP6_TNL_F_RCV_DSCP_COPY: u32 = 0x10;
pub const IP6_TNL_F_ALLOW_LOCAL_REMOTE: u32 = 0x40;

pub const IPOIB_MODE_DATAGRAM: u16 = 0;
pub const IPOIB_MODE_CONNECTED: u16 = 1;

pub const IPV6_DEFAULT_TNL_ENCAP_LIMIT: u8 = 4;

pub const IPV6_MIN_MTU: u32 = 1280;

pub const IPVLAN_F_PRIVATE: u16 = 1;
pub const IPVLAN_F_VEPA: u16 = 2;

pub const IPVLAN_MODE_L2: u16 = 0;
pub const IPVLAN_MODE_L3: u16 = 1;
pub const IPVLAN_MODE_L3S: u16 = 2;

pub const L2TP_CMD_TUNNEL_CREATE: u8 = 1;
pub const L2TP_CMD_SESSION_CREATE: u8 = 5;

pub const L2TP_ENCAPTYPE_UDP: u16 = 0;
pub const L2TP_ENCAPTYPE_IP: u16 = 1;

pub const L2TP_L2SPECTYPE_NONE: u8 = 0;
pub const L2TP_L2SPECTYPE_DEFAULT: u8 = 1;

pub const L2TP_PWTYPE_ETH: u16 = 5;

pub const MACSEC_CMD_ADD_RXSC: u8 = 1;
pub const MACSEC_CMD_ADD_TXSA: u8 = 4;
pub const MACSEC_CMD_ADD_RXSA: u8 = 7;

pub const MACSEC_KEYID_LEN: usize = 16;

pub const MACVLAN_FLAG_NOPROMISC: u16 = 1;

pub const MACVLAN_MACADDR_SET: u32 = 3;

pub const MACVLAN_MODE_PRIVATE: u32 = 1;
pub const MACVLAN_MODE_VEPA: u32 = 2;
pub const MACVLAN_MODE_BRIDGE: u32 = 4;
pub const MACVLAN_MODE_PASSTHRU: u32 = 8;
pub const MACVLAN_MODE_SOURCE: u32 = 16;

#[expect(non_upper_case_globals, reason = "the name in the header")]
pub const MAX_DPs: usize = 16;

pub const MDB_TEMPORARY: u8 = 0;
pub const MDB_PERMANENT: u8 = 1;

pub const MDB_RTR_TYPE_DISABLED: u8 = 0;
pub const MDB_RTR_TYPE_TEMP_QUERY: u8 = 1;
pub const MDB_RTR_TYPE_PERM: u8 = 2;
pub const MDB_RTR_TYPE_TEMP: u8 = 3;

pub const NET_NAME_ENUM: u8 = 1;
pub const NET_ADDR_SET: u8 = 3;

pub const NF_INET_PRE_ROUTING: u8 = 0;
pub const NF_INET_LOCAL_OUT: u8 = 3;
pub const NF_INET_POST_ROUTING: u8 = 4;

pub const NF_IP_PRI_NAT_DST: i32 = -100;
pub const NF_IP_PRI_NAT_SRC: i32 = 100;

pub const NFNL_SUBSYS_NONE: u16 = 0;
pub const NFNL_SUBSYS_NFTABLES: u16 = 10;

pub const NFPROTO_UNSPEC: i32 = 0;
pub const NFPROTO_INET: i32 = 1;
pub const NFPROTO_IPV4: i32 = 2;
pub const NFPROTO_ARP: i32 = 3;
pub const NFPROTO_NETDEV: i32 = 5;
pub const NFPROTO_BRIDGE: i32 = 7;
pub const NFPROTO_IPV6: i32 = 10;

pub const NFTA_FIB_F_DADDR: u32 = 0x2;

pub const NFT_CMP_EQ: u32 = 0;
pub const NFT_CMP_NEQ: u32 = 1;

pub const NFT_FIB_RESULT_ADDRTYPE: u32 = 3;

pub const NFT_META_OIF: u32 = 5;
pub const NFT_META_L4PROTO: u32 = 16;

pub const NFT_NAT_DNAT: u32 = 1;

pub const NFT_PAYLOAD_NETWORK_HEADER: u32 = 1;
pub const NFT_PAYLOAD_TRANSPORT_HEADER: u32 = 2;

pub const NFT_REG32_01: u32 = 9;
pub const NFT_REG32_02: u32 = 10;
pub const NFT_REG32_05: u32 = 13;

pub const NFT_SET_ELEM_INTERVAL_END: u32 = 0x1;

pub const NFT_SET_INTERVAL: u32 = 0x4;
pub const NFT_SET_MAP: u32 = 0x8;

pub const NL80211_CMD_GET_WIPHY: u8 = 1;
pub const NL80211_CMD_NEW_WIPHY: u8 = 3;
pub const NL80211_CMD_DEL_WIPHY: u8 = 4;
pub const NL80211_CMD_GET_INTERFACE: u8 = 5;
pub const NL80211_CMD_SET_INTERFACE: u8 = 6;
pub const NL80211_CMD_NEW_INTERFACE: u8 = 7;
pub const NL80211_CMD_DEL_INTERFACE: u8 = 8;
pub const NL80211_CMD_START_AP: u8 = 15;
pub const NL80211_CMD_GET_STATION: u8 = 17;
pub const NL80211_CMD_NEW_STATION: u8 = 19;
pub const NL80211_CMD_DEL_STATION: u8 = 20;
pub const NL80211_CMD_CONNECT: u8 = 46;
pub const NL80211_CMD_DISCONNECT: u8 = 48;

pub const NL80211_IFTYPE_UNSPECIFIED: u32 = 0;
pub const NL80211_IFTYPE_ADHOC: u32 = 1;
pub const NL80211_IFTYPE_STATION: u32 = 2;
pub const NL80211_IFTYPE_AP: u32 = 3;
pub const NL80211_IFTYPE_AP_VLAN: u32 = 4;
pub const NL80211_IFTYPE_WDS: u32 = 5;
pub const NL80211_IFTYPE_MONITOR: u32 = 6;
pub const NL80211_IFTYPE_MESH_POINT: u32 = 7;
pub const NL80211_IFTYPE_P2P_CLIENT: u32 = 8;
pub const NL80211_IFTYPE_P2P_GO: u32 = 9;
pub const NL80211_IFTYPE_P2P_DEVICE: u32 = 10;
pub const NL80211_IFTYPE_OCB: u32 = 11;
pub const NL80211_IFTYPE_NAN: u32 = 12;
pub const NL80211_IFTYPE_NAN_DATA: u32 = 13;
pub const NL80211_IFTYPE_PD: u32 = 14;
pub const NUM_NL80211_IFTYPES: u32 = 15;

pub const NLM_F_REQUEST: u16 = 0x1;
pub const NLM_F_MULTI: u16 = 0x2;
pub const NLM_F_ACK: u16 = 0x4;
pub const NLM_F_DUMP: u16 = 0x300;
// Of requests for something new.
pub const NLM_F_REPLACE: u16 = 0x100;
pub const NLM_F_EXCL: u16 = 0x200;
pub const NLM_F_CREATE: u16 = 0x400;
pub const NLM_F_APPEND: u16 = 0x800;
// Of errors and acknowledgements.
pub const NLM_F_CAPPED: u16 = 0x100;
pub const NLM_F_ACK_TLVS: u16 = 0x200;

pub const NTF_USE: u8 = 0x1;
pub const NTF_SELF: u8 = 0x2;
pub const NTF_MASTER: u8 = 0x4;
pub const NTF_PROXY: u8 = 0x8;
pub const NTF_ROUTER: u8 = 0x80;

pub const NUD_NOARP: u16 = 0x40;
pub const NUD_PERMANENT: u16 = 0x80;

pub const RTN_UNSPEC: u8 = 0;
pub const RTN_UNICAST: u8 = 1;
pub const RTN_LOCAL: u8 = 2;
pub const RTN_BROADCAST: u8 = 3;
pub const RTN_ANYCAST: u8 = 4;
pub const RTN_MULTICAST: u8 = 5;
pub const RTN_BLACKHOLE: u8 = 6;
pub const RTN_UNREACHABLE: u8 = 7;
pub const RTN_PROHIBIT: u8 = 8;
pub const RTN_THROW: u8 = 9;
pub const RTN_NAT: u8 = 10;
pub const RTN_XRESOLVE: u8 = 11;

pub const RTNH_F_DEAD: u32 = 0x1;
pub const RTNH_F_PERVASIVE: u32 = 0x2;
pub const RTNH_F_ONLINK: u32 = 0x4;
pub const RTNH_F_OFFLOAD: u32 = 0x8;
pub const RTNH_F_LINKDOWN: u32 = 0x10;
pub const RTNH_F_UNRESOLVED: u32 = 0x20;
pub const RTNH_F_TRAP: u32 = 0x40;
pub const RTNH_COMPARE_MASK: u32 = 0x59;

pub const RTPROT_UNSPEC: u8 = 0;
pub const RTPROT_REDIRECT: u8 = 1;
pub const RTPROT_KERNEL: u8 = 2;
pub const RTPROT_BOOT: u8 = 3;
pub const RTPROT_STATIC: u8 = 4;
pub const RTPROT_GATED: u8 = 8;
pub const RTPROT_RA: u8 = 9;
pub const RTPROT_MRT: u8 = 10;
pub const RTPROT_ZEBRA: u8 = 11;
pub const RTPROT_BIRD: u8 = 12;
pub const RTPROT_DNROUTED: u8 = 13;
pub const RTPROT_XORP: u8 = 14;
pub const RTPROT_NTK: u8 = 15;
pub const RTPROT_DHCP: u8 = 16;
pub const RTPROT_MROUTED: u8 = 17;
pub const RTPROT_KEEPALIVED: u8 = 18;
pub const RTPROT_BABEL: u8 = 42;
pub const RTPROT_OVN: u8 = 84;
pub const RTPROT_OPENR: u8 = 99;
pub const RTPROT_BGP: u8 = 186;
pub const RTPROT_ISIS: u8 = 187;
pub const RTPROT_OSPF: u8 = 188;
pub const RTPROT_RIP: u8 = 189;
pub const RTPROT_EIGRP: u8 = 192;

pub const RT_SCOPE_UNIVERSE: u8 = 0;
pub const RT_SCOPE_SITE: u8 = 200;
pub const RT_SCOPE_LINK: u8 = 253;
pub const RT_SCOPE_HOST: u8 = 254;
pub const RT_SCOPE_NOWHERE: u8 = 255;

pub const RT_TABLE_UNSPEC: u32 = 0;
pub const RT_TABLE_DEFAULT: u32 = 253;
pub const RT_TABLE_MAIN: u32 = 254;
pub const RT_TABLE_LOCAL: u32 = 255;

pub const SFB_MAX_PROB: u32 = 65535;

pub const SIT_ISATAP: u16 = 1;

// `TC_H_MAJ()` and `TC_H_MIN()` are the parts of a handle under these masks, `TC_H_MAKE()` is both of them together.
pub const TC_H_MAJ_MASK: u32 = 0xffff0000;
pub const TC_H_MIN_MASK: u32 = 0xffff;
pub const TC_H_UNSPEC: u32 = 0x0;
pub const TC_H_CLSACT: u32 = 0xfffffff1;
pub const TC_H_INGRESS: u32 = 0xfffffff1;
pub const TC_H_ROOT: u32 = 0xffffffff;

pub const TC_LINKLAYER_ETHERNET: u8 = 1;

pub const TC_PRIO_MAX: usize = 15;

pub const TCQ_ETS_MAX_BANDS: usize = 16;

pub const UDIAG_SHOW_NAME: u32 = 0x1;
pub const UDIAG_SHOW_VFS: u32 = 0x2;
pub const UDIAG_SHOW_RQLEN: u32 = 0x10;

pub const VLAN_FLAG_REORDER_HDR: u32 = 0x1;
pub const VLAN_FLAG_GVRP: u32 = 0x2;
pub const VLAN_FLAG_LOOSE_BINDING: u32 = 0x4;
pub const VLAN_FLAG_MVRP: u32 = 0x8;

pub const VXLAN_DF_UNSET: u8 = 0;
pub const VXLAN_DF_SET: u8 = 1;
pub const VXLAN_DF_INHERIT: u8 = 2;

pub const WG_CMD_SET_DEVICE: u8 = 1;
pub const WG_KEY_LEN: usize = 32;

pub const WGDEVICE_F_REPLACE_PEERS: u32 = 1;

pub const WGPEER_F_REPLACE_ALLOWEDIPS: u32 = 2;

pub const NL80211_MULTICAST_GROUP_CONFIG: &str = "config";
pub const NL80211_MULTICAST_GROUP_MLME: &str = "mlme";
