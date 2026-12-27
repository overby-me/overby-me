//! `src/core/timer.c`

use std::fmt::Write;
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;

use sd_basic::calendarspec::{CalendarSpec, calendar_spec_next_usec, calendar_spec_to_string};
use sd_basic::errno::errno_of;
use sd_basic::fdset::FdSet;
use sd_basic::fs_util::touch_file;
use sd_basic::id128::{Id128, sd_id128_get_machine};
use sd_basic::random_util::random_u64;
use sd_basic::serialize::{
    deserialize_dual_timestamp, deserialize_usec, serialize_dual_timestamp, serialize_item,
    serialize_usec,
};
use sd_basic::siphash24::Siphash;
use sd_basic::special::{
    SPECIAL_SHUTDOWN_TARGET, SPECIAL_SYSINIT_TARGET, SPECIAL_TIME_SET_TARGET,
    SPECIAL_TIME_SYNC_TARGET, SPECIAL_TIMERS_TARGET,
};
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::string_util::{strnull, yes_no};
use sd_basic::time::{
    DualTimestamp, TripleTimestamp, USEC_INFINITY, Usec, format_timespan, format_timestamp,
    map_clock_usec, now, timespec_load, usec_add, usec_shift_clock, usec_sub_unsigned,
};
use sd_basic::unit_def::{JobMode, TimerState, UnitActiveState, UnitDependency, UnitLoadState};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, get_home_dir};
use sd_basic::virt::in_container;
use sd_basic::{Errno, Result, string_table};
use sd_event::{Enabled, SourceId};

use crate::dbus_timer::bus_timer_set_property;
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::execute::ExecCleanMask;
use crate::job::{JobType, job_set_activation_details};
use crate::manager::{Manager, ManagerTimestamp, manager_add_job};
use crate::unit::{
    ActivationDetailsKind, UnitDependencyMask, UnitIdx, UnitKind, UnitMountDependencyType,
    UnitVTable, activation_details_new, unit_acquire_invocation_id, unit_active_state,
    unit_add_dependency_by_name, unit_add_mounts_for, unit_add_two_dependencies,
    unit_add_two_dependencies_by_name, unit_load_fragment_and_dropin, unit_load_related_unit,
    unit_log_result, unit_notify, unit_stop_pending, unit_test_start_limit,
    unit_test_trigger_loaded,
};

string_table! {
    pub enum TimerBase {
        Active = "OnActiveSec",
        Boot = "OnBootSec",
        Startup = "OnStartupSec",
        UnitActive = "OnUnitActiveSec",
        UnitInactive = "OnUnitInactiveSec",
        Calendar = "OnCalendar",
    }
}

string_table! {
    pub enum TimerResult {
        Success = "success",
        FailureResources = "resources",
        FailureStartLimitHit = "start-limit-hit",
    }
}

#[derive(Clone, Debug)]
pub struct TimerValue {
    pub base: TimerBase,
    pub disabled: bool,

    /// For the monotonic bases.
    pub value: Usec,
    /// For `TimerBase::Calendar`.
    pub calendar_spec: Option<CalendarSpec>,
    pub next_elapse: Usec,
}

pub struct Timer {
    pub accuracy_usec: Usec,
    pub random_delay_usec: Usec,
    pub random_offset_usec: Usec,

    /// The one configured last comes first, as in upstream's list.
    pub values: Vec<TimerValue>,
    pub next_elapse_realtime: Usec,
    pub next_elapse_monotonic_or_boottime: Usec,
    pub last_trigger: DualTimestamp,

    pub state: TimerState,
    pub deserialized_state: TimerState,

    pub monotonic_event_source: Option<SourceId>,
    pub realtime_event_source: Option<SourceId>,

    pub result: TimerResult,

    pub persistent: bool,
    pub wake_system: bool,
    pub remain_after_elapse: bool,
    pub on_clock_change: bool,
    pub on_timezone_change: bool,
    pub fixed_random_delay: bool,
    pub defer_reactivation: bool,

    pub stamp_path: Option<String>,
}

impl Default for Timer {
    fn default() -> Self {
        Self {
            accuracy_usec: 0,
            random_delay_usec: 0,
            random_offset_usec: 0,
            values: Vec::new(),
            next_elapse_realtime: USEC_INFINITY,
            next_elapse_monotonic_or_boottime: USEC_INFINITY,
            last_trigger: DualTimestamp::NULL,
            state: TimerState::Dead,
            deserialized_state: TimerState::Dead,
            monotonic_event_source: None,
            realtime_event_source: None,
            result: TimerResult::Success,
            persistent: false,
            wake_system: false,
            remain_after_elapse: true,
            on_clock_change: false,
            on_timezone_change: false,
            fixed_random_delay: false,
            defer_reactivation: false,
            stamp_path: None,
        }
    }
}

