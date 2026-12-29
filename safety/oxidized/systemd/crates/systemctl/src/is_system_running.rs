//! `src/systemctl/systemctl-is-system-running.c`

use sd_basic::sd_daemon::sd_booted;
use sd_basic::time::USEC_INFINITY;
use sd_basic::virt::running_in_chroot;
use sd_basic::{Result, log_warning_errno, log_warning_errno_field};
use sd_bus::{Bus, MatchRule, Processed};
use sd_bus_shared::bus_locator::{
    BUS_SYSTEMD_MGR, bus_call_method, bus_get_property_value, bus_match_signal_async,
};
use sd_bus_shared::bus_util::{BusTransport, bus_maybe_exit_on_disconnect, is_disconnected};

use crate::systemctl::Context;
use crate::util::BusFocus;

/// Asks for the signal, and has PID 1 send it: on the API bus it only sends signals if there is at
/// least one subscriber.
fn subscribe_startup_finished(bus: &Bus) -> Option<MatchRule> {
    let rule = bus_match_signal_async(bus, &BUS_SYSTEMD_MGR, "StartupFinished")
        .map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to acquire match for StartupFinished, will not wait for startup completion"
            )
        })
        .ok()?;
    if let Err(e) = bus_call_method(bus, &BUS_SYSTEMD_MGR, "Subscribe", &()) {
        log_warning_errno_field!(
            e,
            "Failed to enable service manager subscription, will not wait for startup completion: {e}"
        );
        return None;
    }
    Some(rule)
}

fn wait_for_startup_finished(bus: &Bus, rule: &MatchRule) -> Result<String> {
    loop {
        match bus.process()? {
            Processed::Message(m) if rule.matches(&m) => {
                return Ok(bus_get_property_value(
                    bus,
                    &BUS_SYSTEMD_MGR,
                    "SystemState",
                )?);
            }
            Processed::Message(m) if is_disconnected(&m) => bus_maybe_exit_on_disconnect(bus),
            Processed::Message(_) | Processed::Progress => {}
            Processed::Idle => {
                bus.wait(USEC_INFINITY)?;
            }
        }
    }
}

pub fn verb_is_system_running(_args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let unknown = |c: &Context| {
        if !c.quiet {
            println!("unknown");
        }
        Ok(libc::EXIT_FAILURE)
    };

    if c.root.as_ref().is_some_and(|r| !r.is_empty())
        || running_in_chroot().unwrap_or(false)
        || (c.transport == BusTransport::Local && !sd_booted().unwrap_or(true))
    {
        if !c.quiet {
            println!("offline");
        }
        return Ok(libc::EXIT_FAILURE);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;

    // Before asking for the state, or else the signal could come in between.
    let rule = if c.wait {
        subscribe_startup_finished(&bus)
    } else {
        None
    };

    let mut state: String = match bus_get_property_value(&bus, &BUS_SYSTEMD_MGR, "SystemState") {
        Ok(state) => state,
        Err(e) => {
            log_warning_errno_field!(e, "Failed to query system state: {e}");
            return unknown(c);
        }
    };

    if let Some(rule) = &rule
        && matches!(state.as_str(), "initializing" | "starting")
    {
        state = match wait_for_startup_finished(&bus, rule) {
            Ok(state) => state,
            Err(e) => {
                log_warning_errno!(e, "Failed to get property from event loop");
                return unknown(c);
            }
        };
    }

    if !c.quiet {
        println!("{state}");
    }
    Ok(if state == "running" {
        libc::EXIT_SUCCESS
    } else {
        libc::EXIT_FAILURE
    })
}
