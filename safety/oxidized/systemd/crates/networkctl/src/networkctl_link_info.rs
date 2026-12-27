use std::net::IpAddr;
use std::os::fd::OwnedFd;

use libsystemd_network::dhcp_message::DhcpMessage;
use libsystemd_network::sd_dhcp_client_id::DhcpClientId;
use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr, HwAddrData, hw_addr_is_null};
use sd_basic::glob_util::string_is_glob;
use sd_basic::strv::strv_fnmatch_full;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning};
use sd_device::Device;
use sd_net_shared::ethtool_util::{
    EthtoolLinkInfo, ethtool_get_link_info, ethtool_get_permanent_hw_addr,
};
use sd_net_shared::wifi_util::{Nl80211Iftype, wifi_get_interface, wifi_get_station};
use sd_netlink::linux::{IN6_ADDR_GEN_MODE_EUI64, IN6_ADDR_GEN_MODE_RANDOM};
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::rtnl_log_create_error;
use sd_netlink::{Message, Netlink};
use sd_shared::log_error_synthetic;
use sd_varlink::Varlink;
use sd_varlink::json::Value;

use crate::networkctl_link_info_json::link_info_parse_description;

/// 128 kB for the receive queue of the socket in the kernel, we should not need more here.
const RCVBUF_SIZE: usize = 128 * 1024;

#[derive(Default)]
pub struct VxLanInfo {
    pub vni: u32,
    pub link: u32,
    pub local: Option<IpAddr>,
    pub group: Option<IpAddr>,
    pub dest_port: u16,
    pub learning: bool,
    pub rsc: bool,
    pub l2miss: bool,
    pub l3miss: bool,
    pub tos: u8,
    pub ttl: u8,
}

/// The first fields of the kernel's `struct rtnl_link_stats64`.
pub struct Stats {
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    pub multicast: u64,
    pub collisions: u64,
}

#[derive(Default)]
pub struct BitRates {
    pub tx: u64,
    pub rx: u64,
}

pub struct WlanLinkInfo {
    pub ssid: Option<String>,
    pub bssid: EtherAddr,
}

/// Numbers that the kernel did not tell are 0.
#[derive(Default)]
pub struct LinkInfo {
    pub name: String,
    pub netdev_kind: String,
    pub sd_device: Option<Device>,
    pub description: Value,
    pub ifindex: i32,
    pub iftype: u16,
    pub hw_address: Option<HwAddrData>,
    /// Only if it is not the same as the current one.
    pub permanent_hw_address: Option<HwAddrData>,
    pub master: u32,
    pub mtu: u32,
    pub min_mtu: u32,
    pub max_mtu: u32,
    pub tx_queues: u32,
    pub rx_queues: u32,
    pub addr_gen_mode: Option<u8>,
    pub qdisc: Option<String>,
    pub alternative_names: Vec<String>,
    pub stats: Option<Stats>,
    pub bitrates: Option<BitRates>,

    pub dhcp_message: Option<DhcpMessage>,
    pub dhcp_client_id: DhcpClientId,

    // bridge
    pub forward_delay: u32,
    pub hello_time: u32,
    pub max_age: u32,
    pub ageing_time: u32,
    pub stp_state: u32,
    pub cost: u32,
    pub priority: u16,
    pub mcast_igmp_version: u8,
    pub port_state: u8,
    /// How many are learned, and the maximum.
    pub fdb_learned: Option<(u32, u32)>,

    pub vxlan_info: VxLanInfo,
    pub vlan_id: u16,

    // tunnels
    pub ttl: u8,
    pub tos: u8,
    pub inherit: u8,
    pub df: u8,
    pub csum: bool,
    pub csum6_tx: bool,
    pub csum6_rx: bool,
    pub tunnel_port: u16,
    pub vni: u32,
    pub label: u32,
    pub local: Option<IpAddr>,
    pub remote: Option<IpAddr>,

    // bond
    pub mode: u8,
    pub miimon: u32,
    pub updelay: u32,
    pub downdelay: u32,

    pub macvlan_mode: u32,
    pub ipvlan_mode: u16,
    pub ipvlan_flags: u16,

    pub ethtool_link_info: Option<EthtoolLinkInfo>,
    pub wlan_link_info: Option<WlanLinkInfo>,
}