impl Timer {
    /// `TIMER_MONOTONIC_CLOCK()`
    pub fn monotonic_clock(&self) -> libc::clockid_t {
        if self.wake_system {
            libc::CLOCK_BOOTTIME_ALARM
        } else {
            libc::CLOCK_MONOTONIC
        }
    }

    fn realtime_clock(&self) -> libc::clockid_t {
        if self.wake_system {
            libc::CLOCK_REALTIME_ALARM
        } else {
            libc::CLOCK_REALTIME
        }
    }
}

fn state_translation(state: TimerState) -> UnitActiveState {
    match state {
        TimerState::Dead => UnitActiveState::Inactive,
        TimerState::Waiting | TimerState::Running | TimerState::Elapsed => UnitActiveState::Active,
        TimerState::Failed => UnitActiveState::Failed,
    }
}

fn timer_init(m: &mut Manager, u: UnitIdx) {
    m[u].timer_mut().accuracy_usec = m.defaults.timer_accuracy_usec;
}

fn timer_drop_event_sources(m: &mut Manager, u: UnitIdx) {
    let t = m[u].timer_mut();
    let mut sources = [
        t.monotonic_event_source.take(),
        t.realtime_event_source.take(),
    ];
    for source in &mut sources {
        m.event.drop_source(source);
    }
}

pub fn timer_free_values(m: &mut Manager, u: UnitIdx) {
    m[u].timer_mut().values.clear();
}

fn timer_verify(m: &Manager, u: UnitIdx) -> Result {
    let t = m[u].timer();
    if t.values.is_empty() && !t.on_clock_change && !t.on_timezone_change {
        log_unit_error!(m, u, "Timer unit lacks value setting. Refusing.");
        return Err(Errno::ENOEXEC);
    }
    Ok(())
}

fn timer_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies {
        return Ok(());
    }

    let mask = UnitDependencyMask::DEFAULT;
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::Before,
        SPECIAL_TIMERS_TARGET,
        true,
        mask,
    )?;

    if m.is_system() {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::After,
            UnitDependency::Requires,
            SPECIAL_SYSINIT_TARGET,
            true,
            mask,
        )?;
        if m[u]
            .timer()
            .values
            .iter()
            .any(|v| v.base == TimerBase::Calendar)
        {
            for target in [SPECIAL_TIME_SYNC_TARGET, SPECIAL_TIME_SET_TARGET] {
                unit_add_dependency_by_name(m, u, UnitDependency::After, target, true, mask)?;
            }
        }
    }

    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_SHUTDOWN_TARGET,
        true,
        mask,
    )?;
    Ok(())
}

fn timer_add_trigger_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].trigger().is_some() {
        return Ok(());
    }
    let service = unit_load_related_unit(m, u, ".service")?;
    unit_add_two_dependencies(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Triggers,
        service,
        true,
        UnitDependencyMask::IMPLICIT,
    )?;
    Ok(())
}

fn timer_setup_persistent(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].timer().persistent {
        return Ok(());
    }

    let directory = if m.is_system() {
        let directory = "/var/lib/systemd/timers";
        unit_add_mounts_for(
            m,
            u,
            directory,
            UnitDependencyMask::FILE,
            UnitMountDependencyType::Requires,
        )?;
        directory.to_owned()
    } else if let Ok(e) = std::env::var("XDG_DATA_HOME") {
        format!("{e}/systemd/timers")
    } else {
        let home = get_home_dir()
            .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to determine home directory"))?;
        format!("{home}/.local/share/systemd/timers")
    };
    let stamp_path = format!("{directory}/stamp-{}", m[u].id);
    m[u].timer_mut().stamp_path = Some(stamp_path);
    Ok(())
}

/// The same for this unit on this machine at any time.
fn timer_get_fixed_delay_hash(m: &Manager, u: UnitIdx) -> u64 {
    const HASH_KEY: [u8; 16] = [
        0x51, 0x0a, 0xdb, 0x76, 0x29, 0x51, 0x42, 0xc2, 0x80, 0x35, 0xea, 0xe6, 0x8e, 0x3a, 0x37,
        0xbd,
    ];

    let machine_id = sd_id128_get_machine().unwrap_or_else(|e| {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to get machine ID for the fixed delay calculation, proceeding with 0"
        );
        Id128::NULL
    });
    fixed_delay_hash(
        &HASH_KEY,
        machine_id,
        m.is_system(),
        nix::unistd::getuid().as_raw(),
        &m[u].id,
    )
}

