//! `src/shared/bus-util.c`: what sd-bus has of it, and what only programs that wait and log need.

use std::cell::RefCell;

use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_bus::{Bus, Message, RuntimeScope, WeakBus};

pub use sd_bus::bus_util::*;

pub fn bus_log_parse_error(e: impl Into<Errno>) -> Errno {
    log_error_errno!(e.into(), "Failed to parse bus message")
}

pub fn bus_log_parse_error_debug(e: impl Into<Errno>) -> Errno {
    log_debug_errno!(e.into(), "Failed to parse bus message")
}

pub fn bus_log_create_error(e: impl Into<Errno>) -> Errno {
    log_error_errno!(e.into(), "Failed to create bus message")
}

thread_local! {
    static EXIT_ON_DISCONNECT: RefCell<Vec<WeakBus>> = const { RefCell::new(Vec::new()) };
}

/// `sd_bus_set_exit_on_disconnect()`: those who wait for messages end the program when they are told
/// that this connection is gone.
pub fn bus_set_exit_on_disconnect(bus: &Bus) {
    EXIT_ON_DISCONNECT.with_borrow_mut(|l| {
        l.retain(|b| b.upgrade().is_some());
        l.push(bus.downgrade());
    });
}

/// `bus_connect_transport()` as upstream has it: losing the connection ends the program.
pub fn bus_connect_transport_or_exit(
    transport: BusTransport,
    host: Option<&str>,
    scope: RuntimeScope,
) -> Result<Bus> {
    let bus = bus_connect_transport(transport, host, scope)?;
    bus_set_exit_on_disconnect(&bus);
    Ok(bus)
}

/// To be called after the message that the connection is gone was dealt with.
#[expect(
    clippy::exit,
    reason = "what sd_bus_set_exit_on_disconnect() is for, sd-bus itself calls exit() in C"
)]
pub fn bus_maybe_exit_on_disconnect(bus: &Bus) {
    if EXIT_ON_DISCONNECT.with_borrow(|l| l.iter().any(|b| b.upgrade().as_ref() == Some(bus))) {
        log_debug!("Bus connection disconnected, exiting.");
        std::process::exit(libc::EXIT_FAILURE);
    }
}

/// Whether this is the message that tells that the connection is gone.
pub fn is_disconnected(m: &Message) -> bool {
    m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Disconnected"))
        && m.sender().is_none_or(|s| s == "org.freedesktop.DBus.Local")
}
