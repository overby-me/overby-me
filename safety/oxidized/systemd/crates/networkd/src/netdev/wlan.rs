//! `netdev/wlan.c`: wireless interfaces, which are made via nl80211.

use sd_basic::conf_log_errno_field;
use sd_basic::ether_addr_util::hw_addr_is_null;
use sd_basic::parse_util::safe_atou;
use sd_net_shared::wifi_util::Nl80211Iftype;
use sd_netlink::linux::{ARPHRD_ETHER, NL80211_CMD_NEW_INTERFACE};
use sd_netlink::netlink_types_genl::{
    NL80211_ATTR_4ADDR, NL80211_ATTR_IFNAME, NL80211_ATTR_IFTYPE, NL80211_ATTR_MAC,
    NL80211_ATTR_WIPHY, NL80211_GENL_NAME,
};

use super::{NetDevData, NetDevVTable, manager_genl, netdev_call_async, netdev_enter_failed};
use crate::networkd_wiphy::{Wiphy, wiphy_get_by_index, wiphy_get_by_name};
use crate::prelude::*;

pub enum WiphyName {
    Name(String),
    Index(u32),
}

pub struct WLan {
    pub wiphy: Option<WiphyName>,
    pub iftype: Nl80211Iftype,
    pub wds: Option<bool>,
}

fn wlan_get_wiphy(m: &Manager, netdev: &NetDev) -> Option<Rc<Wiphy>> {
    match netdev.wlan().ok()?.wiphy.as_ref()? {
        WiphyName::Name(name) => wiphy_get_by_name(m, name),
        WiphyName::Index(index) => wiphy_get_by_index(m, *index),
    }
}

pub(super) fn wlan_fill_message(m: &Manager, netdev: &NetDev, message: &mut Message) -> Result {
    let w = netdev.wlan()?;
    let wiphy = wlan_get_wiphy(m, netdev).ok_or(Errno::ENODEV)?;
    message.append_u32(NL80211_ATTR_WIPHY, wiphy.index)?;
    message.append_string(NL80211_ATTR_IFNAME, &netdev.ifname)?;
    message.append_u32(NL80211_ATTR_IFTYPE, w.iftype as u32)?;
    if let Some(ether) = netdev
        .hw_addr
        .as_ref()
        .filter(|a| !hw_addr_is_null(a))
        .and_then(HwAddrData::ether)
    {
        message.append_ether_addr(NL80211_ATTR_MAC, &ether)?;
    }
    if let Some(wds) = w.wds {
        message.append_u8(NL80211_ATTR_4ADDR, wds.into())?;
    }
    Ok(())
}

fn wlan_create_handler(_m: &mut Manager, message: &mut Message, netdev: &Rc<NetDev>) {
    match message.errno() {
        Ok(()) => {}
        // Unlike for the other netdevs, the kernel may return ENFILE. See dev_alloc_name().
        Err(Errno::EEXIST | Errno::ENFILE) => {
            log_link_info!(
                netdev,
                "WLAN interface exists, using existing without changing its parameters."
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "WLAN interface could not be created");
            netdev_enter_failed(netdev);
            return;
        }
    }
    log_link_debug!(netdev, "WLAN interface is created.");
}

fn wlan_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    let genl = manager_genl(m)?;
    let mut message = genl
        .genl_message_new(NL80211_GENL_NAME, NL80211_CMD_NEW_INTERFACE)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Failed to allocate netlink message"))?;
    wlan_fill_message(m, netdev, &mut message)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Failed to fill netlink message"))?;
    netdev_call_async(&genl, &mut message, netdev, wlan_create_handler)
        .map_err(|e| log_link_warning_errno!(netdev, e, "Failed to send netlink message"))
}

fn wlan_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let w = netdev.wlan()?;
    let what = if w.iftype == Nl80211Iftype::Unspecified {
        "WLAN interface type"
    } else if w.wiphy.is_none() {
        "physical WLAN device"
    } else {
        return Ok(());
    };
    Err(log_netdev_synthetic!(
        netdev,
        LOG_WARNING,
        Errno::EINVAL,
        "{filename}: {what} is not specified, ignoring."
    ))
}

pub fn config_parse_wiphy(c: &ParseContext<'_>, wiphy: &mut Option<WiphyName>) -> Result<bool> {
    *wiphy = match (c.rvalue, safe_atou(c.rvalue)) {
        // The highest number stands for nothing.
        ("", _) | (_, Ok(u32::MAX)) => None,
        (_, Ok(index)) => Some(WiphyName::Index(index)),
        (name, Err(_)) => Some(WiphyName::Name(name.into())),
    };
    Ok(false)
}

pub fn config_parse_wlan_iftype(c: &ParseContext<'_>, iftype: &mut Nl80211Iftype) -> Result<bool> {
    // The unspecified one is called like the empty string.
    match Nl80211Iftype::from_string(c.rvalue) {
        Some(t) => *iftype = t,
        None => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Failed to parse wlan interface type, ignoring assignment: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn wlan_init() -> WLan {
    WLan {
        wiphy: None,
        iftype: Nl80211Iftype::Unspecified,
        wds: None,
    }
}

pub static WLAN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "WLAN"],
    init: |_| NetDevData::WLan(wlan_init()),
    is_ready_to_create: Some(|m, netdev, _| wlan_get_wiphy(m, netdev).is_some()),
    create: Some(wlan_create),
    config_verify: Some(wlan_verify),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    skip_netdev_kind_check: true,
    ..NetDevVTable::DEFAULT
};