fn fixed_delay_hash(key: &[u8; 16], machine_id: Id128, system: bool, uid: u32, unit: &str) -> u64 {
    let mut state = Siphash::new(key);
    state.compress(machine_id.bytes);
    state.compress_boolean(system);
    state.compress(uid.to_ne_bytes());
    state.compress_string(unit);
    state.finalize()
}

fn timer_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the timer is loaded already"
    );

    unit_load_fragment_and_dropin(m, u, true)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }

    timer_add_trigger_dependencies(m, u)?;
    timer_setup_persistent(m, u)?;
    timer_add_default_dependencies(m, u)?;
    timer_verify(m, u)
}

fn timer_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let t = m[u].timer();
    let _ = write!(
        f,
        "{prefix}Timer State: {}\n\
         {prefix}Result: {}\n\
         {prefix}Unit: {}\n\
         {prefix}Persistent: {}\n\
         {prefix}WakeSystem: {}\n\
         {prefix}Accuracy: {}\n\
         {prefix}RemainAfterElapse: {}\n\
         {prefix}FixedRandomDelay: {}\n\
         {prefix}OnClockChange: {}\n\
         {prefix}OnTimeZoneChange: {}\n\
         {prefix}DeferReactivation: {}\n",
        t.state,
        t.result,
        m[u].trigger()
            .map_or("n/a", |trigger| m[trigger].id.as_str()),
        yes_no(t.persistent),
        yes_no(t.wake_system),
        format_timespan(t.accuracy_usec, 1),
        yes_no(t.remain_after_elapse),
        yes_no(t.fixed_random_delay),
        yes_no(t.on_clock_change),
        yes_no(t.on_timezone_change),
        yes_no(t.defer_reactivation),
    );
    for v in &t.values {
        let value = match &v.calendar_spec {
            Some(spec) => calendar_spec_to_string(spec),
            None => format_timespan(v.value, 0),
        };
        let _ = writeln!(f, "{prefix}{}: {value}", v.base);
    }
}

fn timer_set_state(m: &mut Manager, u: UnitIdx, state: TimerState) {
    let old_state = m[u].timer().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].timer_mut().state = state;

    if state != TimerState::Waiting {
        timer_drop_event_sources(m, u);
        let t = m[u].timer_mut();
        t.next_elapse_monotonic_or_boottime = USEC_INFINITY;
        t.next_elapse_realtime = USEC_INFINITY;
    }

    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        true,
    );
}

fn timer_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let t = m[u].timer();
    debug_assert_eq!(
        t.state,
        TimerState::Dead,
        "coldplug of a timer that has a state already"
    );
    match t.deserialized_state {
        state if state == t.state => {}
        TimerState::Waiting => timer_enter_waiting(m, u, false),
        state => timer_set_state(m, u, state),
    }
    Ok(())
}

fn timer_enter_dead(m: &mut Manager, u: UnitIdx, f: TimerResult) {
    let t = m[u].timer_mut();
    if t.result == TimerResult::Success || f == TimerResult::FailureStartLimitHit {
        t.result = f;
    }
    let result = t.result;
    let success = result == TimerResult::Success;
    unit_log_result(m, u, success, result.as_str());
    timer_set_state(
        m,
        u,
        if success {
            TimerState::Dead
        } else {
            TimerState::Failed
        },
    );
}

/// With `leave_around` the triggered unit can be restarted at any time, which
/// makes the timer elapse once more.
fn timer_enter_elapsed(m: &mut Manager, u: UnitIdx, leave_around: bool) {
    if m[u].timer().remain_after_elapse || leave_around {
        timer_set_state(m, u, TimerState::Elapsed);
    } else {
        timer_enter_dead(m, u, TimerResult::Success);
    }
}

fn add_random_delay(m: &Manager, u: UnitIdx, v: Usec) -> Usec {
    let t = m[u].timer();
    if t.random_delay_usec == 0 || v == USEC_INFINITY {
        return v;
    }
    let random = if t.fixed_random_delay {
        timer_get_fixed_delay_hash(m, u)
    } else {
        random_u64()
    };
    let add = random % t.random_delay_usec;
    log_unit_debug!(m, u, "Adding {} random time.", format_timespan(add, 0));
    v.saturating_add(add).min(USEC_INFINITY - 1)
}

