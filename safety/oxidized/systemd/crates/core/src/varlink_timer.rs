//! `src/core/varlink-timer.c`

use sd_basic::Result;
use sd_basic::calendarspec::calendar_spec_to_string;
use sd_varlink::json::{Builder, Value};

use crate::manager::Manager;
use crate::timer::{TimerValue, timer_base_to_usec_string, timer_next_elapse_monotonic};
use crate::unit::UnitIdx;
use crate::varlink_common::list_build_json;

fn timers_build_json(values: &[TimerValue]) -> Value {
    list_build_json(values, |value| {
        let b = Builder::new().enumeration("base", timer_base_to_usec_string(value.base).as_str());
        match &value.calendar_spec {
            Some(spec) => b.pair("calendar", calendar_spec_to_string(spec)),
            None => b.unsigned("usec", value.value),
        }
        .build()
    })
}

pub fn timer_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let t = m[u].timer();
    Ok(Builder::new()
        .non_null("Timers", timers_build_json(&t.values))
        .string_non_empty("Unit", m[u].trigger().map(|t| m[t].id.as_str()))
        .boolean("OnClockChange", t.on_clock_change)
        .boolean("OnTimezoneChange", t.on_timezone_change)
        .finite_usec("AccuracyUSec", t.accuracy_usec)
        .finite_usec_non_zero("RandomizedDelayUSec", t.random_delay_usec)
        .finite_usec_non_zero("RandomizedOffsetUSec", t.random_offset_usec)
        .boolean("FixedRandomDelay", t.fixed_random_delay)
        .boolean("Persistent", t.persistent)
        .boolean("WakeSystem", t.wake_system)
        .boolean("RemainAfterElapse", t.remain_after_elapse)
        .boolean("DeferReactivation", t.defer_reactivation)
        .build())
}

pub fn timer_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let t = m[u].timer();
    Ok(Builder::new()
        .enumeration("Result", t.result.as_str())
        .finite_usec("NextElapseUSecRealtime", t.next_elapse_realtime)
        .finite_usec("NextElapseUSecMonotonic", timer_next_elapse_monotonic(t))
        .dual_timestamp_non_null("LastTriggerUSec", &t.last_trigger)
        .build())
}
