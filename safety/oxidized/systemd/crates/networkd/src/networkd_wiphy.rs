//! Wireless radios, and whether they are turned off.

use sd_basic::errno::{errno_is_device_absent, errno_is_not_supported};
use sd_basic::path_util::{path_extract_directory, path_extract_filename};
use sd_device::{Device, DeviceAction, DeviceEnumerator, log_device_debug_errno, udev_available};
use sd_netlink::linux::{ARPHRD_ETHER, NL80211_CMD_DEL_WIPHY, NL80211_CMD_NEW_WIPHY};
use sd_netlink::netlink_types_genl::{
    NL80211_ATTR_WIPHY, NL80211_ATTR_WIPHY_NAME, NL80211_GENL_NAME,
};

use crate::log_macros::HasIfname;
use crate::prelude::*;
use crate::wifi_util::nl80211_cmd_to_string;

/// Not the numbers of the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RfkillState {
    Unknown,
    Unblocked,
    /// By software.
    Soft,
    /// By a switch for example.
    Hard,
}

pub struct Wiphy {
    pub index: u32,
    pub name: RefCell<Rc<str>>,
    pub dev: RefCell<Option<Device>>,
    pub rfkill: RefCell<Option<Device>>,
    /// So that only changes are logged.
    pub rfkill_state: Cell<RfkillState>,
}

impl HasIfname for Wiphy {
    fn log_ifname(&self) -> Option<Rc<str>> {
        Some(Rc::clone(&self.name.borrow()))
    }
}

fn wiphy_free(m: &mut Manager, w: &Rc<Wiphy>) {
    m.wiphy_by_index.remove(&w.index);
    m.wiphy_by_name.retain(|_, other| !Rc::ptr_eq(other, w));
}

fn wiphy_new(m: &mut Manager, message: &Message) -> Result<Rc<Wiphy>> {
    let index = message.read_u32(NL80211_ATTR_WIPHY)?;
    let name = message.read_string(NL80211_ATTR_WIPHY_NAME)?;
    if m.wiphy_by_name.contains_key(&name) {
        return Err(Errno::EEXIST);
    }
    let w = Rc::new(Wiphy {
        index,
        name: RefCell::new(name.as_str().into()),
        dev: RefCell::new(None),
        rfkill: RefCell::new(None),
        rfkill_state: Cell::new(RfkillState::Unknown),
    });
    m.wiphy_by_index.insert(index, Rc::clone(&w));
    m.wiphy_by_name.insert(name, Rc::clone(&w));
    log_link_debug!(w, "Saved new wiphy: index={index}");
    Ok(w)
}

pub fn wiphy_get_by_index(m: &Manager, index: u32) -> Option<Rc<Wiphy>> {
    m.wiphy_by_index.get(&index).cloned()
}

pub fn wiphy_get_by_name(m: &Manager, name: &str) -> Option<Rc<Wiphy>> {
    m.wiphy_by_name.get(name).cloned()
}

fn link_get_wiphy(m: &Manager, link: &Link) -> Result<Rc<Wiphy>> {
    if link.iftype != ARPHRD_ETHER {
        return Err(Errno::EOPNOTSUPP);
    }
    let dev = link.dev.borrow().clone().ok_or(Errno::ENODEV)?;
    // Without a type it is no wireless interface either.
    if dev.devtype().map_or_else(
        |e| {
            if e == Errno::ENOENT {
                Ok(false)
            } else {
                Err(e)
            }
        },
        |t| Ok(t == "wlan"),
    )? {
        let phy = dev.new_child("phy80211")?;
        wiphy_get_by_name(m, &phy.sysname()?).ok_or(Errno::ENODEV)
    } else {
        Err(Errno::EOPNOTSUPP)
    }
}

fn rfkill_get_state(dev: &Device) -> Result<RfkillState> {
    // There are no events for changes of these.
    dev.clear_sysattr_cache();
    let blocked = |sysattr| match dev.sysattr_bool(sysattr) {
        Err(Errno::ENOENT) => Ok(false),
        r => r,
    };
    if blocked("soft")? {
        Ok(RfkillState::Soft)
    } else if blocked("hard")? {
        Ok(RfkillState::Hard)
    } else {
        Ok(RfkillState::Unblocked)
    }
}