/// The time after which to look for the next calendar event, and whether an
/// event before the boot is to be moved to the boot.
fn calendar_base(
    m: &Manager,
    u: UnitIdx,
    trigger: UnitIdx,
    ts: &TripleTimestamp,
    boot_monotonic: Usec,
) -> (Usec, bool) {
    let t = m[u].timer();
    let inactive_enter = &m[trigger].inactive_enter_timestamp;
    if t.defer_reactivation && inactive_enter.is_set() {
        let last_trigger = if t.last_trigger.is_set() {
            t.last_trigger.realtime
        } else {
            0
        };
        (inactive_enter.realtime.max(last_trigger), false)
    } else if t.last_trigger.is_set() {
        // Older than the boot means it is from the stamp file of a persistent
        // timer.
        (
            t.last_trigger.realtime,
            t.last_trigger.monotonic < boot_monotonic,
        )
    } else if m[u].inactive_exit_timestamp.is_set() {
        (m[u].inactive_exit_timestamp.realtime, false)
    } else {
        (ts.realtime, true)
    }
}

fn calendar_next_elapse(
    m: &Manager,
    u: UnitIdx,
    trigger: UnitIdx,
    spec: &CalendarSpec,
    ts: &TripleTimestamp,
) -> Result<Usec> {
    let t = m[u].timer();
    let boot_monotonic = m.timestamps[ManagerTimestamp::Userspace as usize].monotonic;
    let random_offset = match t.random_offset_usec {
        0 => 0,
        max => timer_get_fixed_delay_hash(m, u) % max,
    };

    let (mut b, rebase_after_boot_time) = calendar_base(m, u, trigger, ts, boot_monotonic);
    if b > ts.realtime {
        // The clock was set backwards since. The next event is the one after
        // now, not the one after a time that is yet to come.
        log_unit_debug!(
            m,
            u,
            "Calendar timer base time {} is in the future, recalculating from the current time.",
            strnull(format_timestamp(b).as_deref())
        );
        b = ts.realtime;
    }

    // The offset is added to the event afterwards, so it has to come off the
    // base, or a timer that fires late would skip the next event.
    let mut next_elapse = calendar_spec_next_usec(spec, usec_sub_unsigned(b, random_offset))?
        .wrapping_add(random_offset);

    if rebase_after_boot_time {
        // Makes RandomizedDelaySec= work at boot, too. The start of userspace
        // is taken from the monotonic clock as the wall clock may have been
        // off then.
        next_elapse = next_elapse.max(map_clock_usec(
            boot_monotonic,
            libc::CLOCK_MONOTONIC,
            libc::CLOCK_REALTIME,
        ));
    }
    Ok(next_elapse)
}

/// What a monotonic value counts from, `None` if that did not happen yet.
fn monotonic_base(
    m: &Manager,
    u: UnitIdx,
    trigger: UnitIdx,
    base: TimerBase,
    ts: &TripleTimestamp,
) -> Option<Usec> {
    let t = m[u].timer();
    let since_unit =
        |timestamp: Usec| Some(timestamp.max(t.last_trigger.monotonic)).filter(|b| *b > 0);
    match base {
        TimerBase::Active if state_translation(t.state) == UnitActiveState::Active => {
            Some(m[u].inactive_exit_timestamp.monotonic)
        }
        TimerBase::Active => Some(ts.monotonic),
        // CLOCK_MONOTONIC equals the uptime, but in a container that is the
        // one of the host, so our own startup has to do there.
        TimerBase::Boot if !in_container() => Some(0),
        TimerBase::Boot | TimerBase::Startup => {
            Some(m.timestamps[ManagerTimestamp::Userspace as usize].monotonic)
        }
        TimerBase::UnitActive => since_unit(m[trigger].inactive_exit_timestamp.monotonic),
        TimerBase::UnitInactive => since_unit(m[trigger].inactive_enter_timestamp.monotonic),
        #[expect(
            clippy::unreachable,
            reason = "the caller handles OnCalendar=, C has assert_not_reached() here"
        )]
        TimerBase::Calendar => unreachable!("not a monotonic base"),
    }
}

