//! `src/core/dbus-timer.c`

use sd_basic::calendarspec::{calendar_spec_from_string, calendar_spec_to_string};
use sd_basic::time::{USEC_PER_MSEC, Usec, format_timespan};
use sd_basic::unit_def::UnitLoadState;
use sd_basic::{Errno, log_notice};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message};

use crate::dbus_util::{
    BusVtable, bus_property_get_triggered_unit, bus_set_transient_bool, bus_set_transient_usec,
    unit_property,
};
use crate::manager::Manager;
use crate::timer::{
    TimerBase, TimerValue, timer_base_to_usec_string, timer_free_values,
    timer_next_elapse_monotonic,
};
use crate::unit::{UnitIdx, UnitWriteFlags, unit_write_setting};

fn property_get_monotonic_timers(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let timers: Vec<_> = m[u]
        .timer()
        .values
        .iter()
        .filter(|v| v.base != TimerBase::Calendar)
        .map(|v| (timer_base_to_usec_string(v.base), v.value, v.next_elapse))
        .collect();
    Ok(reply.append(&timers)?)
}

fn property_get_calendar_timers(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let timers: Vec<_> = m[u]
        .timer()
        .values
        .iter()
        .filter(|v| v.base == TimerBase::Calendar)
        .map(|v| {
            (
                v.base.as_str(),
                v.calendar_spec.as_ref().map(calendar_spec_to_string),
                v.next_elapse,
            )
        })
        .collect();
    Ok(reply.append(&timers)?)
}

pub static BUS_TIMER_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!("Unit", "s", bus_property_get_triggered_unit, CONST),
        unit_property!(
            "TimersMonotonic",
            "a(stt)",
            property_get_monotonic_timers,
            EMITS_INVALIDATION
        ),
        unit_property!(
            "TimersCalendar",
            "a(sst)",
            property_get_calendar_timers,
            EMITS_INVALIDATION
        ),
        unit_property!(
            "OnClockChange",
            "b",
            |m, u| m[u].timer().on_clock_change,
            CONST
        ),
        unit_property!(
            "OnTimezoneChange",
            "b",
            |m, u| m[u].timer().on_timezone_change,
            CONST
        ),
        unit_property!(
            "NextElapseUSecRealtime",
            "t",
            |m, u| m[u].timer().next_elapse_realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "NextElapseUSecMonotonic",
            "t",
            |m, u| timer_next_elapse_monotonic(m[u].timer()),
            EMITS_CHANGE
        ),
        unit_property!(
            "LastTriggerUSec",
            "t",
            |m, u| m[u].timer().last_trigger.realtime,
            EMITS_CHANGE
        ),
        unit_property!(
            "LastTriggerUSecMonotonic",
            "t",
            |m, u| m[u].timer().last_trigger.monotonic,
            EMITS_CHANGE
        ),
        unit_property!(
            "Result",
            "s",
            |m, u| m[u].timer().result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "AccuracyUSec",
            "t",
            |m, u| m[u].timer().accuracy_usec,
            CONST
        ),
        unit_property!(
            "RandomizedDelayUSec",
            "t",
            |m, u| m[u].timer().random_delay_usec,
            CONST
        ),
        unit_property!(
            "RandomizedOffsetUSec",
            "t",
            |m, u| m[u].timer().random_offset_usec,
            CONST
        ),
        unit_property!(
            "FixedRandomDelay",
            "b",
            |m, u| m[u].timer().fixed_random_delay,
            CONST
        ),
        unit_property!("Persistent", "b", |m, u| m[u].timer().persistent, CONST),
        unit_property!("WakeSystem", "b", |m, u| m[u].timer().wake_system, CONST),
        unit_property!(
            "RemainAfterElapse",
            "b",
            |m, u| m[u].timer().remain_after_elapse,
            CONST
        ),
        unit_property!(
            "DeferReactivation",
            "b",
            |m, u| m[u].timer().defer_reactivation,
            CONST
        ),
    ],
);

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn timer_add_one_monotonic_spec(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    base: TimerBase,
    flags: UnitWriteFlags,
    usec: Usec,
) {
    if !flags.is_noop() {
        let setting = format!("{base}={}", format_timespan(usec, USEC_PER_MSEC));
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );

        let value = TimerValue {
            base,
            disabled: false,
            value: usec,
            calendar_spec: None,
            next_elapse: 0,
        };
        m[u].timer_mut().values.insert(0, value);
    }
}

