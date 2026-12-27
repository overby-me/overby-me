//! `netdev/bareudp.c`

use sd_basic::conf_parser::config_parse_enum;
use sd_basic::string_table;
use sd_netlink::linux::{ARPHRD_NONE, ETH_P_IP, ETH_P_IPV6, ETH_P_MPLS_MC, ETH_P_MPLS_UC};
use sd_netlink::netlink_types_rtnl::{
    IFLA_BAREUDP_ETHERTYPE, IFLA_BAREUDP_PORT, IFLA_BAREUDP_SRCPORT_MIN,
};

use super::{NetDevData, NetDevVTable};
use crate::prelude::*;

string_table! {
    pub enum BareUdpProtocol {
        Ipv4 = "ipv4",
        Ipv6 = "ipv6",
        MplsUc = "mpls-uc",
        MplsMc = "mpls-mc",
    }
}

impl BareUdpProtocol {
    fn ethertype(self) -> u16 {
        match self {
            Self::Ipv4 => ETH_P_IP,
            Self::Ipv6 => ETH_P_IPV6,
            Self::MplsUc => ETH_P_MPLS_UC,
            Self::MplsMc => ETH_P_MPLS_MC,
        }
    }
}

#[derive(Default)]
pub struct BareUdp {
    pub iftype: Option<BareUdpProtocol>,
    pub dest_port: u16,
    pub min_port: u16,
}

fn netdev_bare_udp_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let u = netdev.bare_udp()?;
    let iftype = u.iftype.ok_or(Errno::EINVAL)?;
    message.append_u16(IFLA_BAREUDP_ETHERTYPE, iftype.ethertype().to_be())?;
    message.append_u16(IFLA_BAREUDP_PORT, u.dest_port.to_be())?;
    if u.min_port > 0 {
        // In the byte order of the host, unlike the other.
        message.append_u16(IFLA_BAREUDP_SRCPORT_MIN, u.min_port)?;
    }
    Ok(())
}

pub fn config_parse_bare_udp_iftype(
    c: &ParseContext<'_>,
    data: &mut Option<BareUdpProtocol>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| BareUdpProtocol::from_string(s).map(Some))
}

fn netdev_bare_udp_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let u = netdev.bare_udp()?;
    let setting = match (u.dest_port, u.iftype) {
        (0, _) => "DestinationPort",
        (_, None) => "EtherType",
        _ => return Ok(()),
    };
    Err(log_netdev_synthetic!(
        netdev,
        LOG_WARNING,
        Errno::EINVAL,
        "{filename}: BareUDP {setting}= is not set. Ignoring."
    ))
}

pub static BARE_UDP_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "BareUDP"],
    init: |_| NetDevData::BareUdp(BareUdp::default()),
    config_verify: Some(netdev_bare_udp_verify),
    fill_message_create: Some(netdev_bare_udp_fill_message_create),
    iftype: ARPHRD_NONE,
    keep_existing: true,
    ..NetDevVTable::DEFAULT
};