fn arm_event_source(
    m: &mut Manager,
    u: UnitIdx,
    source: Option<SourceId>,
    clock: libc::clockid_t,
    usec: Usec,
    name: &str,
    description: &'static str,
) -> Result<SourceId> {
    if let Some(source) = source {
        m.event.set_time(source, usec).map_err(|e| {
            log_unit_warning_errno!(m, u, e, "Failed to reschedule {name} event source")
        })?;
        m.event.set_enabled(source, Enabled::OneShot).map_err(|e| {
            log_unit_warning_errno!(m, u, e, "Failed to enable {name} event source")
        })?;
        return Ok(source);
    }

    let accuracy = m[u].timer().accuracy_usec;
    let source = m
        .event
        .add_time(
            clock,
            usec,
            accuracy,
            Rc::new(move |m: &mut Manager, _, _| {
                timer_dispatch(m, u);
                Ok(())
            }),
        )
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to add {name} event source"))?;
    m.event.set_description(source, description);
    Ok(source)
}

fn disarm_event_source(
    m: &mut Manager,
    u: UnitIdx,
    source: Option<SourceId>,
    name: &str,
) -> Result {
    let Some(source) = source else { return Ok(()) };
    m.event
        .set_enabled(source, Enabled::Off)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to disable {name} event source"))
}

fn timer_enter_waiting(m: &mut Manager, u: UnitIdx, time_change: bool) {
    if try_enter_waiting(m, u, time_change).is_err() {
        timer_enter_dead(m, u, TimerResult::FailureResources);
    }
}

fn try_enter_waiting(m: &mut Manager, u: UnitIdx, time_change: bool) -> Result {
    let Some(trigger) = m[u].trigger() else {
        log_unit_error!(m, u, "Unit to trigger vanished.");
        return Err(Errno::ENOENT);
    };

    let ts = TripleTimestamp::now();
    let clock = m[u].timer().monotonic_clock();
    let mut leave_around = false;
    let (mut earliest_monotonic, mut earliest_realtime) = (None, None);
    let earlier = |earliest: Option<Usec>, next: Usec| Some(earliest.map_or(next, |e| e.min(next)));

    let t = m[u].timer_mut();
    t.next_elapse_monotonic_or_boottime = 0;
    t.next_elapse_realtime = 0;

    for i in 0..m[u].timer().values.len() {
        let v = &m[u].timer().values[i];
        if v.disabled {
            continue;
        }

        if v.base == TimerBase::Calendar {
            let Some(Ok(next_elapse)) = v
                .calendar_spec
                .as_ref()
                .map(|spec| calendar_next_elapse(m, u, trigger, spec, &ts))
            else {
                continue;
            };
            m[u].timer_mut().values[i].next_elapse = next_elapse;
            earliest_realtime = earlier(earliest_realtime, next_elapse);
            continue;
        }

        leave_around |= matches!(v.base, TimerBase::UnitActive | TimerBase::UnitInactive);
        let Some(base) = monotonic_base(m, u, trigger, v.base, &ts) else {
            continue;
        };

        if !time_change {
            let last_trigger = m[u].timer().last_trigger;
            let is_oneshot = matches!(
                v.base,
                TimerBase::Active | TimerBase::Boot | TimerBase::Startup
            );

            // A one-shot that was calculated in this activation cycle already
            // must not move.
            let next_elapse = if v.next_elapse > 0 && last_trigger.monotonic > base && is_oneshot {
                v.next_elapse
            } else {
                usec_add(
                    usec_shift_clock(base, libc::CLOCK_MONOTONIC, clock),
                    v.value,
                )
            };
            let disabled = last_trigger.is_set() && next_elapse < ts.by_clock(clock) && is_oneshot;

            let v = &mut m[u].timer_mut().values[i];
            v.next_elapse = next_elapse;
            if disabled {
                v.disabled = true;
                continue;
            }
        }
        earliest_monotonic = earlier(earliest_monotonic, m[u].timer().values[i].next_elapse);
    }

    let t = m[u].timer();
    if earliest_monotonic.is_none()
        && earliest_realtime.is_none()
        && !t.on_timezone_change
        && !t.on_clock_change
    {
        log_unit_debug!(m, u, "Timer is elapsed.");
        timer_enter_elapsed(m, u, leave_around);
        return Ok(());
    }

    let (monotonic_source, realtime_source, realtime_clock) = (
        t.monotonic_event_source,
        t.realtime_event_source,
        t.realtime_clock(),
    );

    if let Some(next_elapse) = earliest_monotonic {
        let next_elapse = add_random_delay(m, u, next_elapse);
        m[u].timer_mut().next_elapse_monotonic_or_boottime = next_elapse;

        let left = usec_sub_unsigned(next_elapse, ts.by_clock(clock));
        log_unit_debug!(
            m,
            u,
            "Monotonic timer elapses in {}.",
            format_timespan(left, 0)
        );

        let source = arm_event_source(
            m,
            u,
            monotonic_source,
            clock,
            next_elapse,
            "monotonic",
            "timer-monotonic",
        )?;
        m[u].timer_mut().monotonic_event_source = Some(source);
    } else {
        disarm_event_source(m, u, monotonic_source, "monotonic")?;
    }

    if let Some(next_elapse) = earliest_realtime {
        let next_elapse = add_random_delay(m, u, next_elapse);
        m[u].timer_mut().next_elapse_realtime = next_elapse;

        log_unit_debug!(
            m,
            u,
            "Realtime timer elapses at {}.",
            strnull(format_timestamp(next_elapse).as_deref())
        );

        let source = arm_event_source(
            m,
            u,
            realtime_source,
            realtime_clock,
            next_elapse,
            "realtime",
            "timer-realtime",
        )?;
        m[u].timer_mut().realtime_event_source = Some(source);
    } else {
        disarm_event_source(m, u, realtime_source, "realtime")?;
    }

    timer_set_state(m, u, TimerState::Waiting);
    Ok(())
}

