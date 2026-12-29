//! `wifi-util.c`: questions about wireless interfaces.

use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, string_table};
use sd_netlink::netlink_types_genl::*;
use sd_netlink::{Message, Netlink};

const NL80211_CMD_GET_INTERFACE: u8 = 5;
const NL80211_CMD_GET_STATION: u8 = 17;

string_table! {
    /// With the kernel's numbers, `NL80211_IFTYPE_*`.
    pub enum Nl80211Iftype {
        /// Has no name.
        Unspecified = "",
        Adhoc = "ad-hoc",
        Station = "station",
        Ap = "ap",
        ApVlan = "ap-vlan",
        Wds = "wds",
        Monitor = "monitor",
        MeshPoint = "mesh-point",
        P2pClient = "p2p-client",
        P2pGo = "p2p-go",
        P2pDevice = "p2p-device",
        Ocb = "ocb",
        Nan = "nan",
        NanData = "nan-data",
        Pd = "pd",
    }
}

fn check_family(genl: &Netlink, reply: &Message) -> Result<bool> {
    let family = genl
        .genl_message_get_family_name(reply)
        .map_err(|e| log_debug_errno!(e, "Failed to determine genl family"))?;
    if family != NL80211_GENL_NAME {
        log_debug!("Received message of unexpected genl family '{family}', ignoring.");
        return Ok(false);
    }
    Ok(true)
}

fn new_message(genl: &Netlink, cmd: u8, ifindex: i32) -> Result<Message> {
    let mut m = genl
        .genl_message_new(NL80211_GENL_NAME, cmd)
        .map_err(|e| log_debug_errno!(e, "Failed to create generic netlink message"))?;
    m.append_u32(NL80211_ATTR_IFINDEX, ifindex as u32)
        .map_err(|e| log_debug_errno!(e, "Could not append NL80211_ATTR_IFINDEX attribute"))?;
    Ok(m)
}

/// The type, and the SSID if there is one that is text. Nothing if it is not known.
pub fn wifi_get_interface(
    genl: &Netlink,
    ifindex: i32,
) -> Result<Option<(Nl80211Iftype, Option<String>)>> {
    let mut m = new_message(genl, NL80211_CMD_GET_INTERFACE, ifindex)?;
    let reply = match genl.call(&mut m, 0) {
        // The obsolete WEXT driver.
        Err(Errno::ENODEV) => {
            log_debug_errno_field!(
                Errno::ENODEV,
                "Failed to request information about wifi interface {ifindex}. The device doesn't seem to have \
                 nl80211 interface. Ignoring."
            );
            return Ok(None);
        }
        r => r.map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to request information about wifi interface {ifindex}"
            )
        })?,
    };
    let Some(reply) = reply else {
        log_debug!(
            "No reply received to request for information about wifi interface {ifindex}, ignoring."
        );
        return Ok(None);
    };
    if !check_family(genl, &reply)? {
        return Ok(None);
    }

    let iftype = reply
        .read_u32(NL80211_ATTR_IFTYPE)
        .map_err(|e| log_debug_errno!(e, "Failed to get NL80211_ATTR_IFTYPE attribute"))?;
    let iftype = Nl80211Iftype::ALL
        .get(iftype as usize)
        .copied()
        .unwrap_or(Nl80211Iftype::Unspecified);

    let ssid = match reply.read_data(NL80211_ATTR_SSID) {
        Err(Errno::ENODATA) => None,
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to get NL80211_ATTR_SSID attribute"
            ));
        }
        Ok([]) => {
            log_debug!("SSID has zero length, ignoring it.");
            None
        }
        Ok(ssid) if ssid.contains(&0) => {
            log_debug!("SSID contains NUL characters, ignoring it.");
            None
        }
        Ok(ssid) => Some(String::from_utf8_lossy(ssid).into_owned()),
    };
    Ok(Some((iftype, ssid)))
}

/// The BSSID of the access point, nothing if there is none.
pub fn wifi_get_station(genl: &Netlink, ifindex: i32) -> Result<Option<EtherAddr>> {
    let mut m = new_message(genl, NL80211_CMD_GET_STATION, ifindex)?;
    m.set_flags((libc::NLM_F_REQUEST | libc::NLM_F_ACK | libc::NLM_F_DUMP) as u16)
        .map_err(|e| log_debug_errno!(e, "Failed to set dump flag"))?;
    let reply = genl
        .call(&mut m, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to request information about wifi station"))?;
    let Some(reply) = reply else {
        log_debug!("No reply received to request for information about wifi station, ignoring.");
        return Ok(None);
    };
    if !check_family(genl, &reply)? {
        return Ok(None);
    }
    match reply.read_ether_addr(NL80211_ATTR_MAC) {
        Err(Errno::ENODATA) => Ok(None),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to get NL80211_ATTR_MAC attribute"
        )),
        Ok(bssid) => Ok(Some(bssid)),
    }
}
