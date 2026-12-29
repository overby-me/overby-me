//! `src/shared/bus-wait-for-units.c`: waits until units reach a state.

use indexmap::IndexMap;
use sd_basic::time::USEC_INFINITY;
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::{Errno, Result, log_debug_errno, log_debug_errno_field, log_warning};
use sd_bus::{Bus, Message, Processed};

use crate::bus_locator::{
    BUS_SYSTEMD_MGR, BusLocator, bus_call_method_async, bus_match_signal_async,
};
use crate::bus_map_properties::{BusPropertiesMap, bus_map_job_id, bus_message_map_all_properties};
use crate::bus_property;
use crate::bus_util::{bus_maybe_exit_on_disconnect, is_disconnected};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusWaitForUnitsState {
    /// Nothing to wait for anymore, and nothing failed.
    Success,
    /// Nothing to wait for anymore, but something failed.
    Failure,
    Running,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BusWaitForUnitsFlags: u32 {
        /// Wait until the unit is no longer in maintenance state.
        const MAINTENANCE_END = 1 << 0;
        /// Wait until the unit is back in inactive or dead state.
        const INACTIVE = 1 << 1;
        /// Wait until there is no more job pending.
        const NO_JOB = 1 << 2;
        /// The unit was already referenced with RefUnit(), and is ours to unreference.
        const REFFED = 1 << 3;
    }
}

/// Told the object path, and whether the unit got there or something went wrong.
pub type UnitCallback = Box<dyn FnMut(&str, bool)>;

struct WaitForItem {
    flags: BusWaitForUnitsFlags,
    properties_changed: sd_bus::MatchRule,
    /// The cookie of the reply to GetAll().
    get_all: Option<u64>,
    unit_callback: Option<UnitCallback>,

    active_state: Option<String>,
    job_id: u32,
    clean_result: Option<String>,
    live_mount_result: Option<String>,
}

static MAP: &[BusPropertiesMap<WaitForItem>] = &[
    bus_property!("ActiveState", "s", active_state),
    bus_property!("Job", "(uo)", job_id, bus_map_job_id),
    bus_property!("CleanResult", "s", clean_result),
    bus_property!("LiveMountResult", "s", live_mount_result),
];

pub struct BusWaitForUnits {
    /// `None` once disconnected.
    bus: Option<Bus>,
    /// By object path.
    items: IndexMap<String, WaitForItem>,
    state: BusWaitForUnitsState,
    has_failed: bool,
}

const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";

fn unit_locator(path: &str) -> BusLocator<'_> {
    BusLocator {
        path,
        interface: UNIT_INTERFACE,
        ..BUS_SYSTEMD_MGR
    }
}

pub fn bus_wait_for_units_new(bus: &Bus) -> BusWaitForUnits {
    BusWaitForUnits {
        bus: Some(bus.clone()),
        items: IndexMap::new(),
        state: BusWaitForUnitsState::Success,
        has_failed: false,
    }
}

impl WaitForItem {
    /// Whether the unit is where we want it. Notes failures in `has_failed`.
    fn check_ready(&self, has_failed: &mut bool) -> bool {
        let active_state = self.active_state.as_deref();

        if self.flags.contains(BusWaitForUnitsFlags::MAINTENANCE_END) {
            for result in [&self.clean_result, &self.live_mount_result] {
                if result.as_deref().is_some_and(|r| r != "success") {
                    *has_failed = true;
                }
            }
            if matches!(active_state, None | Some("maintenance")) {
                return false;
            }
        }

        if self.flags.contains(BusWaitForUnitsFlags::NO_JOB) && self.job_id != 0 {
            return false;
        }

        if self.flags.contains(BusWaitForUnitsFlags::INACTIVE) {
            if active_state == Some("failed") {
                *has_failed = true;
            } else if active_state != Some("inactive") {
                return false;
            }
        }
        true
    }
}

impl BusWaitForUnits {
    fn call_unit_callback_and_free(&mut self, path: &str, good: bool) {
        let Some(mut item) = self.items.shift_remove(path) else {
            return;
        };
        if let Some(callback) = &mut item.unit_callback {
            callback(path, good);
        }
        self.free_item(path, &item);
    }

    fn free_item(&self, path: &str, item: &WaitForItem) {
        let Some(bus) = &self.bus else { return };
        if item.flags.contains(BusWaitForUnitsFlags::REFFED)
            && let Err(e) = bus_call_method_async(bus, &unit_locator(path), "Unref", &())
        {
            log_debug_errno!(e, "Failed to drop reference to unit {path}, ignoring");
        }
        let _ = bus.remove_match(&item.properties_changed.to_string());
        if let Some(cookie) = item.get_all {
            bus.cancel_reply(cookie);
        }
    }

    fn check_ready(&mut self) {
        if self.bus.is_none() || self.items.is_empty() {
            self.state = if self.has_failed {
                BusWaitForUnitsState::Failure
            } else {
                BusWaitForUnitsState::Success
            };
        }
    }