fn decode_netdev(m: &mut Message, info: &mut LinkInfo) -> Result {
    m.enter_container(IFLA_LINKINFO)?;
    info.netdev_kind = m.read_string(IFLA_INFO_KIND)?;
    m.enter_container(IFLA_INFO_DATA)?;

    let read_u8 = |attr| m.read_u8(attr).unwrap_or_default();
    let read_bool = |attr| read_u8(attr) != 0;
    let read_u16 = |attr| m.read_u16(attr).unwrap_or_default();
    let read_u32 = |attr| m.read_u32(attr).unwrap_or_default();
    let read_in_addr = |attr| m.read_in_addr(attr, libc::AF_INET).ok();
    let read_in6_addr = |attr| m.read_in_addr(attr, libc::AF_INET6).ok();

    match info.netdev_kind.as_str() {
        "bridge" => {
            info.forward_delay = read_u32(IFLA_BR_FORWARD_DELAY);
            info.hello_time = read_u32(IFLA_BR_HELLO_TIME);
            info.max_age = read_u32(IFLA_BR_MAX_AGE);
            info.ageing_time = read_u32(IFLA_BR_AGEING_TIME);
            info.stp_state = read_u32(IFLA_BR_STP_STATE);
            // These two are attributes of ports. Upstream reads them here, where the numbers mean something else.
            info.cost = read_u32(IFLA_BRPORT_COST);
            info.port_state = read_u8(IFLA_BRPORT_STATE);
            info.priority = read_u16(IFLA_BR_PRIORITY);
            info.mcast_igmp_version = read_u8(IFLA_BR_MCAST_IGMP_VERSION);
            info.fdb_learned = m
                .read_u32(IFLA_BR_FDB_N_LEARNED)
                .ok()
                .zip(m.read_u32(IFLA_BR_FDB_MAX_LEARNED).ok());
        }
        "bond" => {
            info.mode = read_u8(IFLA_BOND_MODE);
            info.miimon = read_u32(IFLA_BOND_MIIMON);
            info.downdelay = read_u32(IFLA_BOND_DOWNDELAY);
            info.updelay = read_u32(IFLA_BOND_UPDELAY);
        }
        "vxlan" => {
            info.vxlan_info = VxLanInfo {
                vni: read_u32(IFLA_VXLAN_ID),
                link: read_u32(IFLA_VXLAN_LINK),
                local: read_in_addr(IFLA_VXLAN_LOCAL).or_else(|| read_in6_addr(IFLA_VXLAN_LOCAL6)),
                group: read_in_addr(IFLA_VXLAN_GROUP).or_else(|| read_in6_addr(IFLA_VXLAN_GROUP6)),
                dest_port: u16::from_be(read_u16(IFLA_VXLAN_PORT)),
                learning: read_bool(IFLA_VXLAN_LEARNING),
                rsc: read_bool(IFLA_VXLAN_RSC),
                l3miss: read_bool(IFLA_VXLAN_L3MISS),
                l2miss: read_bool(IFLA_VXLAN_L2MISS),
                tos: read_u8(IFLA_VXLAN_TOS),
                ttl: read_u8(IFLA_VXLAN_TTL),
            };
        }
        "vlan" => info.vlan_id = read_u16(IFLA_VLAN_ID),
        "ipip" | "sit" => {
            info.local = read_in_addr(IFLA_IPTUN_LOCAL);
            info.remote = read_in_addr(IFLA_IPTUN_REMOTE);
        }
        "geneve" => {
            info.vni = read_u32(IFLA_GENEVE_ID);
            info.remote =
                read_in_addr(IFLA_GENEVE_REMOTE).or_else(|| read_in6_addr(IFLA_GENEVE_REMOTE6));
            info.ttl = read_u8(IFLA_GENEVE_TTL);
            info.inherit = read_u8(IFLA_GENEVE_TTL_INHERIT);
            info.tos = read_u8(IFLA_GENEVE_TOS);
            info.df = read_u8(IFLA_GENEVE_DF);
            info.csum = read_bool(IFLA_GENEVE_UDP_CSUM);
            info.csum6_tx = read_bool(IFLA_GENEVE_UDP_ZERO_CSUM6_TX);
            info.csum6_rx = read_bool(IFLA_GENEVE_UDP_ZERO_CSUM6_RX);
            // Upstream shows this without a conversion from network byte order.
            info.tunnel_port = read_u16(IFLA_GENEVE_PORT);
            info.label = read_u32(IFLA_GENEVE_LABEL);
        }
        "gre" | "gretap" | "erspan" => {
            info.local = read_in_addr(IFLA_GRE_LOCAL);
            info.remote = read_in_addr(IFLA_GRE_REMOTE);
        }
        "ip6gre" | "ip6gretap" | "ip6erspan" => {
            info.local = read_in6_addr(IFLA_GRE_LOCAL);
            info.remote = read_in6_addr(IFLA_GRE_REMOTE);
        }
        "vti" => {
            info.local = read_in_addr(IFLA_VTI_LOCAL);
            info.remote = read_in_addr(IFLA_VTI_REMOTE);
        }
        "vti6" => {
            info.local = read_in6_addr(IFLA_VTI_LOCAL);
            info.remote = read_in6_addr(IFLA_VTI_REMOTE);
        }
        "macvlan" | "macvtap" => info.macvlan_mode = read_u32(IFLA_MACVLAN_MODE),
        "ipvlan" => {
            info.ipvlan_mode = read_u16(IFLA_IPVLAN_MODE);
            info.ipvlan_flags = read_u16(IFLA_IPVLAN_FLAGS);
        }
        _ => {}
    }

    m.exit_container()?;
    m.exit_container()
}

