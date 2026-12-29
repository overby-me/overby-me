//! `netdev/fou-tunnel.c`: a port that receives foo over UDP. It is no interface.

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::in_addr_util::in_addr_from_string_auto;
use sd_basic::string_table;
use sd_netlink::linux::{FOU_CMD_ADD, FOU_ENCAP_DIRECT, FOU_ENCAP_GUE};
use sd_netlink::netlink_types_genl::{
    FOU_ATTR_AF, FOU_ATTR_IPPROTO, FOU_ATTR_LOCAL_V4, FOU_ATTR_LOCAL_V6, FOU_ATTR_PEER_PORT,
    FOU_ATTR_PEER_V4, FOU_ATTR_PEER_V6, FOU_ATTR_PORT, FOU_ATTR_TYPE, FOU_GENL_NAME,
};

use super::{
    NetDevData, NetDevVTable, manager_genl, netdev_call_async, netdev_enter_failed,
    netdev_is_managed,
};
use crate::prelude::*;

string_table! {
    pub enum FooOverUdpEncapType {
        Direct = "FooOverUDP",
        Gue = "GenericUDPEncapsulation",
    }
}

impl FooOverUdpEncapType {
    /// `FOU_ENCAP_*`
    pub fn number(self) -> u8 {
        match self {
            Self::Direct => FOU_ENCAP_DIRECT,
            Self::Gue => FOU_ENCAP_GUE,
        }
    }
}

pub struct FouTunnel {
    pub fou_protocol: u8,
    pub port: u16,
    pub peer_port: u16,
    pub fou_encap_type: FooOverUdpEncapType,
    pub local: Option<IpAddr>,
    pub peer: Option<IpAddr>,
}

pub(super) fn netdev_fill_fou_tunnel_message(netdev: &NetDev, message: &mut Message) -> Result {
    let t = netdev.fou()?;
    message.append_u16(FOU_ATTR_PORT, t.port.to_be())?;
    if t.peer.is_some() {
        message.append_u16(FOU_ATTR_PEER_PORT, t.peer_port.to_be())?;
    }
    message.append_u8(FOU_ATTR_TYPE, t.fou_encap_type.number())?;
    message.append_u8(FOU_ATTR_AF, AF_INET as u8)?;
    message.append_u8(FOU_ATTR_IPPROTO, t.fou_protocol)?;
    if let Some(local) = t.local {
        message.append_in_addr(
            if local.is_ipv4() {
                FOU_ATTR_LOCAL_V4
            } else {
                FOU_ATTR_LOCAL_V6
            },
            local,
        )?;
    }
    if let Some(peer) = t.peer {
        message.append_in_addr(
            if peer.is_ipv4() {
                FOU_ATTR_PEER_V4
            } else {
                FOU_ATTR_PEER_V6
            },
            peer,
        )?;
    }
    Ok(())
}

fn fou_tunnel_create_handler(_m: &mut Manager, message: &mut Message, netdev: &Rc<NetDev>) {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            log_link_info!(
                netdev,
                "netdev exists, using existing without changing its parameters"
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "netdev could not be created");
            netdev_enter_failed(netdev);
            return;
        }
    }
    log_link_debug!(netdev, "FooOverUDP tunnel is created");
}

fn netdev_fou_tunnel_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let genl = manager_genl(m)?;
    let mut message = genl
        .genl_message_new(FOU_GENL_NAME, FOU_CMD_ADD)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not allocate netlink message"))?;
    netdev_fill_fou_tunnel_message(netdev, &mut message)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not create netlink message"))?;
    netdev_call_async(&genl, &mut message, netdev, fou_tunnel_create_handler)
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to create FooOverUDP tunnel"))
}

pub fn config_parse_fou_encap_type(
    c: &ParseContext<'_>,
    data: &mut FooOverUdpEncapType,
) -> Result<bool> {
    config_parse_enum(c, data, FooOverUdpEncapType::from_string)
}

pub fn config_parse_fou_tunnel_address(
    c: &ParseContext<'_>,
    addr: &mut Option<IpAddr>,
) -> Result<bool> {
    match in_addr_from_string_auto(c.rvalue) {
        Ok(a) => *addr = Some(a),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "FooOverUDP tunnel '{}' address is invalid, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn netdev_fou_tunnel_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    macro_rules! refuse {
        ($($arg:tt)+) => { return Err(log_netdev_synthetic!(netdev, LOG_ERR, Errno::EINVAL, $($arg)+)) };
    }
    let t = netdev.fou()?;
    match (t.fou_encap_type, t.fou_protocol) {
        (FooOverUdpEncapType::Direct, 0) => {
            refuse!("FooOverUDP protocol not configured in {filename}. Rejecting configuration.")
        }
        (FooOverUdpEncapType::Gue, 1..) => {
            refuse!(
                "FooOverUDP GUE can't be set with protocol configured in {filename}. Rejecting configuration."
            )
        }
        _ => {}
    }
    match (t.peer, t.peer_port) {
        (None, 1..) => refuse!(
            "FooOverUDP peer port is set but peer address not configured in {filename}. Rejecting configuration."
        ),
        (Some(_), 0) => refuse!(
            "FooOverUDP peer port not set but peer address is configured in {filename}. Rejecting configuration."
        ),
        _ => Ok(()),
    }
}

fn fou_tunnel_init() -> FouTunnel {
    FouTunnel {
        fou_protocol: 0,
        port: 0,
        peer_port: 0,
        fou_encap_type: FooOverUdpEncapType::Direct,
        local: None,
        peer: None,
    }
}

pub static FOUTNL_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "FooOverUDP"],
    init: |_| NetDevData::Fou(fou_tunnel_init()),
    create: Some(netdev_fou_tunnel_create),
    config_verify: Some(netdev_fou_tunnel_verify),
    ..NetDevVTable::DEFAULT
};