fn timer_add_one_calendar_spec(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    base: TimerBase,
    flags: UnitWriteFlags,
    str: &str,
) -> BusResult {
    let spec = match calendar_spec_from_string(str) {
        Err(Errno::EINVAL) => return Err(invalid_args("Invalid calendar spec")),
        r => r?,
    };

    if !flags.is_noop() {
        let setting = format!("{base}={str}");
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );

        let value = TimerValue {
            base,
            disabled: false,
            value: 0,
            calendar_spec: Some(spec),
            next_elapse: 0,
        };
        m[u].timer_mut().values.insert(0, value);
    }
    Ok(())
}

fn bus_timer_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! set {
        ($set:ident, $field:ident) => {
            $set(m, u, name, message, flags, |u, v| u.timer_mut().$field = v)
        };
    }

    match name {
        "AccuracyUSec" => set!(bus_set_transient_usec, accuracy_usec),
        "AccuracySec" => {
            log_notice!(
                "Client is using obsolete AccuracySec= transient property, please use AccuracyUSec= instead."
            );
            bus_set_transient_usec(m, u, "AccuracyUSec", message, flags, |u, v| {
                u.timer_mut().accuracy_usec = v
            })
        }
        "RandomizedDelayUSec" => set!(bus_set_transient_usec, random_delay_usec),
        "RandomizedOffsetUSec" => set!(bus_set_transient_usec, random_offset_usec),
        "FixedRandomDelay" => set!(bus_set_transient_bool, fixed_random_delay),
        "WakeSystem" => set!(bus_set_transient_bool, wake_system),
        "Persistent" => set!(bus_set_transient_bool, persistent),
        "RemainAfterElapse" => set!(bus_set_transient_bool, remain_after_elapse),
        "OnTimezoneChange" => set!(bus_set_transient_bool, on_timezone_change),
        "OnClockChange" => set!(bus_set_transient_bool, on_clock_change),
        "DeferReactivation" => set!(bus_set_transient_bool, defer_reactivation),

        "TimersMonotonic" => {
            let timers: Vec<(&str, Usec)> = message.read()?;
            for (base_name, usec) in &timers {
                let base = TimerBase::from_string(base_name)
                    .filter(|b| *b != TimerBase::Calendar)
                    .ok_or_else(|| invalid_args(format!("Invalid timer base: {base_name}")))?;
                timer_add_one_monotonic_spec(m, u, name, base, flags, *usec);
            }
            if timers.is_empty() && !flags.is_noop() {
                timer_free_values(m, u);
                let _ = unit_write_setting(m, u, flags, name, "OnActiveSec=");
            }
            Ok(true)
        }

        "TimersCalendar" => {
            let timers: Vec<(&str, &str)> = message.read()?;
            for (base_name, str) in &timers {
                let base = TimerBase::from_string(base_name)
                    .filter(|b| *b == TimerBase::Calendar)
                    .ok_or_else(|| invalid_args(format!("Invalid timer base: {base_name}")))?;
                timer_add_one_calendar_spec(m, u, name, base, flags, str)?;
            }
            if timers.is_empty() && !flags.is_noop() {
                timer_free_values(m, u);
                let _ = unit_write_setting(m, u, flags, name, "OnCalendar=");
            }
            Ok(true)
        }

        "OnActiveSec" | "OnBootSec" | "OnStartupSec" | "OnUnitActiveSec" | "OnUnitInactiveSec" => {
            log_notice!(
                "Client is using obsolete {name}= transient property, please use TimersMonotonic= instead."
            );
            let base = TimerBase::from_string(name)
                .ok_or_else(|| invalid_args(format!("Unknown timer base {name}")))?;
            timer_add_one_monotonic_spec(m, u, name, base, flags, message.read()?);
            Ok(true)
        }

        "OnCalendar" => {
            log_notice!(
                "Client is using obsolete {name}= transient property, please use TimersCalendar= instead."
            );
            timer_add_one_calendar_spec(m, u, name, TimerBase::Calendar, flags, message.read()?)?;
            Ok(true)
        }

        _ => Ok(false),
    }
}

pub fn bus_timer_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return bus_timer_set_transient_property(m, u, name, message, flags);
    }
    Ok(false)
}