fn read_stats(m: &Message) -> Option<Stats> {
    let numbers: Vec<u64> = if let Ok(data) = m.read::<{ 25 * 8 }>(IFLA_STATS64) {
        data.as_chunks()
            .0
            .iter()
            .map(|n| u64::from_ne_bytes(*n))
            .collect()
    } else {
        let data = m.read::<{ 24 * 4 }>(IFLA_STATS).ok()?;
        data.as_chunks()
            .0
            .iter()
            .map(|n| u32::from_ne_bytes(*n).into())
            .collect()
    };
    let [
        rx_packets,
        tx_packets,
        rx_bytes,
        tx_bytes,
        rx_errors,
        tx_errors,
        rx_dropped,
        tx_dropped,
        multicast,
        collisions,
        ..,
    ] = numbers[..]
    else {
        return None;
    };
    Some(Stats {
        rx_packets,
        tx_packets,
        rx_bytes,
        tx_bytes,
        rx_errors,
        tx_errors,
        rx_dropped,
        tx_dropped,
        multicast,
        collisions,
    })
}

fn read_addr_gen_mode(m: &mut Message) -> Option<u8> {
    m.enter_container(IFLA_AF_SPEC).ok()?;
    let mut mode = None;
    if m.enter_container(libc::AF_INET6 as u16).is_ok() {
        mode = m.read_u8(IFLA_INET6_ADDR_GEN_MODE).ok();
        let _ = m.exit_container();
    }
    let _ = m.exit_container();
    mode.filter(|m| (IN6_ADDR_GEN_MODE_EUI64..=IN6_ADDR_GEN_MODE_RANDOM).contains(m))
}

/// None if it is not about a link, or about one that nobody asked for.
fn decode_link(
    m: &mut Message,
    patterns: &[String],
    matched_patterns: &mut [bool],
) -> Result<Option<LinkInfo>> {
    if m.message_type() != RTM_NEWLINK {
        return Ok(None);
    }
    let ifindex = m.link_get_ifindex()?;
    let name = m.read_string(IFLA_IFNAME)?;
    let alternative_names = match m.read_strv(IFLA_PROP_LIST, IFLA_ALT_IFNAME) {
        Err(Errno::ENODATA) => Vec::new(),
        r => r?,
    };

    if !patterns.is_empty() {
        let matches = |s: &str| strv_fnmatch_full(patterns, s, 0);
        let pos = matches(&ifindex.to_string())
            .or_else(|| matches(&name))
            .or_else(|| alternative_names.iter().find_map(|n| matches(n)));
        let Some(pos) = pos else { return Ok(None) };
        matched_patterns[pos] = true;
    }

    let hw_address = m
        .read_hw_addr(IFLA_ADDRESS)
        .ok()
        .filter(|a| !a.bytes().is_empty());
    let permanent_hw_address = m
        .read_hw_addr(IFLA_PERM_ADDRESS)
        .or_else(|_| ethtool_get_permanent_hw_addr(&mut None, &name))
        .ok()
        .filter(|a| !hw_addr_is_null(a) && Some(a) != hw_address.as_ref());

    let read_u32 = |attr| m.read_u32(attr).unwrap_or_default();
    let mut info = LinkInfo {
        iftype: m.link_get_type()?,
        ifindex,
        name,
        alternative_names,
        hw_address,
        permanent_hw_address,
        mtu: read_u32(IFLA_MTU),
        min_mtu: read_u32(IFLA_MIN_MTU),
        max_mtu: read_u32(IFLA_MAX_MTU),
        rx_queues: read_u32(IFLA_NUM_RX_QUEUES),
        tx_queues: read_u32(IFLA_NUM_TX_QUEUES),
        stats: read_stats(m),
        qdisc: m.read_string(IFLA_QDISC).ok(),
        master: read_u32(IFLA_MASTER),
        ..Default::default()
    };
    info.addr_gen_mode = read_addr_gen_mode(m);
    let _ = decode_netdev(m, &mut info);
    Ok(Some(info))
}

