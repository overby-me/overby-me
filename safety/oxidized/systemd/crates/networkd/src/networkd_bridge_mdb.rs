//! `networkd-bridge-mdb.c`: static entries of the multicast database of a bridge.

use std::fmt;

use sd_basic::ether_addr_util::{
    ETH_ALEN, ether_addr_is_multicast, ether_addr_to_string, parse_ether_addr,
};
use sd_basic::in_addr_util::{
    in_addr_from_string_auto, in_addr_is_multicast, in4_addr_is_local_multicast,
    in6_addr_is_link_local_all_nodes,
};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_master, link_has_carrier,
    link_is_ready_to_configure, link_set_state,
};
use crate::networkd_network::section_object;
use crate::networkd_queue::ByAddress;
use crate::prelude::*;
use crate::vlan_util::config_parse_vlanid;

const STATIC_BRIDGE_MDB_ENTRIES_PER_NETWORK_MAX: usize = 1024;

/// What the entry is about: C's type, l2_addr, family and group_addr.
#[derive(Clone)]
pub enum BridgeMdbGroup {
    L2(EtherAddr),
    L3(IpAddr),
}

impl fmt::Display for BridgeMdbGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::L2(address) => f.write_str(&ether_addr_to_string(address)),
            Self::L3(address) => address.fmt(f),
        }
    }
}

#[derive(Clone)]
pub struct BridgeMdb {
    pub section: ConfigSection,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub group: Option<BridgeMdbGroup>,
    pub vlan_id: u16,
}

/// Has `parse` change the entry of this section, which will be dropped if that returns false.
fn parse_bridge_mdb(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&mut BridgeMdb) -> bool,
) -> Result<bool> {
    let entries = &mut network.bridge_mdb_entries_by_section;
    if entries.len() >= STATIC_BRIDGE_MDB_ENTRIES_PER_NETWORK_MAX
        && !entries.contains_key(&ConfigSection::new(c.filename, c.section_line))
    {
        log_error!("Out of memory.");
        return Err(Errno::ENOMEM);
    }
    let mdb = section_object(entries, c, |section| BridgeMdb {
        section,
        invalid: false,
        group: None,
        vlan_id: 0,
    })?;
    let valid = parse(mdb);
    mdb.invalid |= !valid;
    Ok(valid)
}

