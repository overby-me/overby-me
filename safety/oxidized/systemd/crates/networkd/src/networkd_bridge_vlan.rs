//! `networkd-bridge-vlan.c`: the VLANs of bridges and their ports.

use sd_basic::conf_log_errno_field;
use sd_basic::parse_util::parse_boolean;
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::rtattr_iter;

use crate::prelude::*;
use crate::vlan_util::{VLANID_MAX, parse_vid_range, parse_vlanid, vlanid_is_valid};

pub const BRIDGE_VLAN_BITMAP_MAX: u16 = 4096;
pub const BRIDGE_VLAN_BITMAP_LEN: usize = BRIDGE_VLAN_BITMAP_MAX as usize / 32;
pub const BRIDGE_VLAN_KEEP_PVID: u16 = u16::MAX;
pub const BRIDGE_VLAN_REMOVE_PVID: u16 = u16::MAX - 1;
const _: () = assert!(
    BRIDGE_VLAN_REMOVE_PVID > VLANID_MAX && BRIDGE_VLAN_BITMAP_MAX > VLANID_MAX,
    "the special values are no VLAN IDs, and the bitmap has all of these"
);

pub type BridgeVlanBitmap = [u32; BRIDGE_VLAN_BITMAP_LEN];

fn is_bit_set(nr: u16, bitmap: &BridgeVlanBitmap) -> bool {
    bitmap
        .get(usize::from(nr) / 32)
        .is_some_and(|bits| bits & 1 << (nr % 32) != 0)
}

/// Ignores numbers that no VLAN can have.
fn set_bit(nr: u16, bitmap: &mut BridgeVlanBitmap) {
    if let Some(bits) = bitmap.get_mut(usize::from(nr) / 32) {
        *bits |= 1 << (nr % 32);
    }
}

/// The attributes of a message for a list of VLANs.
struct VlanInfo<'a> {
    message: &'a mut Message,
    /// For the log.
    list: Vec<String>,
}

impl VlanInfo<'_> {
    fn append(&mut self, vid: u16, untagged: bool, flags: u16) -> Result {
        // struct bridge_vlan_info
        let flags = flags
            | if untagged {
                BRIDGE_VLAN_INFO_UNTAGGED
            } else {
                0
            };
        self.message.append_data(
            IFLA_BRIDGE_VLAN_INFO,
            [flags, vid].map(u16::to_ne_bytes).as_flattened(),
        )
    }

    fn add_single(&mut self, id: u16, untagged: bool, is_pvid: bool) -> Result {
        let properties = match (untagged, is_pvid) {
            (true, true) => "(untagged,pvid)",
            (true, false) => "(untagged)",
            (false, true) => "(pvid)",
            (false, false) => "",
        };
        self.list.push(format!("{id}{properties}"));
        self.append(
            id,
            untagged,
            if is_pvid { BRIDGE_VLAN_INFO_PVID } else { 0 },
        )
    }

    fn add_range(&mut self, begin: u16, end: u16, untagged: bool) -> Result {
        if begin == end {
            return self.add_single(begin, untagged, false);
        }
        self.list.push(format!(
            "{begin}-{end}{}",
            if untagged { "(untagged)" } else { "" }
        ));
        self.append(begin, untagged, BRIDGE_VLAN_INFO_RANGE_BEGIN)?;
        self.append(end, untagged, BRIDGE_VLAN_INFO_RANGE_END)
    }

    fn list(&self) -> String {
        if self.list.is_empty() {
            "n/a".into()
        } else {
            self.list.join(",")
        }
    }
}

/// The PVID to set if there is one, and whether it is untagged.
fn link_get_pvid(link: &Link, network: &Network) -> Option<(u16, bool)> {
    let pvid = network.bridge_vlan_pvid;
    if vlanid_is_valid(pvid) {
        return Some((pvid, is_bit_set(pvid, &network.bridge_vlan_untagged_bitmap)));
    }
    if pvid == BRIDGE_VLAN_KEEP_PVID {
        return Some((
            link.bridge_vlan_pvid.get(),
            link.bridge_vlan_pvid_is_untagged.get(),
        ));
    }
    None
}

fn bridge_vlan_append_set_info(link: &Link, network: &Network, message: &mut Message) -> Result {
    let mut info = VlanInfo {
        message,
        list: Vec::new(),
    };
    let pvid = link_get_pvid(link, network);
    // The first VLAN of a range, and whether that is untagged.
    let mut pending: Option<(u16, bool)> = None;

    // The last number is not valid, so that nothing is pending in the end.
    for k in 0..BRIDGE_VLAN_BITMAP_MAX {
        let pvid = pvid.filter(|(pvid, _)| *pvid == k);
        let vlan = is_bit_set(k, &network.bridge_vlan_bitmap)
            .then(|| is_bit_set(k, &network.bridge_vlan_untagged_bitmap))
            .filter(|_| pvid.is_none());

        if let Some((begin, untagged)) = pending
            && vlan != Some(untagged)
        {
            info.add_range(begin, k - 1, untagged)?;
            pending = None;
        }
        if let Some((pvid, untagged)) = pvid {
            // It has to be sent alone.
            info.add_single(pvid, untagged, true)?;
        }
        if pending.is_none() {
            pending = vlan.map(|untagged| (k, untagged));
        }
    }

    log_link_debug!(link, "Setting Bridge VLAN IDs: {}", info.list());
    Ok(())
}