fn wiphy_rfkilled(w: &Wiphy) -> Result<bool> {
    let rfkill = w.rfkill.borrow().clone();
    let (state, message) = match rfkill.filter(|_| udev_available()) {
        Some(rfkill) => {
            let state = rfkill_get_state(&rfkill)
                .map_err(|e| log_link_debug_errno!(w, e, "Could not get rfkill state"))?;
            let message = match state {
                RfkillState::Soft => "The radio transmitter is turned off by software.",
                RfkillState::Hard => {
                    "The radio transmitter is forced off by something outside of the driver's control."
                }
                RfkillState::Unblocked | RfkillState::Unknown => {
                    "The radio transmitter is unblocked."
                }
            };
            (state, message)
        }
        None if !udev_available() => (
            RfkillState::Unblocked,
            "Running in container, assuming the radio transmitter is unblocked.",
        ),
        None => (
            RfkillState::Unblocked,
            "No rfkill device found, assuming the radio transmitter is unblocked.",
        ),
    };
    if w.rfkill_state.replace(state) != state {
        log_link_debug!(w, "{message}");
    }
    Ok(state != RfkillState::Unblocked)
}

/// Whether the radio of the link is turned off. False for links without one.
pub fn link_rfkilled(m: &Manager, link: &Link) -> Result<bool> {
    match link_get_wiphy(m, link) {
        Err(e) if errno_is_not_supported(e) || errno_is_device_absent(e) => Ok(false),
        Err(e) => Err(log_link_debug_errno!(link, e, "Could not get phy")),
        Ok(w) => wiphy_rfkilled(&w),
    }
}

/// Returns whether it is another one than before.
fn wiphy_update_name(m: &mut Manager, w: &Rc<Wiphy>, message: &Message) -> Result<bool> {
    let name = match message.read_string(NL80211_ATTR_WIPHY_NAME) {
        Err(Errno::ENODATA) => return Ok(false),
        r => r?,
    };
    if **w.name.borrow() == *name {
        return Ok(false);
    }
    log_link_debug!(w, "Wiphy name change detected, renamed to {name}.");

    m.wiphy_by_name.retain(|_, other| !Rc::ptr_eq(other, w));
    *w.name.borrow_mut() = name.as_str().into();
    if m.wiphy_by_name.contains_key(&name) {
        return Err(Errno::EEXIST);
    }
    m.wiphy_by_name.insert(name, Rc::clone(w));
    Ok(true)
}

fn wiphy_update_device(w: &Wiphy) -> Result {
    if !udev_available() {
        return Ok(());
    }
    w.dev.take();
    let name = Rc::clone(&w.name.borrow());
    let dev = Device::new_from_subsystem_sysname("ieee80211", &name)?;
    log_link_debug!(w, "Found device: {}", dev.syspath());
    *w.dev.borrow_mut() = Some(dev);
    Ok(())
}

fn wiphy_update_rfkill(w: &Wiphy) -> Result {
    if !udev_available() {
        return Ok(());
    }
    w.rfkill.take();
    let Some(dev) = w.dev.borrow().clone() else {
        return Ok(());
    };

    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("rfkill", true);
    e.add_match_parent(&dev);
    let mut devices = e.devices().into_iter();
    // The kernel may not have made it yet, then there is an event later.
    let rfkill = devices.next().ok_or(Errno::ENODEV)?;
    if devices.next().is_some() {
        return Err(Errno::ENXIO);
    }
    log_link_debug!(w, "Found rfkill device: {}", rfkill.syspath());
    *w.rfkill.borrow_mut() = Some(rfkill);
    Ok(())
}

fn wiphy_update(w: &Wiphy) -> Result {
    match wiphy_update_device(w) {
        Err(e) if errno_is_device_absent(e) => {
            log_link_debug_errno!(w, e, "Failed to update wiphy device, ignoring");
        }
        r => r.map_err(|e| log_link_warning_errno!(w, e, "Failed to update wiphy device"))?,
    }
    match wiphy_update_rfkill(w) {
        Err(e) if errno_is_device_absent(e) => {
            log_link_debug_errno!(w, e, "Failed to update rfkill device, ignoring");
            Ok(())
        }
        r => r.map_err(|e| log_link_warning_errno!(w, e, "Failed to update rfkill device")),
    }
}