fn timer_enter_running(m: &mut Manager, u: UnitIdx) {
    if unit_stop_pending(m, u) {
        return;
    }

    let Some(trigger) = m[u].trigger() else {
        log_unit_error!(m, u, "Unit to trigger vanished.");
        return timer_enter_dead(m, u, TimerResult::FailureResources);
    };
    let mut details = activation_details_new(m, u);

    let job = match manager_add_job(m, JobType::Start, trigger, JobMode::Replace) {
        Ok(job) => job,
        Err(e) => {
            log_unit_warning!(
                m,
                u,
                "Failed to queue unit startup job: {}",
                e.bus_error_message()
            );
            return timer_enter_dead(m, u, TimerResult::FailureResources);
        }
    };

    let now = DualTimestamp::now();
    m[u].timer_mut().last_trigger = now;
    if let Some(details) = &mut details {
        details.kind = ActivationDetailsKind::Timer { last_trigger: now };
    }
    job_set_activation_details(m, job, details.as_ref());

    if let Some(path) = &m[u].timer().stamp_path {
        let _ = touch_file(
            path,
            true,
            now.realtime,
            UID_INVALID,
            GID_INVALID,
            MODE_INVALID,
        );
    }

    timer_set_state(m, u, TimerState::Running);
}

fn timer_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(m[u].timer().state, TimerState::Dead | TimerState::Failed),
        "start of a timer that is {}",
        m[u].timer().state
    );

    unit_acquire_invocation_id(m, u)?;

    // Those count from now on.
    for v in &mut m[u].timer_mut().values {
        if v.base == TimerBase::Active {
            v.disabled = false;
        }
    }

    if let Some(path) = m[u].timer().stamp_path.clone() {
        match std::fs::metadata(&path) {
            Ok(st) => {
                let ft = timespec_load(&libc::timespec {
                    tv_sec: st.mtime(),
                    tv_nsec: st.mtime_nsec(),
                });
                if ft < now(libc::CLOCK_REALTIME) {
                    m[u].timer_mut().last_trigger.realtime = ft;
                } else {
                    log_unit_warning!(
                        m,
                        u,
                        "Not using persistent file timestamp {} as it is in the future.",
                        strnull(format_timestamp(ft).as_deref())
                    );
                }
            }
            // The timer never ran before.
            Err(e) if errno_of(&e) == Errno::ENOENT => {
                let _ = touch_file(
                    &path,
                    true,
                    USEC_INFINITY,
                    UID_INVALID,
                    GID_INVALID,
                    MODE_INVALID,
                );
            }
            Err(_) => {}
        }
    }

    m[u].timer_mut().result = TimerResult::Success;
    timer_enter_waiting(m, u, false);
    Ok(true)
}

fn timer_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(
            m[u].timer().state,
            TimerState::Waiting | TimerState::Running | TimerState::Elapsed
        ),
        "stop of a timer that is {}",
        m[u].timer().state
    );
    timer_enter_dead(m, u, TimerResult::Success);
    Ok(true)
}

