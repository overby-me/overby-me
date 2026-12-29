//! `networkd-bridge-fdb.c`: static entries of the forwarding database of a bridge or VXLAN interface.

use sd_basic::conf_log_errno_field;
use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, parse_ether_addr};
use sd_basic::in_addr_util::{in_addr_from_string_auto, in_addr_is_null};
use sd_basic::parse_util::{parse_ifindex, safe_atou};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_by_index, link_get_by_name,
    link_is_ready_to_configure, link_set_state,
};
use crate::networkd_network::section_object;
use crate::networkd_queue::ByAddress;
use crate::prelude::*;
use crate::vlan_util::config_parse_vlanid;

const STATIC_BRIDGE_FDB_ENTRIES_PER_NETWORK_MAX: usize = 1024;
const VXLAN_VID_MAX: u32 = (1 << 24) - 1;

#[derive(Clone)]
pub struct BridgeFdb {
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub vni: Option<u32>,
    pub vlan_id: u16,
    pub mac_addr: EtherAddr,
    pub destination_addr: Option<IpAddr>,
    /// `NTF_*`
    pub ntf_flags: u8,
    pub outgoing_ifname: Option<String>,
    /// If there is a name, this is looked up before the entry is configured.
    pub outgoing_ifindex: Cell<i32>,
}

/// Has `parse` change the entry of this section, which will be dropped if that returns false.
fn parse_bridge_fdb(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&mut BridgeFdb) -> bool,
) -> Result<bool> {
    let entries = &mut network.bridge_fdb_entries_by_section;
    if entries.len() >= STATIC_BRIDGE_FDB_ENTRIES_PER_NETWORK_MAX
        && !entries.contains_key(&ConfigSection::new(c.filename, c.section_line))
    {
        return Err(sd_basic::log_oom!());
    }
    let fdb = section_object(entries, c, |_| BridgeFdb {
        invalid: false,
        vni: None,
        vlan_id: 0,
        mac_addr: ETHER_ADDR_NULL,
        destination_addr: None,
        ntf_flags: NTF_SELF,
        outgoing_ifname: None,
        outgoing_ifindex: Cell::new(0),
    })?;
    let valid = parse(fdb);
    fdb.invalid |= !valid;
    Ok(valid)
}

