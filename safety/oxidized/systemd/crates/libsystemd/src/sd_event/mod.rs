//! `sd-event.h`, a port of `src/libsystemd/sd-event/sd-event.c`.
//!
//! The loop of the crate `sd-event` owns its sources and gives its handlers the state of the program. C has another model: sources are
//! reference counted, callbacks get a pointer of the caller, and may change or free every source and the loop itself, even while they are
//! called for it. So this is C's code with C's pointers, and there never is a Rust reference to a source or a loop while a callback runs.
//!
//! Upstream's "fibers" are not part of the interface.

#![allow(
    unsafe_op_in_unsafe_fn,
    reason = "every line works with pointers to sources and loops. They are valid because the caller has a reference, or \
              because the loop has one"
)]
#![allow(
    clippy::panic_in_result_fn,
    reason = "assertions are those of C, about its own data structures and not about what is returned as an error"
)]

mod add;
mod inotify;
mod prioq;
mod properties;
mod run;
mod source;

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_int, c_void};
use std::ptr;

use sd_basic::env_util::secure_getenv;
use sd_basic::sd_daemon;
use sd_basic::time::{RateLimit, TripleTimestamp, USEC_INFINITY, Usec, now, usec_add};
use sd_basic::{Errno, Result, log_debug};

pub use add::*;
use inotify::{InodeData, InotifyData};
use prioq::Prioq;
pub use properties::*;
pub use run::*;
use source::{SignalData, source_disconnect};

use crate::ffi::{IntoC, assert_return, neg, put};
use crate::origin_id::origin_id_query;

pub const SD_EVENT_OFF: c_int = 0;
pub const SD_EVENT_ON: c_int = 1;
pub const SD_EVENT_ONESHOT: c_int = -1;

pub const SD_EVENT_INITIAL: c_int = 0;
pub const SD_EVENT_ARMED: c_int = 1;
pub const SD_EVENT_PENDING: c_int = 2;
pub const SD_EVENT_RUNNING: c_int = 3;
pub const SD_EVENT_EXITING: c_int = 4;
pub const SD_EVENT_FINISHED: c_int = 5;
pub const SD_EVENT_PREPARING: c_int = 6;

pub const SD_EVENT_PRIORITY_NORMAL: i64 = 0;

/// Stands for the default loop of the calling thread.
pub const SD_EVENT_DEFAULT: *mut sd_event = ptr::without_provenance_mut(1);

pub const SD_EVENT_SIGNAL_PROCMASK: c_int = 1 << 30;

pub type sd_event_handler_t =
    Option<unsafe extern "C" fn(s: *mut sd_event_source, userdata: *mut c_void) -> c_int>;
