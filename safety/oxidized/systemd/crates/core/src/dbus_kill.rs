//! `src/core/dbus-kill.c`

use sd_basic::signal_util::{signal_to_string, signal_valid};
use sd_bus::bus_objects::SD_BUS_VTABLE_PROPERTY_CONST as CONST;
use sd_bus::{BusResult, Message};

use crate::dbus_util::{
    BusVtable, bus_set_transient_bool, bus_set_transient_parse, bus_set_transient_to_string,
    unit_property,
};
use crate::kill::KillMode;
use crate::manager::Manager;
use crate::unit::{UnitIdx, UnitWriteFlags};

pub static BUS_KILL_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!(
            "KillMode",
            "s",
            |m, u| m[u].kill().kill_mode.as_str(),
            CONST
        ),
        unit_property!("KillSignal", "i", |m, u| m[u].kill().kill_signal, CONST),
        unit_property!(
            "RestartKillSignal",
            "i",
            |m, u| m[u].kill().restart_kill_signal(),
            CONST
        ),
        unit_property!(
            "FinalKillSignal",
            "i",
            |m, u| m[u].kill().final_kill_signal,
            CONST
        ),
        unit_property!("SendSIGKILL", "b", |m, u| m[u].kill().send_sigkill, CONST),
        unit_property!("SendSIGHUP", "b", |m, u| m[u].kill().send_sighup, CONST),
        unit_property!(
            "WatchdogSignal",
            "i",
            |m, u| m[u].kill().watchdog_signal,
            CONST
        ),
    ],
);

/// `signal_to_string_with_check()`
pub(crate) fn signal_to_string_with_check(signo: &i32) -> Option<String> {
    signal_valid(*signo).then(|| signal_to_string(*signo))
}

pub fn bus_kill_context_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! signal {
        ($field:ident) => {
            bus_set_transient_to_string(
                m,
                u,
                name,
                message,
                flags,
                signal_to_string_with_check,
                |u, v| u.kill_mut().$field = v,
            )
        };
    }

    match name {
        "KillMode" => {
            bus_set_transient_parse(m, u, name, message, flags, KillMode::from_string, |u, v| {
                u.kill_mut().kill_mode = v
            })
        }
        "SendSIGHUP" => bus_set_transient_bool(m, u, name, message, flags, |u, v| {
            u.kill_mut().send_sighup = v
        }),
        "SendSIGKILL" => bus_set_transient_bool(m, u, name, message, flags, |u, v| {
            u.kill_mut().send_sigkill = v
        }),
        "KillSignal" => signal!(kill_signal),
        "RestartKillSignal" => signal!(restart_kill_signal),
        "FinalKillSignal" => signal!(final_kill_signal),
        "WatchdogSignal" => signal!(watchdog_signal),
        _ => Ok(false),
    }
}
