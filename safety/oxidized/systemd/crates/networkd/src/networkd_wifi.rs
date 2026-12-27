//! What the kernel says about wireless interfaces: their type, and the network they are connected to.

use sd_basic::ether_addr_util::ether_addr_to_string;
use sd_net_shared::wifi_util::Nl80211Iftype;
use sd_netlink::linux::*;
use sd_netlink::netlink_types_genl::*;

use crate::networkd_link::{
    LinkReconfigurationFlag, link_enter_failed, link_get_by_index, link_has_carrier,
    link_reconfigure_impl,
};
use crate::networkd_wiphy::{
    manager_genl_process_nl80211_wiphy, nl80211_cmd_name, nl80211_message_get_command,
};
use crate::prelude::*;

pub fn link_get_wlan_interface(m: &mut Manager, link: &Rc<Link>) -> Result {
    let genl = m.genl.clone().ok_or(Errno::ENOTCONN)?;
    let mut req = genl
        .genl_message_new(NL80211_GENL_NAME, NL80211_CMD_GET_INTERFACE)
        .map_err(|e| log_link_debug_errno!(link, e, "Failed to create generic netlink message"))?;
    req.append_u32(NL80211_ATTR_IFINDEX, link.ifindex as u32)
        .map_err(|e| {
            log_link_debug_errno!(link, e, "Could not append NL80211_ATTR_IFINDEX attribute")
        })?;
    let reply = genl.call(&mut req, 0).map_err(|e| {
        log_link_debug_errno!(
            link,
            e,
            "Failed to request information about wlan interface"
        )
    })?;
    match reply {
        Some(mut reply) => manager_genl_process_nl80211_config(m, &mut reply).map(drop),
        None => {
            log_link_debug!(
                link,
                "No reply received to request for information about wifi interface, ignoring."
            );
            Ok(())
        }
    }
}

/// The interface that the message is about. `None` if it is not known.
fn read_link(
    m: &Manager,
    message: &Message,
    cmd: &str,
) -> Option<std::result::Result<Rc<Link>, i32>> {
    let ifindex = message
        .read_u32(NL80211_ATTR_IFINDEX)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "nl80211: received {cmd} message without valid ifindex, ignoring"
            )
        })
        .ok()?;
    let ifindex = i32::try_from(ifindex).unwrap_or(0);
    Some(link_get_by_index(m, ifindex).ok().ok_or_else(|| {
        log_debug!(
            "nl80211: received {cmd} message for link '{ifindex}' we don't know about, ignoring."
        );
        ifindex
    }))
}

/// `None` if there is none that can be kept as a string.
fn read_ssid(link: &Link, message: &Message, cmd: &str) -> Result<Option<String>> {
    let ssid = match message.read_data(NL80211_ATTR_SSID) {
        Err(Errno::ENODATA) => return Ok(None),
        r => r.map_err(|e| {
            log_link_debug_errno!(
                link,
                e,
                "nl80211: received {cmd} message without valid SSID, ignoring"
            )
        })?,
    };
    if ssid.is_empty() {
        log_link_debug!(link, "nl80211: received SSID has zero length, ignoring it.");
        return Ok(None);
    }
    if ssid.contains(&0) {
        log_link_debug!(
            link,
            "nl80211: received SSID contains NUL characters, ignoring it."
        );
        return Ok(None);
    }
    // Even if it is something else than UTF-8, SSID=* and the like in [Match] have to find it.
    Ok(Some(String::from_utf8_lossy(ssid).into_owned()))
}

pub fn manager_genl_process_nl80211_config(m: &mut Manager, message: &mut Message) -> Result<bool> {
    let Some(cmd) = nl80211_message_get_command(m, message) else {
        return Ok(false);
    };
    if matches!(cmd, NL80211_CMD_NEW_WIPHY | NL80211_CMD_DEL_WIPHY) {
        return manager_genl_process_nl80211_wiphy(m, message);
    }
    let name = nl80211_cmd_name(cmd);
    if !matches!(
        cmd,
        NL80211_CMD_SET_INTERFACE | NL80211_CMD_NEW_INTERFACE | NL80211_CMD_DEL_INTERFACE
    ) {
        log_debug!("nl80211: ignoring nl80211 {name} message.");
        return Ok(false);
    }

    let link = match read_link(m, message, &name) {
        None => return Ok(false),
        Some(Ok(link)) => link,
        Some(Err(ifindex)) => {
            // This can arrive before the message that there is a new link. Then we have to ask for it again once we know the link.
            match cmd {
                NL80211_CMD_NEW_INTERFACE => drop(m.new_wlan_ifindices.insert(ifindex)),
                NL80211_CMD_DEL_INTERFACE => drop(m.new_wlan_ifindices.remove(&ifindex)),
                _ => (),
            }
            return Ok(false);
        }
    };

    match message.read_string(NL80211_ATTR_IFNAME) {
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "nl80211: received {name} message without valid interface name, ignoring"
            );
            return Ok(false);
        }
        Ok(ifname) if *ifname != *link.ifname() => {
            log_link_debug!(
                link,
                "nl80211: received {name} message with invalid interface name '{ifname}', ignoring."
            );
            return Ok(false);
        }
        Ok(_) => (),
    }
    let wlan_iftype = match message.read_u32(NL80211_ATTR_IFTYPE) {
        // One that is newer than this program has no name either.
        Ok(n) => Nl80211Iftype::ALL
            .get(n as usize)
            .copied()
            .unwrap_or(Nl80211Iftype::Unspecified),
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "nl80211: received {name} message without valid wlan interface type, ignoring"
            );
            return Ok(false);
        }
    };
    let Ok(ssid) = read_ssid(&link, message, &name) else {
        return Ok(false);
    };

    log_link_debug!(
        link,
        "nl80211: received {name} message: iftype={}, ssid={}",
        Some(wlan_iftype.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("n/a"),
        ssid.as_deref().unwrap_or("n/a")
    );
    let deleted = cmd == NL80211_CMD_DEL_INTERFACE;
    link.wlan_iftype.set(if deleted {
        Nl80211Iftype::Unspecified
    } else {
        wlan_iftype
    });
    *link.ssid.borrow_mut() = ssid.filter(|_| !deleted);
    Ok(false)
}