pub type sd_event_io_handler_t = Option<
    unsafe extern "C" fn(
        s: *mut sd_event_source,
        fd: c_int,
        revents: u32,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_event_time_handler_t = Option<
    unsafe extern "C" fn(s: *mut sd_event_source, usec: u64, userdata: *mut c_void) -> c_int,
>;
pub type sd_event_signal_handler_t = Option<
    unsafe extern "C" fn(
        s: *mut sd_event_source,
        si: *const libc::signalfd_siginfo,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_event_child_handler_t = Option<
    unsafe extern "C" fn(
        s: *mut sd_event_source,
        si: *const libc::siginfo_t,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_event_inotify_handler_t = Option<
    unsafe extern "C" fn(
        s: *mut sd_event_source,
        event: *const libc::inotify_event,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_event_destroy_t = Option<unsafe extern "C" fn(userdata: *mut c_void)>;

/// `_NSIG`
const NSIG: usize = 65;

/// Each object that epoll knows starts with this, to tell which one an event is for.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
enum Wakeup {
    EventSource,
    ClockData,
    SignalData,
    InotifyData,
}

/// What epoll has for the watchdog in place of a pointer, `SOURCE_WATCHDOG`.
const WAKEUP_WATCHDOG: u64 = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Type {
    Io,
    Realtime,
    Boottime,
    Monotonic,
    RealtimeAlarm,
    BoottimeAlarm,
    Signal,
    Child,
    Defer,
    Post,
    Exit,
    Inotify,
    MemoryPressure,
    CpuPressure,
    IoPressure,
}

impl Type {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Io => "io",
            Self::Realtime => "realtime",
            Self::Boottime => "boottime",
            Self::Monotonic => "monotonic",
            Self::RealtimeAlarm => "realtime-alarm",
            Self::BoottimeAlarm => "boottime-alarm",
            Self::Signal => "signal",
            Self::Child => "child",
            Self::Defer => "defer",
            Self::Post => "post",
            Self::Exit => "exit",
            Self::Inotify => "inotify",
            Self::MemoryPressure => "memory-pressure",
            Self::CpuPressure => "cpu-pressure",
            Self::IoPressure => "io-pressure",
        }
    }

    const fn from_clock(clock: libc::clockid_t) -> Option<Self> {
        Some(match clock {
            libc::CLOCK_REALTIME => Self::Realtime,
            libc::CLOCK_BOOTTIME => Self::Boottime,
            libc::CLOCK_MONOTONIC => Self::Monotonic,
            libc::CLOCK_REALTIME_ALARM => Self::RealtimeAlarm,
            libc::CLOCK_BOOTTIME_ALARM => Self::BoottimeAlarm,
            _ => return None,
        })
    }

    /// -1 unless this is a timer.
    const fn clock(self) -> libc::clockid_t {
        match self {
            Self::Realtime => libc::CLOCK_REALTIME,
            Self::Boottime => libc::CLOCK_BOOTTIME,
            Self::Monotonic => libc::CLOCK_MONOTONIC,
            Self::RealtimeAlarm => libc::CLOCK_REALTIME_ALARM,
            Self::BoottimeAlarm => libc::CLOCK_BOOTTIME_ALARM,
            _ => -1,
        }
    }

    const fn is_time(self) -> bool {
        self.clock() >= 0
    }

    const fn is_pressure(self) -> bool {
        matches!(
            self,
            Self::MemoryPressure | Self::CpuPressure | Self::IoPressure
        )
    }

    const fn can_rate_limit(self) -> bool {
        !matches!(self, Self::Child | Self::Post | Self::Exit)
    }
}

/// `LIST_FIELDS()`: what makes an object part of a list. The first object is in a variable of whoever has the list.
struct Links<T> {
    next: *mut T,
    prev: *mut T,
}

impl<T> Links<T> {
    const NONE: Self = Self {
        next: ptr::null_mut(),
        prev: ptr::null_mut(),
    };
}

/// `head` is a pointer to the variable with the first object.
macro_rules! list_prepend {
    ($links:ident, $head:expr, $item:expr) => {{
        let (head, item) = ($head, $item);
        (*item).$links.next = *head;
        (*item).$links.prev = std::ptr::null_mut();
        if !(*head).is_null() {
            (**head).$links.prev = item;
        }
        *head = item;
    }};
}
use list_prepend;

macro_rules! list_remove {
    ($links:ident, $head:expr, $item:expr) => {{
        let (head, item) = ($head, $item);
        let (next, prev) = ((*item).$links.next, (*item).$links.prev);
        if !next.is_null() {
            (*next).$links.prev = prev;
        }
        if prev.is_null() {
            assert!(*head == item, "an object is in another list");
            *head = next;
        } else {
            (*prev).$links.next = next;
        }
        (*item).$links = $crate::sd_event::Links::NONE;
    }};
}
use list_remove;

#[derive(Clone, Copy)]
struct Io {
    callback: sd_event_io_handler_t,
    fd: c_int,
    events: u32,
    revents: u32,
    registered: bool,
    owned: bool,
}

#[derive(Clone, Copy)]
struct Time {
    callback: sd_event_time_handler_t,
    next: Usec,
    accuracy: Usec,
}

#[derive(Clone, Copy)]
struct Signal {
    callback: sd_event_signal_handler_t,
    siginfo: libc::signalfd_siginfo,
    sig: c_int,
    unblock: bool,
}

#[derive(Clone, Copy)]
struct Child {
    callback: sd_event_child_handler_t,
    siginfo: libc::siginfo_t,
    pid: libc::pid_t,
    options: c_int,
    pidfd: c_int,
    /// Whether epoll has the pidfd.
    registered: bool,
    /// Close it with the source.
    pidfd_owned: bool,
    /// Kill the process and wait for it with the source.
    process_owned: bool,
    exited: bool,
    waited: bool,
}

#[derive(Clone, Copy)]
struct Inotify {
    callback: sd_event_inotify_handler_t,
    mask: u32,
    inode_data: *mut InodeData,
}

#[derive(Clone, Copy)]
struct Pressure {
    callback: sd_event_handler_t,
    fd: c_int,
    registered: bool,
    /// The parameters may not be changed.
    locked: bool,
    in_write_list: bool,
    events: u32,
    revents: u32,
}

/// The field for the type of the source is the one that is set.
union Data {
    io: Io,
    time: Time,
    signal: Signal,
    child: Child,
    /// Of defer, post and exit sources.
    handler: sd_event_handler_t,
    inotify: Inotify,
    pressure: Pressure,
}

#[repr(C)]
pub struct sd_event_source {
    wakeup: Wakeup,
    n_ref: u32,
    /// NULL once the source is disconnected from its loop. That happens before it is freed if it is in use.
    event: *mut sd_event,
    userdata: *mut c_void,
    prepare: sd_event_handler_t,
    description: Option<CString>,
    type_: Type,
    enabled: c_int,
    pending: bool,
    dispatching: bool,
    /// The loop has the reference, instead of the source having one to the loop.
    floating: bool,
    exit_on_failure: bool,
    ratelimited: bool,
    priority: i64,
    pending_index: u32,
    prepare_index: u32,
    exit_index: u32,
    /// In the queues of a clock: of its own for a timer, and of `CLOCK_BOOTTIME` for whatever is rate limited.
    earliest_index: u32,
    latest_index: u32,
    pending_iteration: u64,
    prepare_iteration: u64,
    destroy_callback: sd_event_destroy_t,
    ratelimit_expire_callback: sd_event_handler_t,
    rate_limit: RateLimit,
    sources: Links<sd_event_source>,
    by_inode_data: Links<sd_event_source>,
    write_list: Links<sd_event_source>,
    /// What has to be written before pressure is reported.
    write_buffer: Vec<u8>,
    data: Data,
}

impl sd_event_source {
    fn is_offline(&self) -> bool {
        self.enabled == SD_EVENT_OFF || self.ratelimited
    }

    /// Whether a process can be watched with epoll. That only tells when it exits.
    unsafe fn watches_pidfd(&self) -> bool {
        self.type_ == Type::Child && self.data.child.options & !libc::WNOWAIT == libc::WEXITED
    }

    fn describe(&self) -> std::borrow::Cow<'_, str> {
        let description = self.description.as_ref();
        description.map_or("n/a".into(), |d| d.to_string_lossy())
    }

    /// When a timer elapses, or a rate limit ends.
    unsafe fn next_time(&self) -> Usec {
        if self.ratelimited {
            usec_add(self.rate_limit.begin, self.rate_limit.interval)
        } else if self.type_.is_time() {
            self.data.time.next
        } else {
            USEC_INFINITY
        }
    }

    /// When it has to be dispatched at the latest. A rate limit is not less accurate than it has to be.
    unsafe fn latest_time(&self) -> Usec {
        if !self.ratelimited && self.type_.is_time() {
            usec_add(self.data.time.next, self.data.time.accuracy)
        } else {
            self.next_time()
        }
    }
}

#[repr(C)]
struct ClockData {
    wakeup: Wakeup,
    fd: c_int,
    /// By the time at which a source may be dispatched, and by that at which it must have been. We are free to wake up at any time between
    /// the first ones of the two.
    earliest: Prioq,
    latest: Prioq,
    next: Usec,
    needs_rearm: bool,
}

impl ClockData {
    fn new() -> Self {
        Self {
            wakeup: Wakeup::ClockData,
            fd: -libc::EBADF,
            earliest: Prioq::new(compare_earliest),
            latest: Prioq::new(compare_latest),
            next: USEC_INFINITY,
            needs_rearm: false,
        }
    }
}

pub struct sd_event {
    n_ref: u32,
    epoll_fd: c_int,
    watchdog_fd: c_int,
    pending: Prioq,
    prepare: Prioq,
    exit: Prioq,
    realtime: ClockData,
    boottime: ClockData,
    monotonic: ClockData,
    realtime_alarm: ClockData,
    boottime_alarm: ClockData,
    perturb: Usec,
    signal_sources: [*mut sd_event_source; NSIG],
    /// One signalfd and one inotify descriptor for each priority, so that only one event has to be read at a time.
    signal_data: HashMap<i64, *mut SignalData>,
    inotify_data: HashMap<i64, *mut InotifyData>,
    child_sources: HashMap<libc::pid_t, *mut sd_event_source>,
    n_online_child_sources: u32,
    post_sources: HashSet<*mut sd_event_source>,
    /// Those that still have their descriptor open.
    inode_data_to_close_list: *mut InodeData,
    /// Those with events that were read, but not handled yet.
    buffered_inotify_data_list: *mut InotifyData,
    pressure_write_list: *mut sd_event_source,
    origin_id: u64,
    iteration: u64,
    timestamp: TripleTimestamp,
    state: c_int,
    exit_requested: bool,
    need_process_child: bool,
    watchdog: bool,
    profile_delays: bool,
    exit_on_idle: bool,
    ratelimit_expired: bool,
    exit_code: c_int,
    tid: libc::pid_t,
    /// The variable of the thread whose default loop this is.
    default_event_ptr: *const Cell<*mut sd_event>,
    watchdog_last: Usec,
    watchdog_period: Usec,
    n_sources: usize,
    event_queue: Vec<libc::epoll_event>,
    sources: *mut sd_event_source,
    sigint_event_source: *mut sd_event_source,
    sigterm_event_source: *mut sd_event_source,
    last_run_usec: Usec,
    last_log_usec: Usec,
    delays: [u32; 64],
}

thread_local! {
    static DEFAULT_EVENT: Cell<*mut sd_event> = const { Cell::new(ptr::null_mut()) };
}

/// As in C it is a failed assertion if a source has no loop any more: a program may not use it then.
unsafe fn event_origin_changed(e: *mut sd_event) -> bool {
    assert!(!e.is_null(), "an event source without its event loop");
    (*e).origin_id != origin_id_query()
}

fn event_resolve(e: *mut sd_event) -> *mut sd_event {
    if e == SD_EVENT_DEFAULT {
        DEFAULT_EVENT.get()
    } else {
        e
    }
}

/// How functions of a loop begin: `SD_EVENT_DEFAULT` becomes the loop that it stands for.
macro_rules! resolve {
    ($e:expr) => {{
        assert_return!(!$e.is_null(), neg(Errno::EINVAL));
        let e = $crate::sd_event::event_resolve($e);
        assert_return!(!e.is_null(), neg(Errno::ENOPKG));
        e
    }};
}
use resolve;

macro_rules! assert_not_finished {
    ($e:expr) => {
        assert_return!(
            (*$e).state != $crate::sd_event::SD_EVENT_FINISHED,
            neg(Errno::ESTALE)
        )
    };
}
use assert_not_finished;

macro_rules! assert_origin {
    ($e:expr) => {
        assert_return!(
            !$crate::sd_event::event_origin_changed($e),
            neg(Errno::ECHILD)
        )
    };
}
use assert_origin;

/// -EBADF for the variable that had the descriptor.
fn safe_close(fd: c_int) -> c_int {
    if fd >= 0 {
        // SAFETY: the descriptor belongs to the loop or to a source, and the caller forgets it.
        unsafe { libc::close(fd) };
    }
    -libc::EBADF
}

/// `PROTECT_EVENT()`: keeps the loop until the end of a function that calls callbacks.
struct Protect(*mut sd_event);

impl Protect {
    unsafe fn new(e: *mut sd_event) -> Self {
        Self(sd_event_ref(e))
    }
}

impl Drop for Protect {
    fn drop(&mut self) {
        // SAFETY: this is the reference that new() took.
        unsafe { sd_event_unref(self.0) };
    }
}

unsafe fn compare_pending(a: *const sd_event_source, b: *const sd_event_source) -> Ordering {
    let key = |s: *const sd_event_source| {
        (
            (*s).enabled == SD_EVENT_OFF,
            (*s).ratelimited,
            (*s).priority,
            (*s).pending_iteration,
        )
    };
    key(a).cmp(&key(b))
}

/// The ones that were prepared last are at the end, so that we can stop at the first one that already was in this iteration.
unsafe fn compare_prepare(a: *const sd_event_source, b: *const sd_event_source) -> Ordering {
    let key = |s: *const sd_event_source| {
        (
            (*s).enabled == SD_EVENT_OFF,
            (*s).ratelimited,
            (*s).prepare_iteration,
            (*s).priority,
        )
    };
    key(a).cmp(&key(b))
}

unsafe fn compare_exit(a: *const sd_event_source, b: *const sd_event_source) -> Ordering {
    let key = |s: *const sd_event_source| ((*s).enabled == SD_EVENT_OFF, (*s).priority);
    key(a).cmp(&key(b))
}

/// Sources that are pending already do not have to wake us up, unless it is their rate limit that ends.
unsafe fn no_timer_candidate(s: *const sd_event_source) -> (bool, bool) {
    (
        (*s).enabled == SD_EVENT_OFF,
        (*s).pending && !(*s).ratelimited,
    )
}

unsafe fn compare_earliest(a: *const sd_event_source, b: *const sd_event_source) -> Ordering {
    let key = |s: *const sd_event_source| (no_timer_candidate(s), (*s).next_time());
    key(a).cmp(&key(b))
}

unsafe fn compare_latest(a: *const sd_event_source, b: *const sd_event_source) -> Ordering {
    let key = |s: *const sd_event_source| (no_timer_candidate(s), (*s).latest_time());
    key(a).cmp(&key(b))
}

unsafe fn clock_data(e: *mut sd_event, type_: Type) -> *mut ClockData {
    match type_ {
        Type::Realtime => &raw mut (*e).realtime,
        Type::Boottime => &raw mut (*e).boottime,
        Type::Monotonic => &raw mut (*e).monotonic,
        Type::RealtimeAlarm => &raw mut (*e).realtime_alarm,
        Type::BoottimeAlarm => &raw mut (*e).boottime_alarm,
        _ => ptr::null_mut(),
    }
}

fn event_new() -> Result<sd_event> {
    // SAFETY: takes no pointers.
    let epoll_fd = Errno::result(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
    let profile_delays = secure_getenv("SD_EVENT_PROFILE_DELAYS").is_some();
    if profile_delays {
        log_debug!(
            "Event loop profiling enabled. Logarithmic histogram of event loop iterations in the range 2^0 … 2^63 us will be logged \
             every 5s."
        );
    }
    Ok(sd_event {
        n_ref: 1,
        epoll_fd: source::move_above_stdio(epoll_fd),
        watchdog_fd: -libc::EBADF,
        pending: Prioq::new(compare_pending),
        prepare: Prioq::new(compare_prepare),
        exit: Prioq::new(compare_exit),
        realtime: ClockData::new(),
        boottime: ClockData::new(),
        monotonic: ClockData::new(),
        realtime_alarm: ClockData::new(),
        boottime_alarm: ClockData::new(),
        perturb: USEC_INFINITY,
        signal_sources: [ptr::null_mut(); NSIG],
        signal_data: HashMap::new(),
        inotify_data: HashMap::new(),
        child_sources: HashMap::new(),
        n_online_child_sources: 0,
        post_sources: HashSet::new(),
        inode_data_to_close_list: ptr::null_mut(),
        buffered_inotify_data_list: ptr::null_mut(),
        pressure_write_list: ptr::null_mut(),
        origin_id: origin_id_query(),
        iteration: 0,
        timestamp: TripleTimestamp {
            realtime: 0,
            monotonic: 0,
            boottime: 0,
        },
        state: SD_EVENT_INITIAL,
        exit_requested: false,
        need_process_child: false,
        watchdog: false,
        profile_delays,
        exit_on_idle: false,
        ratelimit_expired: false,
        exit_code: 0,
        tid: 0,
        default_event_ptr: ptr::null(),
        watchdog_last: 0,
        watchdog_period: 0,
        n_sources: 0,
        event_queue: Vec::new(),
        sources: ptr::null_mut(),
        sigint_event_source: ptr::null_mut(),
        sigterm_event_source: ptr::null_mut(),
        last_run_usec: 0,
        last_log_usec: 0,
        delays: [0; 64],
    })
}

unsafe fn event_free(e: *mut sd_event) {
    (*e).sigterm_event_source = sd_event_source_unref((*e).sigterm_event_source);
    (*e).sigint_event_source = sd_event_source_unref((*e).sigint_event_source);

    while !(*e).sources.is_null() {
        let s = (*e).sources;
        // The others have a reference to the loop, so it would not be freed.
        assert!((*s).floating, "a source of a freed event loop");
        source_disconnect(s);
        sd_event_source_unref(s);
    }
    assert!((*e).n_sources == 0, "sources are left");

    if !(*e).default_event_ptr.is_null() {
        (*(*e).default_event_ptr).set(ptr::null_mut());
    }

    safe_close((*e).epoll_fd);
    safe_close((*e).watchdog_fd);
    for d in [
        &raw const (*e).realtime,
        &raw const (*e).boottime,
        &raw const (*e).monotonic,
        &raw const (*e).realtime_alarm,
        &raw const (*e).boottime_alarm,
    ] {
        safe_close((*d).fd);
    }
    drop(Box::from_raw(e));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_new(ret: *mut *mut sd_event) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    event_new()
        .map(|e| ret.write(Box::into_raw(Box::new(e))))
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_ref(e: *mut sd_event) -> *mut sd_event {
    if e.is_null() || event_origin_changed(e) {
        return ptr::null_mut();
    }
    (*e).n_ref += 1;
    e
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_unref(e: *mut sd_event) -> *mut sd_event {
    if e.is_null() || event_origin_changed(e) {
        return ptr::null_mut();
    }
    assert!((*e).n_ref > 0, "a reference to a freed event loop");
    (*e).n_ref -= 1;
    if (*e).n_ref == 0 {
        event_free(e);
    }
    ptr::null_mut()
}

/// Without `ret` it says whether there is one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_default(ret: *mut *mut sd_event) -> c_int {
    let default = DEFAULT_EVENT.get();
    if ret.is_null() {
        return (!default.is_null()).into();
    }
    if !default.is_null() {
        // NULL in a child after fork(), as in C.
        ret.write(sd_event_ref(default));
        return 0;
    }

    let mut e = ptr::null_mut();
    let r = sd_event_new(&raw mut e);
    if r < 0 {
        return r;
    }
    DEFAULT_EVENT.with(|d| {
        (*e).default_event_ptr = d;
        (*e).tid = libc::gettid();
        d.set(e);
    });
    ret.write(e);
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_fd(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    (*e).epoll_fd
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_state(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    (*e).state
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_exit_code(e: *mut sd_event, ret: *mut c_int) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    if !(*e).exit_requested {
        return neg(Errno::ENODATA);
    }
    put(ret, (*e).exit_code);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_exit(e: *mut sd_event, code: c_int) -> c_int {
    let e = resolve!(e);
    assert_not_finished!(e);
    assert_origin!(e);
    (*e).exit_requested = true;
    (*e).exit_code = code;
    0
}

/// 1 if the loop never ran, so that it is the time of this call and not that of the last wakeup.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_now(
    e: *mut sd_event,
    clock: libc::clockid_t,
    ret: *mut u64,
) -> c_int {
    let e = resolve!(e);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_origin!(e);

    let t = &raw const (*e).timestamp;
    let time = match clock {
        libc::CLOCK_REALTIME | libc::CLOCK_REALTIME_ALARM => (*t).realtime,
        libc::CLOCK_MONOTONIC => (*t).monotonic,
        libc::CLOCK_BOOTTIME | libc::CLOCK_BOOTTIME_ALARM => (*t).boottime,
        _ => return neg(Errno::EOPNOTSUPP),
    };
    let is_set = |t: Usec| t > 0 && t != USEC_INFINITY;
    if is_set((*t).realtime) || is_set((*t).monotonic) || is_set((*t).boottime) {
        ret.write(time);
        0
    } else {
        ret.write(now(clock));
        1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_tid(e: *mut sd_event, ret: *mut libc::pid_t) -> c_int {
    let e = resolve!(e);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_origin!(e);
    if (*e).tid == 0 {
        return neg(Errno::ENXIO);
    }
    ret.write((*e).tid);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_iteration(e: *mut sd_event, ret: *mut u64) -> c_int {
    let e = resolve!(e);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_origin!(e);
    ret.write((*e).iteration);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_watchdog(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    (*e).watchdog.into()
}

unsafe fn start_watchdog(e: *mut sd_event) -> Result {
    // The first ping is due at once.
    let _ = sd_daemon::sd_notify(false, "WATCHDOG=1");
    (*e).watchdog_last = now(libc::CLOCK_MONOTONIC);
    (*e).watchdog_fd = Errno::result(libc::timerfd_create(
        libc::CLOCK_MONOTONIC,
        libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
    ))?;
    run::arm_watchdog(e)?;
    source::epoll_add((*e).epoll_fd, (*e).watchdog_fd, WAKEUP_WATCHDOG)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_set_watchdog(e: *mut sd_event, b: c_int) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    let b = b != 0;
    if (*e).watchdog == b {
        return b.into();
    }
    if b {
        match sd_daemon::sd_watchdog_enabled(false) {
            Ok(Some(period)) => (*e).watchdog_period = period,
            Ok(None) => return 0,
            Err(e) => return neg(e),
        }
        if let Err(error) = start_watchdog(e) {
            (*e).watchdog_fd = safe_close((*e).watchdog_fd);
            return neg(error);
        }
    } else if (*e).watchdog_fd >= 0 {
        source::epoll_delete((*e).epoll_fd, (*e).watchdog_fd);
        (*e).watchdog_fd = safe_close((*e).watchdog_fd);
    }
    (*e).watchdog = b;
    b.into()
}

/// A signal source that does not keep the loop alive, although the loop has a pointer to it.
unsafe fn add_exit_signal(
    e: *mut sd_event,
    source: *mut *mut sd_event_source,
    sig: c_int,
) -> Result<bool> {
    if !(*source).is_null() {
        return Ok(false);
    }
    let sig = sig | SD_EVENT_SIGNAL_PROCMASK;
    let r = sd_event_add_signal(e, source, sig, None, ptr::null_mut());
    if r < 0 {
        return Err(Errno::from_raw(-r));
    }
    assert!(
        sd_event_source_set_floating(*source, 1) >= 0,
        "a new source cannot float"
    );
    Ok(true)
}

unsafe fn remove_exit_signal(source: *mut *mut sd_event_source) -> bool {
    if (*source).is_null() {
        return false;
    }
    assert!(
        sd_event_source_set_floating(*source, 0) >= 0,
        "a source of the loop has none"
    );
    *source = sd_event_source_unref(*source);
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_set_signal_exit(e: *mut sd_event, b: c_int) -> c_int {
    let e = resolve!(e);
    assert_not_finished!(e);
    assert_origin!(e);
    let sigint = &raw mut (*e).sigint_event_source;
    let sigterm = &raw mut (*e).sigterm_event_source;
    if b == 0 {
        return (remove_exit_signal(sigint) | remove_exit_signal(sigterm)).into();
    }
    let added = match add_exit_signal(e, sigint, libc::SIGINT) {
        Ok(added) => added,
        Err(error) => return neg(error),
    };
    match add_exit_signal(e, sigterm, libc::SIGTERM) {
        Ok(also) => (added | also).into(),
        Err(error) => {
            if added {
                remove_exit_signal(sigint);
            }
            neg(error)
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_set_exit_on_idle(e: *mut sd_event, b: c_int) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    (*e).exit_on_idle = b != 0;
    (*e).exit_on_idle.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_get_exit_on_idle(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    (*e).exit_on_idle.into()
}