fn timer_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, _fds: &mut FdSet) -> Result {
    let t = m[u].timer();
    let _ = serialize_item(f, "state", t.state.as_str());
    let _ = serialize_item(f, "result", t.result.as_str());
    if t.last_trigger.is_set() {
        let _ = serialize_usec(f, "last-trigger-realtime", t.last_trigger.realtime);
    }
    if t.last_trigger.monotonic > 0 {
        let _ = serialize_usec(f, "last-trigger-monotonic", t.last_trigger.monotonic);
    }
    Ok(())
}

fn timer_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    _fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match TimerState::from_string(value) {
            Some(state) => m[u].timer_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state value: {value}"),
        },
        "result" => match TimerResult::from_string(value) {
            None => log_unit_debug!(m, u, "Failed to parse result value: {value}"),
            Some(TimerResult::Success) => {}
            Some(f) => m[u].timer_mut().result = f,
        },
        "last-trigger-realtime" => {
            if let Ok(usec) = deserialize_usec(value) {
                m[u].timer_mut().last_trigger.realtime = usec;
            }
        }
        "last-trigger-monotonic" => {
            if let Ok(usec) = deserialize_usec(value) {
                m[u].timer_mut().last_trigger.monotonic = usec;
            }
        }
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn timer_dispatch(m: &mut Manager, u: UnitIdx) {
    if m[u].timer().state != TimerState::Waiting {
        return;
    }
    log_unit_debug!(m, u, "Timer elapsed.");
    timer_enter_running(m, u);
}

fn timer_trigger_notify(m: &mut Manager, u: UnitIdx, other: UnitIdx) {
    debug_assert!(
        m[other].load_state.is_complete(),
        "notified by a unit that is not loaded"
    );

    // Those count from the change that this is about.
    for v in &mut m[u].timer_mut().values {
        if matches!(v.base, TimerBase::UnitActive | TimerBase::UnitInactive) {
            v.disabled = false;
        }
    }

    match m[u].timer().state {
        TimerState::Waiting | TimerState::Elapsed => timer_enter_waiting(m, u, false),
        TimerState::Running => {
            if unit_active_state(m, other).is_inactive_or_failed() {
                log_unit_debug!(m, u, "Got notified about unit deactivation.");
                timer_enter_waiting(m, u, false);
            }
        }
        TimerState::Dead | TimerState::Failed => {}
    }
}

fn timer_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].timer().state == TimerState::Failed {
        timer_set_state(m, u, TimerState::Dead);
    }
    m[u].timer_mut().result = TimerResult::Success;
}

fn timer_time_change(m: &mut Manager, u: UnitIdx) {
    let t = m[u].timer_mut();
    if t.state != TimerState::Waiting {
        return;
    }

    // If the last trigger is in the future the clock was set backwards. Rewind
    // as well, or nothing would happen until that time comes again.
    t.last_trigger.realtime = t.last_trigger.realtime.min(now(libc::CLOCK_REALTIME));

    if t.on_clock_change {
        log_unit_debug!(m, u, "Time change, triggering activation.");
        timer_enter_running(m, u);
    } else {
        log_unit_debug!(m, u, "Time change, recalculating next elapse.");
        timer_enter_waiting(m, u, true);
    }
}

fn timer_timezone_change(m: &mut Manager, u: UnitIdx) {
    let t = m[u].timer();
    if t.state != TimerState::Waiting {
        return;
    }

    if t.on_timezone_change {
        log_unit_debug!(m, u, "Timezone change, triggering activation.");
        timer_enter_running(m, u);
    } else {
        log_unit_debug!(m, u, "Timezone change, recalculating next elapse.");
        timer_enter_waiting(m, u, false);
    }
}

fn timer_clean(m: &mut Manager, u: UnitIdx, mask: ExecCleanMask) -> Result {
    debug_assert!(!mask.is_empty(), "asked to clean nothing");

    if m[u].timer().state != TimerState::Dead {
        return Err(Errno::EBUSY);
    }
    if mask != ExecCleanMask::STATE {
        return Err(Errno::EUNATCH);
    }

    timer_setup_persistent(m, u)?;
    let path = m[u].timer().stamp_path.as_ref().ok_or(Errno::EUNATCH)?;
    match std::fs::remove_file(path) {
        Err(e) if errno_of(&e) != Errno::ENOENT => Err(log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to clean stamp file of timer"
        )),
        _ => Ok(()),
    }
}

fn timer_can_clean(m: &mut Manager, u: UnitIdx) -> Result<ExecCleanMask> {
    Ok(if m[u].timer().persistent {
        ExecCleanMask::STATE
    } else {
        ExecCleanMask::empty()
    })
}

