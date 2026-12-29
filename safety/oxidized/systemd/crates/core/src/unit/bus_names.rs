//! Following who owns a name on the bus, for services with BusName=.

use std::rc::Rc;

use sd_basic::{log_error_errno, log_warning_errno};
use sd_bus::Message;
use sd_bus::names::SD_BUS_ERROR_NAME_HAS_NO_OWNER;

use super::*;
use crate::dbus::{
    BusReplyHandler, bus_add_match_async_full, bus_call_method_async_full, bus_slot_unref,
};

fn unref_slots(m: &mut Manager, u: UnitIdx) {
    let mut slots = [m[u].match_bus_slot.take(), m[u].get_name_owner_slot.take()];
    slots.iter_mut().for_each(|slot| bus_slot_unref(m, slot));
}

fn notify_owner_change(m: &mut Manager, u: UnitIdx, new_owner: Option<&str>, from_signal: bool) {
    if let Some(bus_name_owner_change) = unit_vtable(m, u).bus_name_owner_change {
        bus_name_owner_change(m, u, new_owner, from_signal);
    }
}

fn signal_name_owner_changed_install_handler(m: &mut Manager, u: UnitIdx, message: &Message) {
    let Some(e) = message.error() else { return };
    log_unit_error_errno_field!(
        m,
        u,
        e,
        "Unexpected error response on installing NameOwnerChanged signal match: {}",
        e.bus_error_message()
    );
    // Without the signal the answer to GetNameOwner() is of no use either.
    unref_slots(m, u);
    notify_owner_change(m, u, None, true);
}

fn signal_name_owner_changed(m: &mut Manager, u: UnitIdx, message: &Message) {
    match message.read_args::<(&str, &str, &str)>() {
        Ok((_, _, new_owner)) => {
            notify_owner_change(m, u, Some(new_owner).filter(|o| !o.is_empty()), true)
        }
        Err(e) => {
            log_error_errno!(e, "Failed to parse bus message");
        }
    }
}

fn get_name_owner_handler(m: &mut Manager, u: UnitIdx, message: &Message) {
    m[u].get_name_owner_slot = None;

    let new_owner = if let Some(e) = message.error() {
        if !e.has_name(SD_BUS_ERROR_NAME_HAS_NO_OWNER) {
            log_unit_error_errno_field!(
                m,
                u,
                e,
                "Unexpected error response from GetNameOwner(): {}",
                e.bus_error_message()
            );
        }
        None
    } else {
        match message.read::<&str>() {
            Ok(owner) => Some(owner),
            Err(e) => {
                log_error_errno!(e, "Failed to parse bus message");
                return;
            }
        }
    };

    // This was asked right after connecting to the bus, when the owner may
    // still be about to do the same. So its absence is not the last word.
    notify_owner_change(m, u, new_owner, false);
}

/// The unit can be gone by the time a message arrives.
fn handler_for(u: UnitIdx, f: fn(&mut Manager, UnitIdx, &Message)) -> BusReplyHandler {
    Rc::new(move |m: &mut Manager, message: &Message| {
        if m.unit_exists(u) {
            f(m, u, message);
        }
    })
}

pub fn unit_install_bus_match(m: &mut Manager, u: UnitIdx, name: &str) -> Result {
    if m[u].match_bus_slot.is_some() || m[u].get_name_owner_slot.is_some() {
        return Err(Errno::EBUSY);
    }

    // This is how the end of the start of a service is detected, so do not
    // give up before the service does.
    let timeout_usec = unit_vtable(m, u)
        .get_timeout_start_usec
        .map_or(0, |f| f(m, u));

    let rule = format!(
        "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',\
         interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"
    );
    let slot = bus_add_match_async_full(
        m,
        &rule,
        handler_for(u, signal_name_owner_changed),
        handler_for(u, signal_name_owner_changed_install_handler),
        timeout_usec,
    )?;
    m[u].match_bus_slot = Some(slot);

    let mut message = Message::new_method_call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
    )?;
    message.append(name)?;
    match bus_call_method_async_full(
        m,
        message,
        handler_for(u, get_name_owner_handler),
        timeout_usec,
    ) {
        Ok(slot) => m[u].get_name_owner_slot = Some(slot),
        Err(e) => {
            unref_slots(m, u);
            return Err(e);
        }
    }

    log_unit_debug!(m, u, "Watching D-Bus name '{name}'.");
    Ok(())
}

/// Only one unit can watch a name.
pub fn unit_watch_bus_name(m: &mut Manager, u: UnitIdx, name: &str) -> Result {
    if m.bus.api_bus.is_some() {
        unit_install_bus_match(m, u, name).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to subscribe to NameOwnerChanged signal for '{name}'"
            )
        })?;
    }
    // Otherwise the match is added as soon as there is a connection.

    match m.watch_bus.get(name) {
        Some(other) if *other != u => {
            unref_slots(m, u);
            Err(log_warning_errno!(
                Errno::EEXIST,
                "Failed to put bus name to hashmap"
            ))
        }
        _ => {
            m.watch_bus.insert(name.to_owned(), u);
            Ok(())
        }
    }
}

pub fn unit_unwatch_bus_name(m: &mut Manager, u: UnitIdx, name: &str) {
    if m.watch_bus.get(name) == Some(&u) {
        m.watch_bus.shift_remove(name);
    }
    unref_slots(m, u);
}
