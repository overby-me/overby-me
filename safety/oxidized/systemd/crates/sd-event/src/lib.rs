//! The event loop, upstream's `sd-event`: one thread, sources with priorities,
//! one dispatch per iteration.
//!
//! The loop is part of the application state `M` that its handlers mutate, so
//! a handler is looked up in the loop first and then called with all of `M`.

pub mod pressure;

use std::collections::BTreeSet;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use sd_basic::time::{
    RateLimit, TripleTimestamp, USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_MSEC, USEC_PER_SEC, Usec,
    now, timespec_store, usec_add,
};
use sd_basic::{Errno, Result, log_debug};

pub const PRIORITY_IMPORTANT: i64 = -100;
pub const PRIORITY_NORMAL: i64 = 0;
pub const PRIORITY_IDLE: i64 = 100;

const DEFAULT_ACCURACY_USEC: Usec = 250 * USEC_PER_MSEC;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enabled {
    Off,
    On,
    /// Turned off right before the handler runs.
    OneShot,
}

/// What a handler is called for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fired {
    Io {
        fd: RawFd,
        revents: u32,
    },
    /// The time the source was set to.
    Time(Usec),
    Defer,
    Post,
    /// Before the loop polls, see [`EventLoop::set_prepare`].
    Prepare,
    RateLimitExpired,
}

/// An error turns the source off, as in upstream.
pub type Handler<M> = Rc<dyn Fn(&mut M, SourceId, Fired) -> Result<()>>;

/// Refers to one event source, and to nothing once that one is removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceId {
    index: u32,
    generation: u32,
}

impl SourceId {
    fn to_u64(self) -> u64 {
        u64::from(self.generation) << 32 | u64::from(self.index)
    }

    fn from_u64(v: u64) -> Self {
        Self {
            index: v as u32,
            generation: (v >> 32) as u32,
        }
    }
}

/// The state that contains the loop.
pub trait HasEventLoop: Sized {
    fn event_loop(&mut self) -> &mut EventLoop<Self>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clock {
    Realtime,
    Boottime,
    Monotonic,
    RealtimeAlarm,
    BoottimeAlarm,
}

impl Clock {
    const ALL: [Self; 5] = [
        Self::Realtime,
        Self::Boottime,
        Self::Monotonic,
        Self::RealtimeAlarm,
        Self::BoottimeAlarm,
    ];

    fn new(id: libc::clockid_t) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.id() == id)
            .ok_or(Errno::EOPNOTSUPP)
    }

    fn id(self) -> libc::clockid_t {
        match self {
            Self::Realtime => libc::CLOCK_REALTIME,
            Self::Boottime => libc::CLOCK_BOOTTIME,
            Self::Monotonic => libc::CLOCK_MONOTONIC,
            Self::RealtimeAlarm => libc::CLOCK_REALTIME_ALARM,
            Self::BoottimeAlarm => libc::CLOCK_BOOTTIME_ALARM,
        }
    }
}

struct ClockData {
    fd: OwnedFd,
    needs_rearm: bool,
    /// When the earliest source of this clock elapses.
    earliest: Usec,
    /// What the timer is set to.
    next: Usec,
}

enum Kind {
    Io {
        fd: RawFd,
        owned: Option<OwnedFd>,
        events: u32,
        revents: u32,
        registered: bool,
    },
    Time {
        clock: Clock,
        next: Usec,
        accuracy: Usec,
    },
    Defer,
    Post,
}

struct Source<M> {
    kind: Kind,
    enabled: Enabled,
    pending: bool,
    pending_iteration: u64,
    priority: i64,
    description: &'static str,
    handler: Handler<M>,
    prepare: Option<Handler<M>>,
    rate_limit: RateLimit,
    ratelimited: bool,
    ratelimit_expired: Option<Handler<M>>,
}

impl<M> Source<M> {
    fn is_offline(&self) -> bool {
        self.enabled == Enabled::Off || self.ratelimited
    }