fn bridge_fdb_configure_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
) -> Result {
    let Some(link) = req.link() else {
        return Ok(());
    };
    if let Err(e) = message.errno()
        && e != Errno::EEXIST
    {
        log_link_message_warning_errno!(link, message, e, "Could not add bridge FDB entry");
        link_enter_failed(m, link);
        return Ok(());
    }

    if link.static_bridge_fdb_messages.get() == 0 {
        log_link_debug!(link, "Bridge FDB entries set");
        link.static_bridge_fdb_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn bridge_fdb_configure_message(fdb: &BridgeFdb, message: &mut Message) -> Result {
    message.neigh_set_flags(fdb.ntf_flags)?;
    // The only state that is supported.
    message.neigh_set_state(NUD_NOARP | NUD_PERMANENT)?;
    message.append_data(NDA_LLADDR, &fdb.mac_addr)?;
    if fdb.vlan_id > 0 {
        message.append_u16(NDA_VLAN, fdb.vlan_id)?;
    }
    if let Ok(ifindex @ 1..) = u32::try_from(fdb.outgoing_ifindex.get()) {
        message.append_u32(NDA_IFINDEX, ifindex)?;
    }
    if let Some(address) = fdb.destination_addr.filter(|a| !in_addr_is_null(*a)) {
        message.append_in_addr(NDA_DST, address)?;
    }
    if let Some(vni) = fdb.vni {
        message.append_u32(NDA_VNI, vni)?;
    }
    Ok(())
}

fn bridge_fdb_configure(m: &Manager, fdb: &BridgeFdb, link: &Link, req: &Rc<Request>) -> Result {
    let rtnl = m.rtnl()?;
    let mut message = Message::new_neigh(&rtnl, RTM_NEWNEIGH, link.ifindex, libc::AF_BRIDGE)?;
    bridge_fdb_configure_message(fdb, &mut message)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn bridge_fdb_is_ready_to_configure(m: &Manager, fdb: &BridgeFdb, link: &Rc<Link>) -> bool {
    if !link_is_ready_to_configure(m, link, false) {
        return false;
    }

    let out = if let Some(ifname) = &fdb.outgoing_ifname {
        link_get_by_name(m, ifname).inspect(|out| fdb.outgoing_ifindex.set(out.ifindex))
    } else if fdb.outgoing_ifindex.get() > 0 {
        link_get_by_index(m, fdb.outgoing_ifindex.get())
    } else {
        return true;
    };
    out.is_ok_and(|out| link_is_ready_to_configure(m, &out, false))
}

fn bridge_fdb_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    fdb: &BridgeFdb,
) -> Result<bool> {
    if !bridge_fdb_is_ready_to_configure(m, fdb, link) {
        return Ok(false);
    }
    bridge_fdb_configure(m, fdb, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure bridge FDB"))?;
    Ok(true)
}

pub fn link_request_static_bridge_fdb(m: &mut Manager, link: &Rc<Link>) -> Result {
    link.static_bridge_fdb_configured.set(false);

    let network = link.network();
    for fdb in network
        .iter()
        .flat_map(|n| n.bridge_fdb_entries_by_section.values())
    {
        let f = Rc::clone(fdb);
        link_queue_request_full(
            m,
            link,
            RequestType::BridgeFdb,
            RequestObject::BridgeFdb(ByAddress(Rc::clone(fdb))),
            move |m, req, link| bridge_fdb_process_request(m, req, link, &f),
            Some(&link.static_bridge_fdb_messages),
            Some(Rc::new(bridge_fdb_configure_handler)),
        )
        .map_err(|e| log_link_error_errno!(link, e, "Failed to request static bridge FDB entry"))?;
    }

    if link.static_bridge_fdb_messages.get() == 0 {
        link.static_bridge_fdb_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Setting bridge FDB entries");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

pub fn network_drop_invalid_bridge_fdb_entries(network: &mut Network) {
    network
        .bridge_fdb_entries_by_section
        .retain(|_, fdb| !fdb.invalid);
}

pub fn config_parse_fdb_hwaddr(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_bridge_fdb(c, network, |fdb| match parse_ether_addr(c.rvalue) {
        Ok(mac_addr) => {
            fdb.mac_addr = mac_addr;
            true
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Not a valid MAC address, ignoring assignment: {}",
                c.rvalue
            );
            false
        }
    })
}

pub fn config_parse_fdb_vlan_id(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    // Unlike the others this does not invalidate the section.
    parse_bridge_fdb(c, network, |fdb| {
        config_parse_vlanid(c, &mut fdb.vlan_id).is_ok()
    })
}

pub fn config_parse_fdb_destination(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_bridge_fdb(c, network, |fdb| match in_addr_from_string_auto(c.rvalue) {
        Ok(address) => {
            fdb.destination_addr = Some(address);
            true
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "FDB destination IP address is invalid, ignoring assignment: {}",
                c.rvalue
            );
            false
        }
    })
}

pub fn config_parse_fdb_vxlan_vni(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_bridge_fdb(c, network, |fdb| {
        match safe_atou(c.rvalue) {
            Ok(vni @ ..=VXLAN_VID_MAX) => {
                fdb.vni = Some(vni);
                return true;
            }
            Ok(_) => conf_log!(
                c,
                LOG_WARNING,
                "FDB invalid VXLAN Network Identifier (VNI), ignoring assignment: {}",
                c.rvalue
            ),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse VXLAN Network Identifier (VNI), ignoring assignment: {}",
                    c.rvalue
                );
            }
        }
        false
    })
}

pub fn config_parse_fdb_ntf_flags(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_bridge_fdb(c, network, |fdb| {
        fdb.ntf_flags = match c.rvalue {
            "use" => NTF_USE,
            "self" => NTF_SELF,
            "master" => NTF_MASTER,
            "router" => NTF_ROUTER,
            rvalue => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "FDB failed to parse AssociatedWith=, ignoring assignment: {rvalue}"
                );
                return false;
            }
        };
        true
    })
}