fn acquire_wlan_link_info(link: &LinkInfo) -> Option<WlanLinkInfo> {
    if !link
        .sd_device
        .as_ref()?
        .devtype()
        .is_ok_and(|t| t == "wlan")
    {
        return None;
    }

    let genl = match Netlink::open_genl() {
        Ok(genl) => genl,
        Err(e) => {
            log_debug_errno!(e, "Failed to open generic netlink socket");
            return None;
        }
    };
    let _ = genl.increase_rxbuf(RCVBUF_SIZE);

    let interface = wifi_get_interface(&genl, link.ifindex).unwrap_or_else(|e| {
        log_debug_errno!(e, "{}: failed to query ssid", link.name);
        None
    });
    let mut bssid = None;
    if let Some((Nl80211Iftype::Station, _)) = interface {
        bssid = wifi_get_station(&genl, link.ifindex).unwrap_or_else(|e| {
            log_debug_errno!(e, "{}: failed to query bssid", link.name);
            None
        });
    }
    let (_, ssid) = interface?;
    Some(WlanLinkInfo {
        ssid,
        bssid: bssid.unwrap_or(ETHER_ADDR_NULL),
    })
}

/// Whether there was something for all arguments that are not globs. It is OK for a glob to match nothing, but not for an
/// exact argument.
pub fn check_matched_patterns(patterns: &[String], matched_patterns: &[bool]) -> Result {
    for (pattern, _) in patterns
        .iter()
        .zip(matched_patterns)
        .filter(|(_, matched)| !**matched)
    {
        if !string_is_glob(pattern) {
            return Err(log_error_synthetic!(
                Errno::ENODEV,
                "Interface \"{pattern}\" not found."
            ));
        }
        log_debug!("Pattern \"{pattern}\" doesn't match any interface, ignoring.");
    }
    Ok(())
}

/// Without patterns, all links are returned. What networkd knows is part of it only with a connection to it.
pub fn acquire_link_info(
    mut vl: Option<&mut Varlink>,
    rtnl: &Netlink,
    patterns: &[String],
) -> Result<Vec<LinkInfo>> {
    let mut req = Message::new_link(rtnl, RTM_GETLINK, 0).map_err(rtnl_log_create_error)?;
    req.set_request_dump(true).map_err(rtnl_log_create_error)?;
    let reply = rtnl
        .call_dump(&mut req, 0)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate links"))?;

    let mut links = Vec::new();
    let mut matched_patterns = vec![false; patterns.len()];
    let mut fd: Option<OwnedFd> = None;
    for mut m in reply {
        let Some(mut link) = decode_link(&mut m, patterns, &mut matched_patterns)? else {
            continue;
        };
        link.sd_device = Device::new_from_ifindex(link.ifindex).ok();
        link.ethtool_link_info = ethtool_get_link_info(&mut fd, &link.name).ok();
        link.wlan_link_info = acquire_wlan_link_info(&link);
        if let Some(vl) = vl.as_deref_mut() {
            let _ = link_info_parse_description(&mut link, vl);
        }
        links.push(link);
    }

    check_matched_patterns(patterns, &matched_patterns)?;
    links.sort_by_key(|l| l.ifindex);
    if !patterns.is_empty() && links.is_empty() {
        log_warning!("No interfaces matched.");
    }
    Ok(links)
}