    /// The clock, earliest and latest time this source has to be woken up for.
    fn deadline(&self) -> Option<(Clock, Usec, Usec)> {
        if self.enabled == Enabled::Off {
            return None;
        }
        if self.ratelimited {
            let end = self.rate_limit.end();
            return Some((Clock::Boottime, end, end));
        }
        match self.kind {
            Kind::Time {
                clock,
                next,
                accuracy,
            } if !self.pending => Some((clock, next, usec_add(next, accuracy))),
            _ => None,
        }
    }
}

struct Slot<M> {
    generation: u32,
    source: Option<Source<M>>,
}

pub struct EventLoop<M> {
    epoll: OwnedFd,
    slots: Vec<Slot<M>>,
    free: Vec<u32>,
    clocks: [Option<ClockData>; 5],
    /// Sources to dispatch, by priority and age.
    pending: BTreeSet<(i64, u64, u32)>,
    iteration: u64,
    timestamp: Option<TripleTimestamp>,
    perturb: Option<Usec>,
}

impl<M> EventLoop<M> {
    pub fn new() -> Result<Self> {
        // SAFETY: takes a number only.
        let epoll = Errno::result(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
        // SAFETY: the descriptor is new and owned by nobody else.
        let epoll = unsafe { OwnedFd::from_raw_fd(epoll) };
        Ok(Self {
            epoll,
            slots: Vec::new(),
            free: Vec::new(),
            clocks: [const { None }; 5],
            pending: BTreeSet::new(),
            iteration: 0,
            timestamp: None,
            perturb: None,
        })
    }

    fn get(&self, id: SourceId) -> Option<&Source<M>> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.generation == id.generation)?
            .source
            .as_ref()
    }

    fn get_mut(&mut self, id: SourceId) -> Option<&mut Source<M>> {
        self.slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)?
            .source
            .as_mut()
    }

    fn live(&mut self, id: SourceId) -> Result<&mut Source<M>> {
        self.get_mut(id).ok_or(Errno::ESTALE)
    }

    fn add(&mut self, kind: Kind, enabled: Enabled, handler: Handler<M>) -> Result<SourceId> {
        let index = self.free.pop().unwrap_or_else(|| {
            self.slots.push(Slot {
                generation: 0,
                source: None,
            });
            self.slots.len() as u32 - 1
        });
        let slot = &mut self.slots[index as usize];
        let id = SourceId {
            index,
            generation: slot.generation,
        };
        slot.source = Some(Source {
            kind,
            enabled: Enabled::Off,
            pending: false,
            pending_iteration: 0,
            priority: PRIORITY_NORMAL,
            description: "",
            handler,
            prepare: None,
            rate_limit: RateLimit::default(),
            ratelimited: false,
            ratelimit_expired: None,
        });
        if let Err(e) = self.set_enabled(id, enabled) {
            self.remove(id);
            return Err(e);
        }
        Ok(id)
    }

    /// Watches `fd`, which has to stay open until the source is removed.
    pub fn add_io(&mut self, fd: RawFd, events: u32, handler: Handler<M>) -> Result<SourceId> {
        self.add(
            Kind::Io {
                fd,
                owned: None,
                events,
                revents: 0,
                registered: false,
            },
            Enabled::On,
            handler,
        )
    }

    /// Watches `fd` and closes it together with the source.
    pub fn add_io_owned(
        &mut self,
        fd: OwnedFd,
        events: u32,
        handler: Handler<M>,
    ) -> Result<SourceId> {
        let raw = fd.as_raw_fd();
        self.add(
            Kind::Io {
                fd: raw,
                owned: Some(fd),
                events,
                revents: 0,
                registered: false,
            },
            Enabled::On,
            handler,
        )
    }

    /// Fires once at `usec`. An `accuracy` of 0 stands for the default of 250 ms.
    pub fn add_time(
        &mut self,
        clock: libc::clockid_t,
        usec: Usec,
        accuracy: Usec,
        handler: Handler<M>,
    ) -> Result<SourceId> {
        let clock = Clock::new(clock)?;
        self.setup_clock(clock)?;
        let accuracy = if accuracy == 0 {
            DEFAULT_ACCURACY_USEC
        } else {
            accuracy
        };
        self.add(
            Kind::Time {
                clock,
                next: usec,
                accuracy,
            },
            Enabled::OneShot,
            handler,
        )
    }

    pub fn add_time_relative(
        &mut self,
        clock: libc::clockid_t,
        usec: Usec,
        accuracy: Usec,
        handler: Handler<M>,
    ) -> Result<SourceId> {
        let base = self.now(clock);
        if usec != USEC_INFINITY && usec >= USEC_INFINITY - base {
            return Err(Errno::EOVERFLOW);
        }
        self.add_time(clock, usec_add(base, usec), accuracy, handler)
    }

    /// Fires once in the next iteration, and again when it is re-enabled.
    pub fn add_defer(&mut self, handler: Handler<M>) -> Result<SourceId> {
        self.add(Kind::Defer, Enabled::OneShot, handler)
    }

    /// Fires after every iteration that dispatched something else.
    pub fn add_post(&mut self, handler: Handler<M>) -> Result<SourceId> {
        self.add(Kind::Post, Enabled::On, handler)
    }

    /// Ignores a source that is gone already.
    pub fn remove(&mut self, id: SourceId) {
        if self.get(id).is_none() {
            return;
        }
        let _ = self.set_enabled(id, Enabled::Off);
        let slot = &mut self.slots[id.index as usize];
        slot.source = None;
        slot.generation = slot.generation.wrapping_add(1);
        self.free.push(id.index);
    }

    /// Upstream's `sd_event_source_disable_unref()`.
    pub fn drop_source(&mut self, id: &mut Option<SourceId>) {
        if let Some(id) = id.take() {
            self.remove(id);
        }
    }

    pub fn exists(&self, id: SourceId) -> bool {
        self.get(id).is_some()
    }

    pub fn set_description(&mut self, id: SourceId, description: &'static str) {
        if let Some(s) = self.get_mut(id) {
            s.description = description;
        }
    }

    pub fn description(&self, id: SourceId) -> &'static str {
        self.get(id).map_or("", |s| s.description)
    }

    pub fn set_priority(&mut self, id: SourceId, priority: i64) -> Result<()> {
        self.unqueue(id);
        self.live(id)?.priority = priority;
        self.queue(id);
        Ok(())
    }

    pub fn enabled(&self, id: SourceId) -> Enabled {
        self.get(id).map_or(Enabled::Off, |s| s.enabled)
    }

    pub fn set_enabled(&mut self, id: SourceId, enabled: Enabled) -> Result<()> {
        let old = self.live(id)?.enabled;
        if old == enabled {
            return Ok(());
        }
        self.unqueue(id);
        self.live(id)?.enabled = enabled;

        let s = self.live(id)?;
        // Upstream drops the pending state of a source that goes offline, except
        // for the kinds which nothing external would make pending again.
        if s.is_offline() && matches!(s.kind, Kind::Io { .. } | Kind::Time { .. }) {
            s.pending = false;
        }
        if old == Enabled::Off && matches!(s.kind, Kind::Defer) {
            self.mark_pending(id);
        }
        if let Err(e) = self.update_epoll(id) {
            self.live(id)?.enabled = old;
            return Err(e);
        }
        self.touch_clock(id);
        self.queue(id);
        Ok(())
    }

    /// Upstream's `sd_event_source_get_time()`.
    pub fn time(&self, id: SourceId) -> Result<Usec> {
        match self.get(id).ok_or(Errno::ESTALE)?.kind {
            Kind::Time { next, .. } => Ok(next),
            _ => Err(Errno::EDOM),
        }
    }

    /// Does not enable a source that has fired already.
    pub fn set_time(&mut self, id: SourceId, usec: Usec) -> Result<()> {
        self.unqueue(id);
        let s = self.live(id)?;
        let Kind::Time { next, .. } = &mut s.kind else {
            return Err(Errno::EDOM);
        };
        *next = usec;
        s.pending = false;
        self.touch_clock(id);
        self.queue(id);
        Ok(())
    }

    pub fn set_time_relative(&mut self, id: SourceId, usec: Usec) -> Result<()> {
        let Kind::Time { clock, .. } = self.live(id)?.kind else {
            return Err(Errno::EDOM);
        };
        let base = self.now(clock.id());
        if usec != USEC_INFINITY && usec >= USEC_INFINITY - base {
            return Err(Errno::EOVERFLOW);
        }
        self.set_time(id, usec_add(base, usec))
    }

    pub fn set_time_accuracy(&mut self, id: SourceId, usec: Usec) -> Result<()> {
        let Kind::Time { accuracy, .. } = &mut self.live(id)?.kind else {
            return Err(Errno::EDOM);
        };
        *accuracy = if usec == 0 {
            DEFAULT_ACCURACY_USEC
        } else {
            usec
        };
        self.touch_clock(id);
        Ok(())
    }

    pub fn io_fd(&self, id: SourceId) -> Option<RawFd> {
        match self.get(id)?.kind {
            Kind::Io { fd, .. } => Some(fd),
            _ => None,
        }
    }

    /// Hands back a descriptor given to [`Self::add_io_owned`], removing the source.
    pub fn take_io_fd(&mut self, id: SourceId) -> Option<OwnedFd> {
        let _ = self.set_enabled(id, Enabled::Off);
        let fd = match &mut self.get_mut(id)?.kind {
            Kind::Io { owned, .. } => owned.take(),
            _ => None,
        };
        self.remove(id);
        fd
    }

    pub fn set_io_events(&mut self, id: SourceId, new: u32) -> Result<()> {
        let s = self.live(id)?;
        let Kind::Io { events, .. } = &mut s.kind else {
            return Err(Errno::EDOM);
        };
        if *events == new && new & libc::EPOLLET as u32 == 0 {
            return Ok(());
        }
        *events = new;
        s.pending = false;
        let (priority, iteration) = (s.priority, s.pending_iteration);
        self.pending.remove(&(priority, iteration, id.index));
        self.update_epoll(id)
    }

    /// Calls `handler` in every iteration before polling, e.g. to adjust the
    /// events of the source to what it currently waits for.
    pub fn set_prepare(&mut self, id: SourceId, handler: Option<Handler<M>>) -> Result<()> {
        self.live(id)?.prepare = handler;
        Ok(())
    }

    /// Takes the source offline for the rest of `interval` once it was
    /// dispatched more than `burst` times.
    /// A limit that is in force already ends.
    pub fn set_ratelimit(&mut self, id: SourceId, interval: Usec, burst: u32) -> Result<()> {
        self.setup_clock(Clock::Boottime)?;
        let _ = self.leave_ratelimit(id);
        self.live(id)?.rate_limit = RateLimit::new(interval, burst);
        Ok(())
    }

    pub fn set_ratelimit_expired(&mut self, id: SourceId, handler: Handler<M>) -> Result<()> {
        self.live(id)?.ratelimit_expired = Some(handler);
        Ok(())
    }

    pub fn is_ratelimited(&self, id: SourceId) -> bool {
        self.get(id).is_some_and(|s| s.ratelimited)
    }

    /// Counts how often the loop was run, `sd_event_get_iteration()`.
    pub fn iteration(&self) -> u64 {
        self.iteration
    }

    /// When the current iteration woke up, or the time if it has not yet.
    pub fn now(&self, clock: libc::clockid_t) -> Usec {
        self.timestamp
            .map_or_else(|| now(clock), |t| t.by_clock(clock))
    }

    fn unqueue(&mut self, id: SourceId) {
        if let Some(s) = self.get(id) {
            let key = (s.priority, s.pending_iteration, id.index);
            self.pending.remove(&key);
        }
    }

    fn queue(&mut self, id: SourceId) {
        if let Some(s) = self.get(id)
            && s.pending
            && !s.is_offline()
        {
            let key = (s.priority, s.pending_iteration, id.index);
            self.pending.insert(key);
        }
    }

    fn mark_pending(&mut self, id: SourceId) {
        self.unqueue(id);
        let iteration = self.iteration;
        if let Some(s) = self.get_mut(id)
            && !s.pending
        {
            s.pending = true;
            s.pending_iteration = iteration;
        }
        self.queue(id);
    }

    fn update_epoll(&mut self, id: SourceId) -> Result<()> {
        let epoll = self.epoll.as_raw_fd();
        let Some(s) = self.get_mut(id) else {
            return Ok(());
        };
        let offline = s.is_offline();
        let Kind::Io {
            fd,
            events,
            registered,
            ..
        } = &mut s.kind
        else {
            return Ok(());
        };
        let mut ev = libc::epoll_event {
            events: *events,
            u64: id.to_u64(),
        };
        let op = match (offline, *registered) {
            (true, false) => return Ok(()),
            (true, true) => libc::EPOLL_CTL_DEL,
            (false, true) => libc::EPOLL_CTL_MOD,
            (false, false) => libc::EPOLL_CTL_ADD,
        };
        // SAFETY: `ev` is valid for the duration of the call.
        let r = Errno::result(unsafe { libc::epoll_ctl(epoll, op, *fd, &raw mut ev) });
        *registered = !offline && r.is_ok();
        // The kernel forgot about a descriptor that was closed in the meantime.
        if op == libc::EPOLL_CTL_DEL {
            Ok(())
        } else {
            r.map(drop)
        }
    }

    fn setup_clock(&mut self, clock: Clock) -> Result<()> {
        if self.clocks[clock as usize].is_some() {
            return Ok(());
        }
        let flags = libc::TFD_NONBLOCK | libc::TFD_CLOEXEC;
        // SAFETY: takes numbers only.
        let fd = Errno::result(unsafe { libc::timerfd_create(clock.id(), flags) })?;
        // SAFETY: the descriptor is new and owned by nobody else.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: u64::MAX - clock as u64,
        };
        // SAFETY: `ev` is valid for the duration of the call.
        Errno::result(unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                fd.as_raw_fd(),
                &raw mut ev,
            )
        })?;
        self.clocks[clock as usize] = Some(ClockData {
            fd,
            needs_rearm: true,
            earliest: USEC_INFINITY,
            next: USEC_INFINITY,
        });
        Ok(())
    }

    /// A source of this clock changed, so its timer may be set wrongly.
    fn touch_clock(&mut self, id: SourceId) {
        let Some(s) = self.get(id) else { return };
        let own = match s.kind {
            Kind::Time { clock, .. } => Some(clock),
            _ => None,
        };
        let limited = s.rate_limit.configured().then_some(Clock::Boottime);
        for clock in own.into_iter().chain(limited) {
            if let Some(d) = &mut self.clocks[clock as usize] {
                d.needs_rearm = true;
            }
        }
    }

    fn perturb(&mut self) -> Usec {
        *self.perturb.get_or_insert_with(|| {
            let Ok(id) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
                return 0;
            };
            let hex: String = id.chars().filter(char::is_ascii_hexdigit).collect();
            let word = |r| {
                hex.get(r)
                    .and_then(|h| u64::from_str_radix(h, 16).ok())
                    .unwrap_or(0)
                    .swap_bytes()
            };
            (word(0..16) ^ word(16..32)) % USEC_PER_MINUTE
        })
    }

    /// Picks a time between `a` and `b` at which the whole system tends to wake
    /// up: the same offset, taken from the boot ID, in every minute if that
    /// fits, else in every ten seconds, second or quarter of a second.
    fn sleep_between(&mut self, a: Usec, b: Usec) -> Usec {
        if a == 0 || a == USEC_INFINITY || b <= a + 1 {
            return a;
        }
        let perturb = self.perturb();
        for step in [
            USEC_PER_MINUTE,
            10 * USEC_PER_SEC,
            USEC_PER_SEC,
            250 * USEC_PER_MSEC,
        ] {
            let mut c = (b / step) * step + perturb % step;
            if c >= b {
                if c < step {
                    return b;
                }
                c -= step;
            }
            if c >= a {
                return c;
            }
        }
        b
    }

    fn arm_timers(&mut self) -> Result<()> {
        if !self.clocks.iter().flatten().any(|d| d.needs_rearm) {
            return Ok(());
        }
        let mut earliest = [USEC_INFINITY; 5];
        let mut latest = [USEC_INFINITY; 5];
        for (clock, a, b) in self
            .slots
            .iter()
            .filter_map(|s| s.source.as_ref()?.deadline())
        {
            earliest[clock as usize] = earliest[clock as usize].min(a);
            latest[clock as usize] = latest[clock as usize].min(b);
        }
        for i in 0..5 {
            if !self.clocks[i].as_ref().is_some_and(|d| d.needs_rearm) {
                continue;
            }
            let t = self.sleep_between(earliest[i], latest[i]);
            let Some(d) = &mut self.clocks[i] else {
                continue;
            };
            d.needs_rearm = false;
            d.earliest = earliest[i];
            if d.next == t {
                continue;
            }
            let zero = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let mut value = if t == USEC_INFINITY {
                zero
            } else {
                timespec_store(t)
            };
            if t == 0 {
                // All zero would disarm the timer.
                value.tv_nsec = 1;
            }
            let its = libc::itimerspec {
                it_interval: zero,
                it_value: value,
            };
            // SAFETY: `its` is valid for the duration of the call.
            Errno::result(unsafe {
                libc::timerfd_settime(
                    d.fd.as_raw_fd(),
                    libc::TFD_TIMER_ABSTIME,
                    &raw const its,
                    std::ptr::null_mut(),
                )
            })?;
            d.next = t;
        }
        Ok(())
    }

    /// Waits for something to happen and marks the sources it happened to.
    /// Returns those that leave the rate limited state.
    fn wait(&mut self, timeout: Usec) -> Result<Vec<SourceId>> {
        self.arm_timers()?;
        let timeout = if self.pending.is_empty() { timeout } else { 0 };
        let ts = timespec_store(timeout);
        let ts = if timeout == USEC_INFINITY {
            std::ptr::null()
        } else {
            &raw const ts
        };

        let mut events =
            vec![libc::epoll_event { events: 0, u64: 0 }; self.slots.len().clamp(16, 1024)];
        // SAFETY: the kernel writes at most `events.len()` entries.
        let r = unsafe {
            libc::syscall(
                libc::SYS_epoll_pwait2,
                self.epoll.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                ts,
                std::ptr::null::<libc::sigset_t>(),
                0usize,
            )
        };
        self.timestamp = Some(TripleTimestamp::now());
        let n = match Errno::result(r) {
            Ok(n) => n as usize,
            Err(Errno::EINTR) => 0,
            Err(e) => return Err(e),
        };

        for ev in &events[..n] {
            let data = ev.u64;
            if data > u64::MAX - 5 {
                let clock = (u64::MAX - data) as usize;
                if let Some(d) = &mut self.clocks[clock] {
                    let mut buf = [0u8; 8];
                    // SAFETY: reads into a buffer of the length given.
                    unsafe { libc::read(d.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                    d.next = USEC_INFINITY;
                    d.needs_rearm = true;
                }
                continue;
            }
            let id = SourceId::from_u64(data);
            if let Some(s) = self.get_mut(id) {
                let was_pending = s.pending;
                if let Kind::Io { revents, .. } = &mut s.kind {
                    *revents = if was_pending {
                        *revents | ev.events
                    } else {
                        ev.events
                    };
                }
                self.mark_pending(id);
            }
        }

        let mut leaving = Vec::new();
        for clock in Clock::ALL {
            let now = self.now(clock.id());
            match &mut self.clocks[clock as usize] {
                Some(d) if d.earliest <= now => d.needs_rearm = true,
                _ => continue,
            }
            let mut elapsed: Vec<_> = (0u32..)
                .zip(&self.slots)
                .filter_map(|(index, slot)| {
                    let s = slot.source.as_ref()?;
                    let (c, at, _) = s.deadline()?;
                    (c == clock && at <= now).then_some((
                        at,
                        s.ratelimited,
                        SourceId {
                            index,
                            generation: slot.generation,
                        },
                    ))
                })
                .collect();
            elapsed.sort_by_key(|(at, ..)| *at);
            for (_, ratelimited, id) in elapsed {
                if ratelimited {
                    leaving.push(id)
                } else {
                    self.mark_pending(id)
                }
            }
        }
        Ok(leaving)
    }

    fn leave_ratelimit(&mut self, id: SourceId) -> Option<Handler<M>> {
        let s = self.get_mut(id).filter(|s| s.ratelimited)?;
        s.ratelimited = false;
        s.rate_limit.reset();
        let expired = s.ratelimit_expired.clone();
        let _ = self.update_epoll(id);
        self.touch_clock(id);
        self.queue(id);
        self.log_ratelimit(id, "left");
        expired
    }

    fn log_ratelimit(&self, id: SourceId, what: &str) {
        let description = Some(self.description(id))
            .filter(|d| !d.is_empty())
            .unwrap_or("n/a");
        log_debug!(
            "Event source {} ({description}) {what} rate limit state.",
            id.index
        );
    }

    /// Picks the next source to dispatch and updates its state.
    fn take_pending(&mut self) -> Next<M> {
        let Some((_, _, index)) = self.pending.pop_first() else {
            return Next::Nothing;
        };
        let id = SourceId {
            index,
            generation: self.slots[index as usize].generation,
        };
        let Some(s) = self.get_mut(id) else {
            return Next::Nothing;
        };

        if !s.rate_limit.below() {
            s.ratelimited = true;
            if matches!(s.kind, Kind::Io { .. } | Kind::Time { .. }) {
                s.pending = false;
            }
            let _ = self.update_epoll(id);
            self.touch_clock(id);
            self.log_ratelimit(id, "entered");
            return Next::Limited;
        }

        s.pending = false;
        let fired = match s.kind {
            Kind::Io { fd, revents, .. } => Fired::Io { fd, revents },
            Kind::Time { next, .. } => Fired::Time(next),
            Kind::Defer => Fired::Defer,
            Kind::Post => Fired::Post,
        };
        let (handler, one_shot, is_defer) = (
            s.handler.clone(),
            s.enabled == Enabled::OneShot,
            matches!(s.kind, Kind::Defer),
        );
        self.touch_clock(id);
        if one_shot {
            let _ = self.set_enabled(id, Enabled::Off);
        } else if is_defer {
            // An enabled defer source fires in every iteration.
            self.mark_pending(id);
        }
        if fired != Fired::Post {
            self.mark_post_sources();
        }
        Next::Dispatch(id, handler, fired)
    }

    fn mark_post_sources(&mut self) {
        let post: Vec<_> = (0u32..)
            .zip(&self.slots)
            .filter(|(_, slot)| {
                slot.source
                    .as_ref()
                    .is_some_and(|s| matches!(s.kind, Kind::Post))
            })
            .map(|(index, slot)| SourceId {
                index,
                generation: slot.generation,
            })
            .collect();
        for id in post {
            self.mark_pending(id);
        }
    }

    fn prepare_handlers(&self) -> Vec<(SourceId, Handler<M>)> {
        (0u32..)
            .zip(&self.slots)
            .filter_map(|(index, slot)| {
                let s = slot.source.as_ref().filter(|s| !s.is_offline())?;
                Some((
                    SourceId {
                        index,
                        generation: slot.generation,
                    },
                    s.prepare.clone()?,
                ))
            })
            .collect()
    }
}

enum Next<M> {
    Nothing,
    /// It has fired too often and does not count anymore for now.
    Limited,
    Dispatch(SourceId, Handler<M>, Fired),
}

fn call<M: HasEventLoop>(m: &mut M, id: SourceId, handler: &Handler<M>, fired: Fired) {
    if handler(m, id, fired).is_err() && m.event_loop().exists(id) {
        let _ = m.event_loop().set_enabled(id, Enabled::Off);
    }
}

/// Runs one iteration: waits up to `timeout` and dispatches the most important
/// source. Returns whether anything happened, which includes that a source gets
/// into or out of the rate limited state.
pub fn run<M: HasEventLoop>(m: &mut M, timeout: Usec) -> Result<bool> {
    let e = m.event_loop();
    e.iteration += 1;
    for (id, handler) in e.prepare_handlers() {
        if m.event_loop().exists(id) {
            call(m, id, &handler, Fired::Prepare);
        }
    }

    let mut expired = false;
    for id in m.event_loop().wait(timeout)? {
        if let Some(handler) = m.event_loop().leave_ratelimit(id) {
            call(m, id, &handler, Fired::RateLimitExpired);
            expired = true;
        }
    }
    // What the callback has enabled must not overtake the source itself, which we have to poll again first.
    if expired {
        return Ok(true);
    }

    match m.event_loop().take_pending() {
        Next::Nothing => return Ok(false),
        Next::Limited => {}
        Next::Dispatch(id, handler, fired) => {
            call(m, id, &handler, fired);
            // The handler may have added or enabled some.
            if fired != Fired::Post {
                m.event_loop().mark_post_sources();
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