/// The command of a message of nl80211. `None` for all others, which are of no interest.
pub fn nl80211_message_get_command(m: &Manager, message: &Message) -> Option<u8> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(message, e, "nl80211: received error message, ignoring");
        }
        return None;
    }
    let genl = m.genl.as_ref()?;
    match genl.genl_message_get_family_name(message) {
        Err(e) => {
            log_debug_errno!(e, "nl80211: failed to determine genl family, ignoring");
            return None;
        }
        Ok(family) if family != NL80211_GENL_NAME => {
            log_debug!("nl80211: Received message of unexpected genl family '{family}', ignoring.");
            return None;
        }
        Ok(_) => (),
    }
    genl.genl_message_get_command(message)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "nl80211: failed to determine genl message command, ignoring"
            )
        })
        .ok()
}

/// What log messages call it.
pub fn nl80211_cmd_name(cmd: u8) -> String {
    format!("{}({cmd})", nl80211_cmd_to_string(cmd).unwrap_or("n/a"))
}

pub fn manager_genl_process_nl80211_wiphy(m: &mut Manager, message: &mut Message) -> Result<bool> {
    let Some(cmd) = nl80211_message_get_command(m, message) else {
        return Ok(false);
    };
    let index = match message.read_u32(NL80211_ATTR_WIPHY) {
        Ok(index) => index,
        Err(e) => {
            let cmd = nl80211_cmd_name(cmd);
            log_debug_errno!(
                e,
                "nl80211: received {cmd} message without valid index, ignoring"
            );
            return Ok(false);
        }
    };

    let w = wiphy_get_by_index(m, index);
    match (cmd, w) {
        (NL80211_CMD_NEW_WIPHY, w) => {
            let w = match w {
                None => match wiphy_new(m, message) {
                    Ok(w) => w,
                    Err(e) => {
                        log_warning_errno!(e, "Failed to save new wiphy, ignoring");
                        return Ok(false);
                    }
                },
                Some(w) => match wiphy_update_name(m, &w, message) {
                    Ok(true) => w,
                    Ok(false) => return Ok(false),
                    Err(e) => {
                        log_link_warning_errno!(w, e, "Failed to update wiphy name, ignoring");
                        return Ok(false);
                    }
                },
            };
            if let Err(e) = wiphy_update(&w) {
                log_link_warning_errno!(w, e, "Failed to update wiphy, ignoring");
            }
        }
        (NL80211_CMD_DEL_WIPHY, None) => {
            log_debug!("The kernel removed wiphy we do not know, ignoring.")
        }
        (NL80211_CMD_DEL_WIPHY, Some(w)) => {
            log_link_debug!(w, "Removed.");
            wiphy_free(m, &w);
        }
        (cmd, w) => log_link_debug!(
            w,
            "nl80211: received {} message, ignoring.",
            nl80211_cmd_name(cmd)
        ),
    }
    Ok(false)
}

pub fn manager_udev_process_wiphy(
    m: &mut Manager,
    device: &Device,
    action: DeviceAction,
) -> Result {
    let name = device
        .sysname()
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to get sysname"))?;
    match wiphy_get_by_name(m, &name) {
        // The message about it may still be on its way.
        None => {
            log_device_debug_errno!(
                device,
                Errno::ENODEV,
                "Failed to get Wiphy object, ignoring"
            );
        }
        Some(w) => *w.dev.borrow_mut() = (action != DeviceAction::Remove).then(|| device.clone()),
    }
    Ok(())
}

pub fn manager_udev_process_rfkill(
    m: &mut Manager,
    device: &Device,
    action: DeviceAction,
) -> Result {
    // If it was removed there is no parent to be found anymore.
    let parent_path = path_extract_directory(&device.syspath())
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to get parent syspath"))?;
    let parent_name = path_extract_filename(&parent_path)
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to get parent name"))?;
    match wiphy_get_by_name(m, &parent_name) {
        // The message about it may still be on its way.
        None => {
            log_device_debug_errno!(device, Errno::ENODEV, "Failed to get Wiphy object");
        }
        Some(w) => {
            *w.rfkill.borrow_mut() = (action != DeviceAction::Remove).then(|| device.clone())
        }
    }
    Ok(())
}