fn bridge_mdb_configure_handler(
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
        log_link_message_warning_errno!(link, message, e, "Could not add MDB entry");
        link_enter_failed(m, link);
        return Ok(());
    }

    if link.static_bridge_mdb_messages.get() == 0 {
        link.static_bridge_mdb_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

/// `struct br_mdb_entry`
fn br_mdb_entry(group: &BridgeMdbGroup, vlan_id: u16, ifindex: i32, state: u8) -> [u8; 28] {
    let mut address = [0; 16];
    let proto = match group {
        BridgeMdbGroup::L2(a) => {
            address[..ETH_ALEN].copy_from_slice(a);
            0
        }
        BridgeMdbGroup::L3(IpAddr::V4(a)) => {
            address[..4].copy_from_slice(&a.octets());
            ETH_P_IP
        }
        BridgeMdbGroup::L3(IpAddr::V6(a)) => {
            address = a.octets();
            ETH_P_IPV6
        }
    };
    let mut entry = [0; 28];
    entry[..4].copy_from_slice(&ifindex.to_ne_bytes());
    entry[4] = state;
    entry[6..8].copy_from_slice(&vlan_id.to_ne_bytes());
    entry[8..24].copy_from_slice(&address);
    entry[24..26].copy_from_slice(&proto.to_be_bytes());
    entry
}

fn bridge_mdb_configure(m: &Manager, mdb: &BridgeMdb, link: &Link, req: &Rc<Request>) -> Result {
    let group = mdb.group.as_ref().ok_or(Errno::EINVAL)?;
    let master_ifindex = link.master_ifindex.get();
    log_link_debug!(
        link,
        "Configuring bridge MDB entry: MulticastGroupAddress={group}, VLANId={}",
        mdb.vlan_id
    );

    // On the bridge itself it has to be temporary, unless it is an L2 one, see br_mdb_add_group() of the kernel.
    let temporary = master_ifindex <= 0 && matches!(group, BridgeMdbGroup::L3(_));
    let state = if temporary {
        MDB_TEMPORARY
    } else {
        MDB_PERMANENT
    };

    let rtnl = m.rtnl()?;
    let bridge_ifindex = if master_ifindex > 0 {
        master_ifindex
    } else {
        link.ifindex
    };
    let mut message = Message::new_mdb(&rtnl, RTM_NEWMDB, bridge_ifindex)?;
    message.append_data(
        MDBA_SET_ENTRY,
        &br_mdb_entry(group, mdb.vlan_id, link.ifindex, state),
    )?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn bridge_mdb_is_ready_to_configure(m: &Manager, link: &Rc<Link>) -> bool {
    if !link_is_ready_to_configure(m, link, false) || !link.master_set.get() {
        return false;
    }
    let is_bridge = |link: &Link| link.kind.as_deref() == Some("bridge");
    if link.master_ifindex.get() <= 0 && is_bridge(link) {
        return true;
    }
    link_get_master(m, link).is_ok_and(|master| {
        is_bridge(&master)
            && matches!(
                master.state.get(),
                LinkState::Configuring | LinkState::Configured
            )
            && master.set_flags_messages.get() == 0
            && link_has_carrier(&master)
    })
}

fn bridge_mdb_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    mdb: &BridgeMdb,
) -> Result<bool> {
    if !bridge_mdb_is_ready_to_configure(m, link) {
        return Ok(false);
    }
    bridge_mdb_configure(m, mdb, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure bridge MDB"))?;
    Ok(true)
}

pub fn link_request_static_bridge_mdb(m: &mut Manager, link: &Rc<Link>) -> Result {
    link.static_bridge_mdb_configured.set(false);

    let Some(network) = link.network() else {
        return Ok(());
    };
    for mdb in network.bridge_mdb_entries_by_section.values() {
        let entry = Rc::clone(mdb);
        link_queue_request_full(
            m,
            link,
            RequestType::BridgeMdb,
            RequestObject::BridgeMdb(ByAddress(Rc::clone(mdb))),
            move |m, req, link| bridge_mdb_process_request(m, req, link, &entry),
            Some(&link.static_bridge_mdb_messages),
            Some(Rc::new(bridge_mdb_configure_handler)),
        )
        .map_err(|e| {
            log_link_error_errno!(
                link,
                e,
                "Failed to request MDB entry to multicast group database"
            )
        })?;
    }

    if link.static_bridge_mdb_messages.get() == 0 {
        link.static_bridge_mdb_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Setting bridge MDB entries.");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

fn bridge_mdb_verify(mdb: &BridgeMdb) -> Result {
    if mdb.invalid {
        return Err(Errno::EINVAL);
    }
    let error = match &mdb.group {
        None => "[BridgeMDB] section without MulticastGroupAddress= field configured.",
        Some(BridgeMdbGroup::L2(a)) if !ether_addr_is_multicast(a) => {
            "MulticastGroupAddress= is not an L2 multicast address."
        }
        Some(BridgeMdbGroup::L3(a)) if !in_addr_is_multicast(*a) => {
            "MulticastGroupAddress= is not a multicast address."
        }
        Some(BridgeMdbGroup::L3(IpAddr::V4(a))) if in4_addr_is_local_multicast(*a) => {
            "MulticastGroupAddress= is a local multicast address."
        }
        Some(BridgeMdbGroup::L3(IpAddr::V6(a))) if in6_addr_is_link_local_all_nodes(*a) => {
            "MulticastGroupAddress= is the multicast all nodes address."
        }
        Some(_) => return Ok(()),
    };
    let ConfigSection { filename, line } = &mdb.section;
    log_warning!("{filename}: {error} Ignoring [BridgeMDB] section from line {line}.");
    Err(Errno::EINVAL)
}

pub fn network_drop_invalid_bridge_mdb_entries(network: &mut Network) {
    network
        .bridge_mdb_entries_by_section
        .retain(|_, mdb| bridge_mdb_verify(mdb).is_ok());
}

pub fn config_parse_mdb_vlan_id(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    // This does not invalidate the section.
    parse_bridge_mdb(c, network, |mdb| {
        config_parse_vlanid(c, &mut mdb.vlan_id).is_ok()
    })
}

pub fn config_parse_mdb_group_address(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    parse_bridge_mdb(c, network, |mdb| {
        let l2 = parse_ether_addr(c.rvalue).map(BridgeMdbGroup::L2);
        match l2.or_else(|_| in_addr_from_string_auto(c.rvalue).map(BridgeMdbGroup::L3)) {
            Ok(group) => {
                mdb.group = Some(group);
                true
            }
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Cannot parse multicast group address as either L2 MAC, IPv4 or IPv6, ignoring"
                );
                false
            }
        }
    })
}

sd_basic::config_items! {
    /// The settings of [BridgeMDB].
    pub fn network_items(n: &mut Network) {
        "BridgeMDB.MulticastGroupAddress": config_parse_mdb_group_address;
        "BridgeMDB.VLANId": config_parse_mdb_vlan_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries() {
        let entry = |group, state| br_mdb_entry(&group, 0x0fe1, 7, state);

        let v4 = entry(
            BridgeMdbGroup::L3("224.0.1.1".parse().unwrap()),
            MDB_PERMANENT,
        );
        assert_eq!(
            v4[..8],
            [&7u32.to_ne_bytes()[..], &[1, 0], &0x0fe1u16.to_ne_bytes()].concat()
        );
        assert_eq!(
            v4[8..],
            [&[224, 0, 1, 1][..], &[0; 12], &[0x08, 0x00], &[0; 2]].concat()
        );

        let v6: Ipv6Addr = "ff02:aaaa:fee5::1:3".parse().unwrap();
        let entry6 = entry(BridgeMdbGroup::L3(v6.into()), MDB_TEMPORARY);
        assert_eq!(entry6[4], 0);
        assert_eq!(
            entry6[8..],
            [&v6.octets()[..], &[0x86, 0xdd], &[0; 2]].concat()
        );

        let l2 = entry(
            BridgeMdbGroup::L2([1, 0x80, 0xc2, 0, 0, 0xe]),
            MDB_PERMANENT,
        );
        assert_eq!(
            l2[8..],
            [&[1, 0x80, 0xc2, 0, 0, 0xe][..], &[0; 14]].concat()
        );
    }
}
