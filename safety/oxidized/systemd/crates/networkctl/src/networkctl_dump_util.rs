use std::net::IpAddr;

use libsystemd_network::dhcp_message::DhcpMessage;
use libsystemd_network::sd_dhcp_protocol::SD_DHCP_OPTION_SERVER_IDENTIFIER;
use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::format_ifname::{FormatIfnameFlag, format_ifname_full};
use sd_basic::in_addr_util::{in_addr_family, in_addr_to_string};
use sd_basic::{Errno, Result, log_debug_errno, log_error, log_error_errno};
use sd_hwdb::Hwdb;
use sd_netlink::netlink_types_rtnl::{NDA_DST, NDA_LLADDR, RTM_GETNEIGH, RTM_NEWNEIGH};
use sd_netlink::{Message, Netlink};
use sd_shared::format_table::{Cell, Table};

use crate::local_addresses::{LocalAddress, local_addresses, local_gateways};

/// Adds a line, unless the list is empty.
pub fn dump_list(table: &mut Table, key: &str, l: &[String]) {
    if !l.is_empty() {
        table.add_many([Cell::field(key), Cell::strv(l)]);
    }
}

/// Who manufactured it, by the IEEE Organizationally Unique Identifier.
pub fn ieee_oui(hwdb: Option<&mut Hwdb>, mac: &EtherAddr) -> Result<String> {
    let hwdb = hwdb.ok_or(Errno::EINVAL)?;
    // The prefix of Xerox, which is commonly misused.
    if mac.starts_with(&[0; 3]) {
        return Err(Errno::EINVAL);
    }
    let address: String = mac.iter().map(|b| format!("{b:02X}")).collect();
    let description = hwdb.get(format!("OUI:{address}"), "ID_OUI_FROM_DATABASE")?;
    Ok(String::from_utf8_lossy(description).into_owned())
}

fn get_gateway_description(
    rtnl: &Netlink,
    mut hwdb: Option<&mut Hwdb>,
    ifindex: i32,
    gateway: IpAddr,
) -> Result<String> {
    let family = in_addr_family(gateway);
    let mut req = Message::new_neigh(rtnl, RTM_GETNEIGH, ifindex, family)?;
    req.set_request_dump(true)?;

    for m in rtnl.call_dump(&mut req, 0)? {
        if let Err(e) = m.errno() {
            log_error_errno!(e, "Failed to get netlink message, ignoring");
            continue;
        }
        let message_type = m.message_type();
        if message_type != RTM_NEWNEIGH {
            log_error!("Got unexpected netlink message type {message_type}, ignoring.");
            continue;
        }
        match m.neigh_get_family() {
            Err(e) => {
                log_error_errno!(e, "Failed to get rtnl family, ignoring");
                continue;
            }
            Ok(fam) if fam != family => {
                log_error!("Got invalid rtnl family {fam}, ignoring.");
                continue;
            }
            Ok(_) => {}
        }
        match m.neigh_get_ifindex() {
            Err(e) => {
                log_error_errno!(e, "Failed to get rtnl ifindex, ignoring");
                continue;
            }
            Ok(ifi) if ifindex > 0 && ifi != ifindex => continue,
            Ok(_) => {}
        }

        if m.read_in_addr(NDA_DST, family) != Ok(gateway) {
            continue;
        }
        let Ok(mac) = m.read(NDA_LLADDR) else {
            continue;
        };
        if let Ok(description) = ieee_oui(hwdb.as_deref_mut(), &mac) {
            return Ok(description);
        }
    }
    Err(Errno::ENODATA)
}

/// The name of the interface of an entry is only of interest if there are entries of all interfaces.
fn on_interface(local: &LocalAddress, ifindex: i32) -> String {
    if ifindex > 0 {
        return String::new();
    }
    let name = format_ifname_full(local.ifindex, FormatIfnameFlag::IfindexWithPercent);
    format!(" on {}", name.as_deref().unwrap_or("(null)"))
}

/// Of all interfaces if `ifindex` is 0, as [`dump_addresses`].
pub fn dump_gateways(
    rtnl: &Netlink,
    mut hwdb: Option<&mut Hwdb>,
    table: &mut Table,
    ifindex: i32,
) -> Result {
    let mut buf = Vec::new();
    for local in local_gateways(rtnl, ifindex, libc::AF_UNSPEC)? {
        let description =
            get_gateway_description(rtnl, hwdb.as_deref_mut(), local.ifindex, local.address)
                .map_err(|e| log_debug_errno!(e, "Could not get description of gateway, ignoring"));
        buf.push(format!(
            "{}{}{}",
            in_addr_to_string(local.address),
            description.map(|d| format!(" ({d})")).unwrap_or_default(),
            on_interface(&local, ifindex)
        ));
    }
    dump_list(table, "Gateway", &buf);
    Ok(())
}

pub fn dump_addresses(
    rtnl: &Netlink,
    message: Option<&DhcpMessage>,
    table: &mut Table,
    ifindex: i32,
) -> Result {
    let dhcp4 = message.map(|m| {
        // Without this option it should be BOOTP.
        let server = m
            .get_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER)
            .unwrap_or(m.header.siaddr);
        (IpAddr::V4(m.header.yiaddr), server)
    });

    let mut buf = Vec::new();
    for local in local_addresses(rtnl, ifindex, libc::AF_UNSPEC)? {
        let via = match dhcp4 {
            Some((address, server)) if address == local.address => {
                format!(" (DHCPv4 via {server})")
            }
            _ => String::new(),
        };
        buf.push(format!(
            "{}{via}{}",
            in_addr_to_string(local.address),
            on_interface(&local, ifindex)
        ));
    }
    dump_list(table, "Address", &buf);
    Ok(())
}