fn bridge_vlan_append_del_info(link: &Link, network: &Network, message: &mut Message) -> Result {
    let mut info = VlanInfo {
        message,
        list: Vec::new(),
    };
    let pvid = link_get_pvid(link, network).map(|(pvid, _)| pvid);
    let current = *link.bridge_vlan_bitmap.borrow();
    let mut begin = None;

    for k in 0..BRIDGE_VLAN_BITMAP_MAX {
        if Some(k) != pvid && is_bit_set(k, &current) && !is_bit_set(k, &network.bridge_vlan_bitmap)
        {
            begin = begin.or(Some(k));
        } else if let Some(begin) = begin.take() {
            info.add_range(begin, k - 1, false)?;
        }
    }

    log_link_debug!(link, "Removing Bridge VLAN IDs: {}", info.list());
    Ok(())
}

pub fn bridge_vlan_set_message(link: &Rc<Link>, message: &mut Message, is_set: bool) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    message.link_set_family(libc::AF_BRIDGE)?;
    message.open_container(IFLA_AF_SPEC)?;
    if link.master_ifindex.get() <= 0 || link.kind.as_deref() == Some("bridge") {
        // It is about the bridge itself, not one of its ports.
        message.append_u16(IFLA_BRIDGE_FLAGS, BRIDGE_FLAGS_SELF)?;
    }
    if is_set {
        bridge_vlan_append_set_info(link, &network, message)?;
    } else {
        bridge_vlan_append_del_info(link, &network, message)?;
    }
    message.close_container()
}

pub fn link_update_bridge_vlan(link: &Rc<Link>, message: &mut Message) -> Result {
    if message.rtnl_get_family()? != libc::AF_BRIDGE {
        return Ok(());
    }
    let data = match message.read_data(IFLA_AF_SPEC) {
        Err(Errno::ENODATA) => return Ok(()),
        r => r?,
    };

    let mut bitmap = [0; BRIDGE_VLAN_BITMAP_LEN];
    let mut begin = None;
    for (attr_type, info) in rtattr_iter(data) {
        let [f0, f1, v0, v1] = *info else { continue };
        if attr_type != IFLA_BRIDGE_VLAN_INFO {
            continue;
        }
        let (flags, vid) = (u16::from_ne_bytes([f0, f1]), u16::from_ne_bytes([v0, v1]));

        if flags & BRIDGE_VLAN_INFO_RANGE_BEGIN != 0 {
            begin = Some(vid);
            continue;
        }
        let begin = begin.take();
        if flags & BRIDGE_VLAN_INFO_RANGE_END != 0 {
            if let Some(begin) = begin {
                (begin..=vid).for_each(|k| set_bit(k, &mut bitmap));
            }
            continue;
        }
        if flags & BRIDGE_VLAN_INFO_PVID != 0 {
            link.bridge_vlan_pvid.set(vid);
            link.bridge_vlan_pvid_is_untagged
                .set(flags & BRIDGE_VLAN_INFO_UNTAGGED != 0);
        }
        set_bit(vid, &mut bitmap);
    }
    *link.bridge_vlan_bitmap.borrow_mut() = bitmap;
    Ok(())
}

pub fn network_adjust_bridge_vlan(network: &mut Network) {
    for (vlans, untagged) in network
        .bridge_vlan_bitmap
        .iter_mut()
        .zip(&network.bridge_vlan_untagged_bitmap)
    {
        *vlans |= untagged;
    }
    if vlanid_is_valid(network.bridge_vlan_pvid) {
        set_bit(network.bridge_vlan_pvid, &mut network.bridge_vlan_bitmap);
    }
}

/// The empty string keeps the PVID as it is, a false value removes it.
pub fn config_parse_bridge_vlan_id(c: &ParseContext<'_>, data: &mut u16) -> Result<bool> {
    *data = match c.rvalue {
        "" => BRIDGE_VLAN_KEEP_PVID,
        rvalue if parse_boolean(rvalue) == Ok(false) => BRIDGE_VLAN_REMOVE_PVID,
        rvalue => match parse_vlanid(rvalue) {
            Ok(id) => id,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {}=, ignoring: {rvalue}",
                    c.lvalue
                );
                return Ok(false);
            }
        },
    };
    Ok(true)
}

/// Adds to the set, or empties it.
pub fn config_parse_bridge_vlan_id_range(
    c: &ParseContext<'_>,
    data: &mut BridgeVlanBitmap,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = [0; BRIDGE_VLAN_BITMAP_LEN];
        return Ok(true);
    }
    let (vid, vid_end) = match parse_vid_range(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}=, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    (vid..=vid_end).for_each(|k| set_bit(k, data));
    Ok(true)
}

sd_basic::config_items! {
    /// The settings of [BridgeVLAN].
    pub fn network_items(n: &mut Network) {
        "BridgeVLAN.PVID": config_parse_bridge_vlan_id => n.bridge_vlan_pvid;
        "BridgeVLAN.VLAN": config_parse_bridge_vlan_id_range => n.bridge_vlan_bitmap;
        "BridgeVLAN.EgressUntagged": config_parse_bridge_vlan_id_range => n.bridge_vlan_untagged_bitmap;
    }
}

#[cfg(test)]
#[path = "tests/bridge.rs"]
mod tests;