fn timer_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    unit_test_trigger_loaded(m, u)?;
    unit_test_start_limit(m, u)
        .inspect_err(|_| timer_enter_dead(m, u, TimerResult::FailureStartLimitHit))?;
    Ok(true)
}

pub fn activation_details_timer_serialize(last_trigger: &DualTimestamp, f: &mut String) {
    let _ = serialize_dual_timestamp(f, "activation-details-timer-last-trigger", last_trigger);
}

pub fn activation_details_timer_deserialize(
    key: &str,
    value: &str,
    last_trigger: &mut DualTimestamp,
) -> Result {
    if key != "activation-details-timer-last-trigger" {
        return Err(Errno::EINVAL);
    }
    *last_trigger = deserialize_dual_timestamp(value)?;
    Ok(())
}

/// As `NAME=value`.
pub fn activation_details_timer_append_env(last_trigger: &DualTimestamp) -> Vec<String> {
    if !last_trigger.is_set() {
        return Vec::new();
    }
    vec![
        format!("TRIGGER_TIMER_REALTIME_USEC={}", last_trigger.realtime),
        format!("TRIGGER_TIMER_MONOTONIC_USEC={}", last_trigger.monotonic),
    ]
}

pub fn activation_details_timer_append_pair(last_trigger: &DualTimestamp) -> Vec<(String, String)> {
    if !last_trigger.is_set() {
        return Vec::new();
    }
    vec![
        (
            "trigger_timer_realtime_usec".to_owned(),
            last_trigger.realtime.to_string(),
        ),
        (
            "trigger_timer_monotonic_usec".to_owned(),
            last_trigger.monotonic.to_string(),
        ),
    ]
}

/// On CLOCK_MONOTONIC.
pub fn timer_next_elapse_monotonic(t: &Timer) -> Usec {
    usec_shift_clock(
        t.next_elapse_monotonic_or_boottime,
        t.monotonic_clock(),
        libc::CLOCK_MONOTONIC,
    )
}

/// The property of the base in microseconds, e.g. `OnBootUSec`.
pub fn timer_base_to_usec_string(b: TimerBase) -> String {
    match b.as_str().strip_suffix("Sec") {
        Some(s) => format!("{s}USec"),
        None => b.as_str().to_owned(),
    }
}

pub static TIMER_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Timer"),
    can_transient: true,
    can_fail: true,
    can_trigger: true,
    init: Some(timer_init),
    done: Some(timer_drop_event_sources),
    coldplug: Some(timer_coldplug),
    dump: Some(timer_dump),
    start: Some(timer_start),
    stop: Some(timer_stop),
    clean: Some(timer_clean),
    can_clean: Some(timer_can_clean),
    serialize: Some(timer_serialize),
    deserialize_item: Some(timer_deserialize_item),
    trigger_notify: Some(timer_trigger_notify),
    reset_failed: Some(timer_reset_failed),
    time_change: Some(timer_time_change),
    timezone_change: Some(timer_timezone_change),
    bus_set_property: Some(bus_timer_set_property),
    test_startable: Some(timer_test_startable),
    ..UnitVTable::base(
        &["Unit", "Timer", "Install"],
        || UnitKind::Timer(Box::default()),
        timer_load,
        |m, u| state_translation(m[u].timer().state),
        |m, u| m[u].timer().state.as_str(),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_are_named_after_the_unit_of_their_value() {
        assert_eq!(
            timer_base_to_usec_string(TimerBase::UnitInactive),
            "OnUnitInactiveUSec"
        );
        assert_eq!(timer_base_to_usec_string(TimerBase::Calendar), "OnCalendar");
    }

    #[test]
    fn details_survive_serialization() {
        let ts = DualTimestamp {
            realtime: 17,
            monotonic: 4,
        };
        let (mut f, mut back) = (String::new(), DualTimestamp::NULL);
        activation_details_timer_serialize(&ts, &mut f);
        let (key, value) = f.trim_end().split_once('=').expect("one assignment");
        assert_eq!(
            activation_details_timer_deserialize(key, value, &mut back),
            Ok(())
        );
        assert_eq!(back, ts);
        assert_eq!(
            activation_details_timer_deserialize("something", value, &mut back),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            activation_details_timer_append_env(&ts),
            [
                "TRIGGER_TIMER_REALTIME_USEC=17",
                "TRIGGER_TIMER_MONOTONIC_USEC=4"
            ]
        );
        assert!(activation_details_timer_append_env(&DualTimestamp::NULL).is_empty());
    }
}