fn log_connected(link: &Link) {
    if link.wlan_iftype.get() == Nl80211Iftype::Station
        && let Some(ssid) = &*link.ssid.borrow()
    {
        let bssid = ether_addr_to_string(&link.bssid.get());
        log_link_info!(link, "Connected WiFi access point: {ssid} ({bssid})");
    }
}

/// Asks the kernel for the type and the network, which may not be the same as before.
fn update_wlan_interface(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_get_wlan_interface(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to update wireless LAN interface"))
        .inspect_err(|_| link_enter_failed(m, link))
}

/// Another .network file may match now.
fn reconfigure(m: &mut Manager, link: &Rc<Link>) {
    if let Err(e) = link_reconfigure_impl(m, link, LinkReconfigurationFlag::empty()) {
        log_link_warning_errno!(link, e, "Failed to reconfigure interface");
        link_enter_failed(m, link);
    }
}

fn process_connect(m: &mut Manager, link: &Rc<Link>, message: &Message, name: &str) {
    let bssid = match message.read_ether_addr(NL80211_ATTR_MAC) {
        Ok(bssid) => bssid,
        Err(Errno::ENODATA) => EtherAddr::default(),
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "nl80211: received {name} message without valid BSSID, ignoring"
            );
            return;
        }
    };
    let status_code = match message.read_u16(NL80211_ATTR_STATUS_CODE) {
        Ok(status_code) => status_code,
        Err(e) => {
            log_link_debug_errno!(
                link,
                e,
                "nl80211: received {name} message without valid status code, ignoring"
            );
            return;
        }
    };
    log_link_debug!(
        link,
        "nl80211: received {name} message: status={status_code}, bssid={}",
        ether_addr_to_string(&bssid)
    );
    if status_code != 0 {
        return;
    }

    link.bssid.set(bssid);
    if !m.enumerating && update_wlan_interface(m, link).is_err() {
        return;
    }
    log_connected(link);

    // The carrier may have come before this message. For SSID= and the like in [Match] to work we have to look for a file again.
    if link.ssid.borrow().is_some() && link_has_carrier(link) {
        reconfigure(m, link);
    }
}

pub fn manager_genl_process_nl80211_mlme(m: &mut Manager, message: &mut Message) -> Result<bool> {
    let Some(cmd) = nl80211_message_get_command(m, message) else {
        return Ok(false);
    };
    let name = nl80211_cmd_name(cmd);
    let Some(Ok(link)) = read_link(m, message, &name) else {
        return Ok(false);
    };

    match cmd {
        NL80211_CMD_NEW_STATION | NL80211_CMD_DEL_STATION => {
            let bssid = match message.read_ether_addr(NL80211_ATTR_MAC) {
                Ok(bssid) => bssid,
                Err(e) => {
                    log_link_debug_errno!(
                        link,
                        e,
                        "nl80211: received {name} message without valid BSSID, ignoring"
                    );
                    return Ok(false);
                }
            };
            log_link_debug!(
                link,
                "nl80211: received {name} message: bssid={}",
                ether_addr_to_string(&bssid)
            );
            if cmd == NL80211_CMD_DEL_STATION {
                link.bssid.set(EtherAddr::default());
                return Ok(false);
            }
            link.bssid.set(bssid);
            if m.enumerating {
                log_connected(&link);
            }
        }
        NL80211_CMD_CONNECT => process_connect(m, &link, message, &name),
        NL80211_CMD_DISCONNECT => {
            log_link_debug!(link, "nl80211: received {name} message.");
            link.bssid.set(EtherAddr::default());
            *link.previous_ssid.borrow_mut() = link.ssid.take();
        }
        NL80211_CMD_START_AP => {
            log_link_debug!(link, "nl80211: received {name} message.");
            // Without a carrier the link is configured when it gets one. There may be another SSID now.
            if !m.enumerating && link_has_carrier(&link) && update_wlan_interface(m, &link).is_ok()
            {
                reconfigure(m, &link);
            }
        }
        _ => log_link_debug!(link, "nl80211: received {name} message."),
    }
    Ok(false)
}