/// A name or an index.
pub fn config_parse_fdb_interface(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_bridge_fdb(c, network, |fdb| {
        let (ifname, ifindex) = if c.rvalue.is_empty() {
            (None, 0)
        } else if let Ok(ifindex) = parse_ifindex(c.rvalue) {
            (None, ifindex)
        } else if ifname_valid_full(c.rvalue, IfnameValidFlags::ALTERNATIVE) {
            (Some(c.rvalue.into()), 0)
        } else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid interface name in {}=, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
            return false;
        };
        fdb.outgoing_ifname = ifname;
        fdb.outgoing_ifindex.set(ifindex);
        true
    })
}

sd_basic::config_items! {
    /// The settings of [BridgeFDB].
    pub fn network_items(n: &mut Network) {
        "BridgeFDB.MACAddress": config_parse_fdb_hwaddr;
        "BridgeFDB.VLANId": config_parse_fdb_vlan_id;
        "BridgeFDB.Destination": config_parse_fdb_destination;
        "BridgeFDB.VNI": config_parse_fdb_vxlan_vni;
        "BridgeFDB.AssociatedWith": config_parse_fdb_ntf_flags;
        "BridgeFDB.OutgoingInterface": config_parse_fdb_interface;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networkd_manager::manager_new;
    use crate::tc::tests::namespace::network;

    fn message(text: &str) -> Message {
        let m = manager_new(true).unwrap();
        let network = network(&m, &format!("[BridgeFDB]\n{text}"));
        let nl = Netlink::open().unwrap();
        let mut message = Message::new_neigh(&nl, RTM_NEWNEIGH, 1, libc::AF_BRIDGE).unwrap();
        bridge_fdb_configure_message(&network.bridge_fdb_entries_by_section[0], &mut message)
            .unwrap();
        message.rewind(&nl).unwrap();
        message
    }

    #[test]
    fn messages() {
        let m = message(
            "MACAddress=00:11:22:33:44:55\nDestination=fe80::1\nVNI=0\nVLANId=5\nOutgoingInterface=7\n",
        );
        assert_eq!(
            (m.neigh_get_flags(), m.neigh_get_state()),
            (Ok(NTF_SELF), Ok(NUD_NOARP | NUD_PERMANENT))
        );
        assert_eq!(
            m.read_ether_addr(NDA_LLADDR),
            Ok([0, 0x11, 0x22, 0x33, 0x44, 0x55])
        );
        assert_eq!(
            m.read_in_addr(NDA_DST, AF_INET6),
            Ok("fe80::1".parse().unwrap())
        );
        assert_eq!(
            (
                m.read_u32(NDA_VNI),
                m.read_u16(NDA_VLAN),
                m.read_u32(NDA_IFINDEX)
            ),
            (Ok(0), Ok(5), Ok(7))
        );

        // What is not set, and a null address, is left out.
        let m = message(
            "MACAddress=00:00:00:00:00:00\nDestination=0.0.0.0\nVLANId=0\nAssociatedWith=router\n",
        );
        assert_eq!(m.neigh_get_flags(), Ok(NTF_ROUTER));
        assert_eq!(m.read_ether_addr(NDA_LLADDR), Ok(ETHER_ADDR_NULL));
        assert_eq!(m.max_attribute(), NDA_LLADDR);
        assert_eq!(m.read_data(NDA_DST), Err(Errno::ENODATA));
    }

    #[test]
    fn number_of_entries_is_limited() {
        let m = manager_new(true).unwrap();
        let mut n = network(
            &m,
            &"[BridgeFDB]\nVLANId=1\n".repeat(STATIC_BRIDGE_FDB_ENTRIES_PER_NETWORK_MAX),
        );
        assert_eq!(
            n.bridge_fdb_entries_by_section.len(),
            STATIC_BRIDGE_FDB_ENTRIES_PER_NETWORK_MAX
        );
        let c = |section_line| ParseContext {
            unit: None,
            filename: "/etc/systemd/network/test.network",
            line: section_line + 1,
            section: Some("BridgeFDB"),
            section_line,
            lvalue: "VLANId",
            ltype: 0,
            rvalue: "2",
        };
        assert_eq!(
            config_parse_fdb_vlan_id(&c(9999), &mut n),
            Err(Errno::ENOMEM)
        );
        assert!(config_parse_fdb_vlan_id(&c(1), &mut n).is_ok());
        assert_eq!(n.bridge_fdb_entries_by_section[0].vlan_id, 2);
    }
}
