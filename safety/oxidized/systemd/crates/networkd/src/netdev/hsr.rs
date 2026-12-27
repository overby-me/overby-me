//! `netdev/hsr.c`: high-availability seamless redundancy, a ring of two ports.

use sd_basic::conf_parser::config_parse_enum;
use sd_basic::string_table;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::{
    IFLA_HSR_MULTICAST_SPEC, IFLA_HSR_PROTOCOL, IFLA_HSR_SLAVE1, IFLA_HSR_SLAVE2,
};

use super::{NetDevData, NetDevVTable};
use crate::networkd_link::link_get_by_name;
use crate::prelude::*;

string_table! {
    /// Numbered as by the kernel.
    pub enum HsrProtocol {
        Hsr = "hsr",
        Prp = "prp",
    }
}

pub struct Hsr {
    pub ports: Vec<String>,
    pub protocol: HsrProtocol,
    pub supervision: u8,
}

fn hsr_get_port_links(m: &Manager, netdev: &NetDev) -> Result<(Rc<Link>, Rc<Link>)> {
    // There are two, see below.
    let [port1, port2] = netdev.hsr()?.ports.as_slice() else {
        return Err(Errno::EINVAL);
    };
    Ok((link_get_by_name(m, port1)?, link_get_by_name(m, port2)?))
}

fn netdev_hsr_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let h = netdev.hsr()?;
    let (link1, link2) = hsr_get_port_links(m, netdev)?;
    if link1.ifindex == link2.ifindex {
        return Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "the two HSR ports must be different"
        ));
    }
    message.append_u32(IFLA_HSR_SLAVE1, link1.ifindex as u32)?;
    message.append_u32(IFLA_HSR_SLAVE2, link2.ifindex as u32)?;
    message.append_u8(IFLA_HSR_PROTOCOL, h.protocol as u8)?;
    message.append_u8(IFLA_HSR_MULTICAST_SPEC, h.supervision)
}

fn netdev_hsr_config_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    match netdev.hsr()?.ports.as_slice() {
        [port1, port2] if port1 == port2 => Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "the two HSR ports must be different, ignoring \"{filename}\"."
        )),
        [_, _] => Ok(()),
        _ => Err(log_netdev_synthetic!(
            netdev,
            LOG_WARNING,
            Errno::EINVAL,
            "HSR needs two ports set, ignoring \"{filename}\"."
        )),
    }
}

pub fn config_parse_hsr_protocol(c: &ParseContext<'_>, data: &mut HsrProtocol) -> Result<bool> {
    config_parse_enum(c, data, HsrProtocol::from_string)
}

fn netdev_hsr_init() -> Hsr {
    Hsr {
        ports: Vec::new(),
        protocol: HsrProtocol::Hsr,
        supervision: 0,
    }
}

pub static HSR_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "HSR"],
    init: |_| NetDevData::Hsr(netdev_hsr_init()),
    config_verify: Some(netdev_hsr_config_verify),
    is_ready_to_create: Some(|m, netdev, _| hsr_get_port_links(m, netdev).is_ok()),
    fill_message_create: Some(netdev_hsr_fill_message_create),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
