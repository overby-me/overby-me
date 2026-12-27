//! `netdev/ipoib.c`: IP over InfiniBand.

use sd_basic::conf_parser::config_parse_enum;
use sd_basic::parse_util::safe_atou16;
use sd_basic::string_table;
use sd_netlink::linux::ARPHRD_INFINIBAND;
use sd_netlink::netlink_types_rtnl::{
    IFLA_INFO_DATA, IFLA_IPOIB_MODE, IFLA_IPOIB_PKEY, IFLA_IPOIB_UMCAST, IFLA_LINKINFO,
};

use super::{NetDevCreateType, NetDevData, NetDevVTable};
use crate::prelude::*;

string_table! {
    /// Numbered as by the kernel.
    pub enum IpoibMode {
        Datagram = "datagram",
        Connected = "connected",
    }
}

#[derive(Default)]
pub struct Ipoib {
    /// 0 if it is not set.
    pub pkey: u16,
    pub mode: Option<IpoibMode>,
    pub umcast: Option<bool>,
}

fn append_ipoib(message: &mut Message, mode: Option<IpoibMode>, umcast: Option<bool>) -> Result {
    if let Some(mode) = mode {
        message.append_u16(IFLA_IPOIB_MODE, mode as u16)?;
    }
    if let Some(umcast) = umcast {
        message.append_u16(IFLA_IPOIB_UMCAST, umcast.into())?;
    }
    Ok(())
}

fn netdev_ipoib_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let ipoib = netdev.ipoib()?;
    if ipoib.pkey > 0 {
        message.append_u16(IFLA_IPOIB_PKEY, ipoib.pkey)?;
    }
    append_ipoib(message, ipoib.mode, ipoib.umcast)
}

pub fn ipoib_set_netlink_message(link: &Rc<Link>, message: &mut Message) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    message.open_container(IFLA_LINKINFO)?;
    message.open_container_union(IFLA_INFO_DATA, link.kind.as_deref().ok_or(Errno::EINVAL)?)?;
    append_ipoib(message, network.ipoib_mode, network.ipoib_umcast)?;
    message.close_container()?;
    message.close_container()
}

pub fn config_parse_ipoib_mode(c: &ParseContext<'_>, data: &mut Option<IpoibMode>) -> Result<bool> {
    config_parse_enum(c, data, |s| IpoibMode::from_string(s).map(Some))
}

pub fn config_parse_ipoib_pkey(c: &ParseContext<'_>, pkey: &mut u16) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        *pkey = 0;
        return Ok(false);
    }
    match safe_atou16(rvalue) {
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse IPoIB pkey '{rvalue}', ignoring assignment"
            );
        }
        Ok(0 | 0x8000) => {
            conf_log!(
                c,
                LOG_WARNING,
                "IPoIB pkey cannot be 0 nor 0x8000, ignoring assignment: {rvalue}"
            );
        }
        Ok(u) => *pkey = u,
    }
    Ok(false)
}

pub static IPOIB_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "IPoIB"],
    init: |_| NetDevData::Ipoib(Ipoib::default()),
    fill_message_create: Some(netdev_ipoib_fill_message_create),
    create_type: NetDevCreateType::Stacked,
    iftype: ARPHRD_INFINIBAND,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