    fn parse_properties(&mut self, path: &str, m: &Message) -> Result {
        let item = &mut self.items[path];
        bus_message_map_all_properties(m, MAP, item)?;
        if item.check_ready(&mut self.has_failed) {
            self.call_unit_callback_and_free(path, true);
            self.check_ready();
        }
        Ok(())
    }

    fn on_properties_changed(&mut self, path: &str, m: &Message) {
        match m.read::<&str>() {
            Ok(UNIT_INTERFACE) => {
                if let Err(e) = self.parse_properties(path, m) {
                    log_debug_errno!(e, "Failed to process PropertiesChanged signal");
                }
            }
            Ok(_) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to parse PropertiesChanged signal");
            }
        }
    }

    fn on_get_all_properties(&mut self, path: &str, m: &Message) {
        self.items[path].get_all = None;
        if let Some(e) = m.error() {
            self.has_failed = true;
            log_debug_errno_field!(e, "GetAll() failed for {path}: {e}");
            self.call_unit_callback_and_free(path, false);
            self.check_ready();
            return;
        }
        if let Err(e) = self.parse_properties(path, m) {
            log_debug_errno!(e, "Failed to process GetAll method reply");
        }
    }

    /// To be called with every message that comes in while there is something to wait for. Returns
    /// whether it was for us.
    pub fn process_message(&mut self, m: &Message) -> bool {
        if is_disconnected(m) {
            log_warning!("D-Bus connection terminated while waiting for unit.");
            if let Some(bus) = self.bus.take() {
                bus.close();
            }
            while let Some(path) = self.items.keys().next().cloned() {
                self.call_unit_callback_and_free(&path, false);
            }
            return true;
        }

        let reply_cookie = m.reply_cookie();
        let found = if reply_cookie != 0 {
            self.items
                .iter()
                .find(|(_, i)| i.get_all == Some(reply_cookie))
        } else {
            self.items
                .iter()
                .find(|(_, i)| i.properties_changed.matches(m))
        };
        let Some(path) = found.map(|(p, _)| p.clone()) else {
            return false;
        };
        if reply_cookie != 0 {
            self.on_get_all_properties(&path, m);
        } else {
            self.on_properties_changed(&path, m);
        }
        true
    }
}

impl Drop for BusWaitForUnits {
    fn drop(&mut self) {
        // Upstream drops the bus first, too: the units are not unreferenced, the connection goes away.
        self.bus = None;
        while let Some(path) = self.items.keys().next().cloned() {
            self.call_unit_callback_and_free(&path, false);
        }
    }
}

/// Returns false if the unit is already being waited for.
pub fn bus_wait_for_units_add_unit(
    d: &mut BusWaitForUnits,
    unit: &str,
    mut flags: BusWaitForUnitsFlags,
    callback: Option<UnitCallback>,
) -> Result<bool> {
    let path = unit_dbus_path_from_name(unit);
    if d.items.contains_key(&path) {
        return Ok(false);
    }
    let bus = d.bus.as_ref().ok_or(Errno::ENOTCONN)?;
    let locator = unit_locator(&path);
    let properties = BusLocator {
        interface: "org.freedesktop.DBus.Properties",
        ..locator
    };

    if !flags.contains(BusWaitForUnitsFlags::REFFED) {
        bus_call_method_async(bus, &locator, "Ref", &())
            .map_err(|e| log_debug_errno!(e, "Failed to add reference to unit {unit}"))?;
        flags |= BusWaitForUnitsFlags::REFFED;
    }

    let properties_changed = bus_match_signal_async(bus, &properties, "PropertiesChanged")
        .map_err(|e| log_debug_errno!(e, "Failed to request match for PropertiesChanged signal"))?;

    let interface = if flags.contains(BusWaitForUnitsFlags::MAINTENANCE_END) {
        ""
    } else {
        UNIT_INTERFACE
    };
    let get_all = bus_call_method_async(bus, &properties, "GetAll", &(interface,))
        .map_err(|e| log_debug_errno!(e, "Failed to request properties of unit {unit}"))?;

    let item = WaitForItem {
        flags,
        properties_changed,
        get_all: Some(get_all),
        unit_callback: callback,
        active_state: None,
        job_id: u32::MAX,
        clean_result: None,
        live_mount_result: None,
    };
    d.items.insert(path, item);
    d.state = BusWaitForUnitsState::Running;
    Ok(true)
}

/// Waits for all units. Messages that are about something else are lost.
pub fn bus_wait_for_units_run(d: &mut BusWaitForUnits) -> Result<BusWaitForUnitsState> {
    while d.state == BusWaitForUnitsState::Running {
        let Some(bus) = d.bus.clone() else { break };
        match bus.process()? {
            Processed::Message(m) => {
                d.process_message(&m);
                if is_disconnected(&m) {
                    bus_maybe_exit_on_disconnect(&bus);
                    // As upstream does on a connection of its own, which fails when it is used next.
                    return Err(Errno::ECONNRESET);
                }
            }
            Processed::Progress => {}
            Processed::Idle => {
                bus.wait(USEC_INFINITY)?;
            }
        }
    }
    Ok(d.state)
}

pub fn bus_wait_for_units_state(d: &BusWaitForUnits) -> BusWaitForUnitsState {
    d.state
}
