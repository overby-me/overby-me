//! The loop itself: prepare, wait, dispatch.

use std::ffi::{c_int, c_void};
use std::mem::{MaybeUninit, offset_of};
use std::ptr;

use sd_basic::errno::{errno_is_not_supported, errno_is_privilege, errno_is_transient};
use sd_basic::id128::{sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::signal_util::signal_valid;
use sd_basic::time::{
    TripleTimestamp, USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_MSEC, USEC_PER_SEC, Usec, now,
    timespec_store, usec_add,
};
use sd_basic::{Errno, Result, log_debug};

use super::inotify::{InodeData, InotifyData, event_close_inode_data_fds, event_gc_inotify_data};
use super::source::{
    SignalData, event_source_enter_ratelimited, event_source_leave_ratelimit,
    event_source_pp_prioq_reshuffle, source_finish, source_pressure_register,
    source_pressure_remove_from_write_list, source_set_enabled, source_set_pending, waitid_pidfd,
};
use super::{
    ClockData, Protect, SD_EVENT_ARMED, SD_EVENT_EXITING, SD_EVENT_FINISHED, SD_EVENT_INITIAL,
    SD_EVENT_OFF, SD_EVENT_ONESHOT, SD_EVENT_PENDING, SD_EVENT_PREPARING, SD_EVENT_RUNNING, Type,
    WAKEUP_WATCHDOG, Wakeup, assert_not_finished, assert_origin, list_prepend, list_remove,
    resolve, sd_event, sd_event_exit, sd_event_source,
};
use crate::ffi::{IntoC, assert_return, neg};

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLPRI: u32 = libc::EPOLLPRI as u32;
const EPOLL_ERRORS: u32 = (libc::EPOLLHUP | libc::EPOLLERR | libc::EPOLLRDHUP) as u32;

/// Different for each system, so that not all of a network wake up at the same moment.
unsafe fn perturb(e: *mut sd_event) -> Usec {
    if (*e).perturb == USEC_INFINITY {
        let id = sd_id128_get_boot().or_else(|_| sd_id128_get_machine());
        (*e).perturb = id.map_or(0, |id| {
            let (halves, _) = id.bytes.as_chunks();
            halves.iter().fold(0, |a, q| a ^ u64::from_ne_bytes(*q)) % USEC_PER_MINUTE
        });
    }
    (*e).perturb
}

/// A time from a to b at which to wake up. As late as possible, but if there is one, then at the moment of the minute, of ten seconds, of
/// a second or of 250 ms at which everybody on this system does, so that the processor wakes up once for all.
unsafe fn sleep_between(e: *mut sd_event, a: Usec, b: Usec) -> Usec {
    assert!(a <= b, "a time window that ends before it begins");
    if a == 0 || a == USEC_INFINITY || b <= a.saturating_add(1) {
        return a;
    }
    let perturb = perturb(e);
    for step in [
        USEC_PER_MINUTE,
        10 * USEC_PER_SEC,
        USEC_PER_SEC,
        250 * USEC_PER_MSEC,
    ] {
        let mut c = (b / step * step).saturating_add(perturb % step);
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

unsafe fn timerfd_set(fd: c_int, value: libc::timespec) -> Result {
    let its = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: value,
    };
    Errno::result(libc::timerfd_settime(
        fd,
        libc::TFD_TIMER_ABSTIME,
        &raw const its,
        ptr::null_mut(),
    ))
    .map(drop)
}

/// Zero would turn the timer off instead of being a time long ago.
fn time_to_wake_up(t: Usec) -> libc::timespec {
    if t == 0 {
        libc::timespec {
            tv_sec: 0,
            tv_nsec: 1,
        }
    } else {
        timespec_store(t)
    }
}

unsafe fn event_arm_timer(e: *mut sd_event, d: *mut ClockData) -> Result {
    if !(*d).needs_rearm {
        return Ok(());
    }
    (*d).needs_rearm = false;

    let first = (*d)
        .earliest
        .peek()
        .filter(|a| (**a).enabled != SD_EVENT_OFF && (**a).next_time() != USEC_INFINITY);
    let (Some(a), Some(b)) = (first, (*d).latest.peek()) else {
        if (*d).fd >= 0 && (*d).next != USEC_INFINITY {
            let off = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            timerfd_set((*d).fd, off)?;
            (*d).next = USEC_INFINITY;
        }
        return Ok(());
    };
    let t = sleep_between(e, (*a).next_time(), (*b).latest_time());
    if (*d).next != t {
        timerfd_set((*d).fd, time_to_wake_up(t))?;
        (*d).next = t;
    }
    Ok(())
}

pub(super) unsafe fn arm_watchdog(e: *mut sd_event) -> Result {
    let (last, period) = ((*e).watchdog_last, (*e).watchdog_period);
    let t = sleep_between(
        e,
        usec_add(last, period / 2),
        usec_add(last, period.saturating_mul(3) / 4),
    );
    timerfd_set((*e).watchdog_fd, time_to_wake_up(t))
}

unsafe fn process_watchdog(e: *mut sd_event) -> Result {
    if !(*e).watchdog
        || usec_add((*e).watchdog_last, (*e).watchdog_period / 4) > (*e).timestamp.monotonic
    {
        return Ok(());
    }
    let _ = sd_notify(false, "WATCHDOG=1");
    (*e).watchdog_last = (*e).timestamp.monotonic;
    arm_watchdog(e)
}

/// `None` if there is nothing to read now.
unsafe fn read_transient(
    fd: c_int,
    buffer: *mut libc::c_void,
    size: usize,
) -> Result<Option<usize>> {
    match Errno::result(libc::read(fd, buffer, size)) {
        Ok(n) => Ok(Some(n.cast_unsigned())),
        Err(e) if errno_is_transient(e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the timer has elapsed.
unsafe fn flush_timer(fd: c_int, events: u32) -> Result<bool> {
    assert_return!(events == EPOLLIN, Err(Errno::EIO));
    let mut x = 0_u64;
    match read_transient(fd, (&raw mut x).cast(), size_of::<u64>())? {
        Some(n) if n != size_of::<u64>() => Err(Errno::EIO),
        n => Ok(n.is_some()),
    }
}

/// Whether the end of a rate limit was reported to a callback.
unsafe fn process_timer(n: Usec, d: *mut ClockData) -> Result<bool> {
    let mut callback_invoked = false;
    while let Some(s) = (*d).earliest.peek() {
        if (*s).next_time() > n {
            break;
        }
        if (*s).ratelimited {
            callback_invoked |= event_source_leave_ratelimit(s, true)?;
            continue;
        }
        if (*s).enabled == SD_EVENT_OFF || (*s).pending {
            break;
        }
        source_set_pending(s, true);
    }
    Ok(callback_invoked)
}

unsafe fn process_io(s: *mut sd_event_source, revents: u32) -> bool {
    // With EPOLLONESHOT both directions can arrive one after the other, before the source is dispatched.
    let before = if (*s).pending {
        (*s).data.io.revents
    } else {
        0
    };
    (*s).data.io.revents = before | revents;
    source_set_pending(s, true)
}

unsafe fn process_pressure(s: *mut sd_event_source, revents: u32) -> bool {
    let before = if (*s).pending {
        (*s).data.pressure.revents
    } else {
        0
    };
    (*s).data.pressure.revents = before | revents;
    source_set_pending(s, true)
}

fn is_dead(code: c_int) -> bool {
    matches!(code, libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED)
}

/// Asks what happened to a process, without taking it away if it has ended: the callback shall still find it. False if nothing did.
unsafe fn peek_child(s: *mut sd_event_source, options: c_int) -> Result<bool> {
    let si = &raw mut (*s).data.child.siginfo;
    si.write(MaybeUninit::zeroed().assume_init());
    waitid_pidfd((*s).data.child.pidfd, si, libc::WNOHANG | options)?;
    Ok((*si).si_pid() != 0)
}

/// Goes through all children that a pidfd does not tell about: we may not wait for processes that nobody asked us to wait for. Returns
/// the lowest priority of a source that has become pending.
unsafe fn process_child(e: *mut sd_event, threshold: i64) -> Result<Option<i64>> {
    if !(*e).need_process_child {
        return Ok(None);
    }
    (*e).need_process_child = false;

    let mut min_priority = None;
    let sources: Vec<_> = (*e).child_sources.values().copied().collect();
    for s in sources {
        if (*s).priority > threshold
            || (*s).pending
            || (*s).is_offline()
            || (*s).data.child.exited
            || (*s).watches_pidfd()
        {
            continue;
        }
        let options = (*s).data.child.options;
        let exited = options & libc::WEXITED;
        let nowait = if exited != 0 { libc::WNOWAIT } else { 0 };
        if !peek_child(s, nowait | options & !libc::WNOWAIT)? {
            continue;
        }
        let si = &raw mut (*s).data.child.siginfo;
        if is_dead((*si).si_code) {
            (*s).data.child.exited = true;
        } else if exited != 0 {
            // There is no use in leaving any other news in the queue.
            let others = options & (libc::WSTOPPED | libc::WCONTINUED);
            let _ = waitid_pidfd((*s).data.child.pidfd, si, libc::WNOHANG | others);
        }
        if source_set_pending(s, true) {
            let priority = (*s).priority;
            min_priority = Some(min_priority.map_or(priority, |p: i64| p.min(priority)));
        }
    }
    Ok(min_priority)
}

unsafe fn process_pidfd(s: *mut sd_event_source) -> Result<bool> {
    if (*s).pending || (*s).is_offline() || !(*s).watches_pidfd() {
        return Ok(false);
    }
    if !peek_child(s, libc::WNOWAIT | (*s).data.child.options)? {
        return Ok(false);
    }
    if is_dead((*s).data.child.siginfo.si_code) {
        (*s).data.child.exited = true;
    }
    Ok(source_set_pending(s, true))
}

/// Whether a source with a priority of at most `min_priority` has become pending, which then is the new one.
unsafe fn process_signal(
    e: *mut sd_event,
    d: *mut SignalData,
    events: u32,
    min_priority: &mut i64,
) -> Result<bool> {
    assert_return!(events == EPOLLIN, Err(Errno::EIO));

    // Only the first signal is read. Another one of this priority may be hidden behind it, so look at the children in any case.
    if libc::sigismember(&raw const (*d).sigset, libc::SIGCHLD) > 0 {
        (*e).need_process_child = true;
    }
    if !(*d).current.is_null() {
        return Ok(false);
    }
    loop {
        let mut si = MaybeUninit::<libc::signalfd_siginfo>::uninit();
        let size = size_of::<libc::signalfd_siginfo>();
        match read_transient((*d).fd, si.as_mut_ptr().cast(), size)? {
            None => return Ok(false),
            Some(n) if n != size => return Err(Errno::EIO),
            Some(_) => {}
        }
        let si = si.assume_init();
        let sig = c_int::try_from(si.ssi_signo).unwrap_or(-1);
        if !signal_valid(sig) {
            return Err(Errno::EIO);
        }
        let s = (*e).signal_sources[sig as usize];
        if s.is_null() || (*s).pending {
            continue;
        }
        (*s).data.signal.siginfo = si;
        (*d).current = s;
        if source_set_pending(s, true) && *min_priority >= (*s).priority {
            *min_priority = (*s).priority;
            return Ok(true);
        }
        return Ok(false);
    }
}

unsafe fn event_inotify_data_read(
    e: *mut sd_event,
    d: *mut InotifyData,
    revents: u32,
    threshold: i64,
) -> Result<bool> {
    assert_return!(revents == EPOLLIN, Err(Errno::EIO));
    if (*d).n_pending > 0 || (*d).buffer_filled > 0 || (*d).priority > threshold {
        return Ok(false);
    }
    let buffer = &raw mut (*d).buffer.0;
    let Some(n) = read_transient((*d).fd, buffer.cast(), size_of_val(&(*d).buffer.0))? else {
        return Ok(false);
    };
    assert!(n > 0, "inotify has no end");
    (*d).buffer_filled = n;
    list_prepend!(buffered, &raw mut (*e).buffered_inotify_data_list, d);
    Ok(true)
}

/// Removes the event at the front of the buffer. The rest moves there, so that it is aligned.
unsafe fn event_inotify_data_drop(e: *mut sd_event, d: *mut InotifyData, size: usize) {
    if size == 0 {
        return;
    }
    let filled = (*d).buffer_filled;
    let buffer = (&raw mut (*d).buffer.0).cast::<u8>();
    ptr::copy(buffer.add(size), buffer, filled - size);
    (*d).buffer_filled = filled - size;
    if (*d).buffer_filled == 0 {
        list_remove!(buffered, &raw mut (*e).buffered_inotify_data_list, d);
    }
}

/// Where the name begins, after the fixed part.
const INOTIFY_HEADER: usize = size_of::<libc::inotify_event>();

unsafe fn first_event(d: *mut InotifyData) -> *const libc::inotify_event {
    (&raw const (*d).buffer.0).cast()
}

unsafe fn for_each_online(inode_data: *mut InodeData, mut f: impl FnMut(*mut sd_event_source)) {
    let mut s = (*inode_data).event_sources;
    while !s.is_null() {
        let next = (*s).by_inode_data.next;
        if !(*s).is_offline() {
            f(s);
        }
        s = next;
    }
}

/// Finds out who wants the events in the buffer, until somebody does.
unsafe fn event_inotify_data_process(e: *mut sd_event, d: *mut InotifyData) -> Result {
    if (*d).n_pending > 0 {
        return Ok(());
    }
    while (*d).buffer_filled > 0 {
        let ev = first_event(d);
        if (*d).buffer_filled < INOTIFY_HEADER
            || (*d).buffer_filled < INOTIFY_HEADER + (*ev).len as usize
        {
            return Err(Errno::EIO);
        }
        let size = INOTIFY_HEADER + (*ev).len as usize;
        let mask = (*ev).mask;

        if mask & libc::IN_Q_OVERFLOW != 0 {
            // Events are lost, so all have to look what has changed.
            let inodes: Vec<_> = (*d).inodes.values().copied().collect();
            for inode_data in inodes {
                for_each_online(inode_data, |s| {
                    source_set_pending(s, true);
                });
            }
        } else {
            let wd = (*ev).wd;
            let inode_data = if mask & libc::IN_IGNORED != 0 {
                // The kernel has removed the watch.
                let gone = (*d).wd.remove(&wd);
                if let Some(inode_data) = gone {
                    (*inode_data).wd = -1;
                }
                gone
            } else {
                (*d).wd.get(&wd).copied()
            };
            if let Some(inode_data) = inode_data {
                let for_all = mask & (libc::IN_IGNORED | libc::IN_UNMOUNT) != 0;
                for_each_online(inode_data, |s| {
                    if for_all || (*s).data.inotify.mask & mask & libc::IN_ALL_EVENTS != 0 {
                        source_set_pending(s, true);
                    }
                });
            }
        }
        if (*d).n_pending > 0 {
            return Ok(());
        }
        event_inotify_data_drop(e, d, size);
    }
    Ok(())
}

unsafe fn process_inotify(e: *mut sd_event) -> Result {
    let mut d = (*e).buffered_inotify_data_list;
    while !d.is_null() {
        let next = (*d).buffered.next;
        event_inotify_data_process(e, d)?;
        d = next;
    }
    Ok(())
}

/// True if something is left to write, after which nothing else is to be done now.
unsafe fn source_pressure_write(s: *mut sd_event_source) -> Result<bool> {
    (*s).data.pressure.locked = true;
    if (*s).write_buffer.is_empty() {
        return Ok(false);
    }
    let (data, size) = ((*s).write_buffer.as_ptr(), (*s).write_buffer.len());
    let n = match Errno::result(libc::write((*s).data.pressure.fd, data.cast(), size)) {
        Ok(n) => n.cast_unsigned(),
        Err(e) if errno_is_transient(e) => 0,
        // If pressure is turned off in the kernel the files are there, and only fail here.
        Err(e) => {
            log_debug!(
                "Writing pressure settings to kernel failed, disabling pressure event source: {}",
                e.desc()
            );
            source_set_enabled(s, SD_EVENT_OFF)?;
            return Ok(false);
        }
    };
    if n == size {
        (*s).write_buffer = Vec::new();
        source_pressure_register(s, (*s).enabled)?;
        Ok(false)
    } else {
        let buffer = &mut (*s).write_buffer;
        buffer.drain(..n);
        Ok(n > 0)
    }
}

/// Whether the callback has something to do. `EIO` is treated like an error of the callback.
unsafe fn source_pressure_initiate_dispatch(s: *mut sd_event_source) -> Result<bool> {
    if source_pressure_write(s)? {
        return Ok(false);
    }
    let revents = (*s).data.pressure.revents;
    if revents & (EPOLLIN | EPOLLPRI) == 0 {
        return if revents & EPOLL_ERRORS != 0 {
            Err(Errno::EIO)
        } else {
            Ok(false)
        };
    }
    if revents & EPOLLIN != 0 {
        let mut buffer = [0_u8; libc::PIPE_BUF];
        let fd = (*s).data.pressure.fd;
        read_transient(fd, buffer.as_mut_ptr().cast(), buffer.len())?;
    }
    Ok(true)
}

unsafe fn event_pressure_write_list(e: *mut sd_event) -> Result {
    while !(*e).pressure_write_list.is_null() {
        let s = (*e).pressure_write_list;
        source_pressure_remove_from_write_list(s);
        source_pressure_write(s)?;
    }
    Ok(())
}

/// Whatever was dispatched, unless it is one of these, wakes up the post sources.
unsafe fn maybe_mark_post_sources_pending(type_: Type, e: *mut sd_event) {
    if type_ != Type::Post {
        let sources: Vec<_> = (*e).post_sources.iter().copied().collect();
        for z in sources {
            if !(*z).is_offline() {
                source_set_pending(z, true);
            }
        }
    }
}

/// A callback that is NULL cannot happen: each source got one when it was added.
macro_rules! call {
    ($callback:expr, $($argument:expr),*) => {
        $callback.map_or(0, |callback| callback($($argument),*))
    };
}

unsafe fn call_inotify(s: *mut sd_event_source) -> c_int {
    let e = (*s).event;
    let d = (*(*s).data.inotify.inode_data).inotify_data;
    let ev = first_event(d);
    assert!(
        (*d).buffer_filled >= INOTIFY_HEADER,
        "an event that was not read"
    );
    let size = INOTIFY_HEADER + (*ev).len as usize;
    assert!((*d).buffer_filled >= size, "an event that was not read");

    // If the callback frees the last source that needs the descriptor, the buffer still has to be there afterwards.
    (*d).n_busy += 1;
    let r = call!((*s).data.inotify.callback, s, ev, (*s).userdata);
    (*d).n_busy -= 1;
    if (*d).n_pending == 0 {
        event_inotify_data_drop(e, d, size);
    }
    event_gc_inotify_data(e, d);
    r
}

unsafe fn call_child(s: *mut sd_event_source) -> c_int {
    let si = &raw mut (*s).data.child.siginfo;
    let zombie = is_dead((*si).si_code);
    let r = call!((*s).data.child.callback, s, si, (*s).userdata);
    if zombie {
        let nowait = (*s).data.child.options & libc::WNOWAIT;
        let options = libc::WNOHANG | libc::WEXITED | nowait;
        let _ = waitid_pidfd((*s).data.child.pidfd, si, options);
        if nowait == 0 {
            (*s).data.child.waited = true;
        }
    }
    r
}

unsafe fn call_source(s: *mut sd_event_source) -> c_int {
    let userdata = (*s).userdata;
    match (*s).type_ {
        Type::Io => {
            let io = (*s).data.io;
            call!(io.callback, s, io.fd, io.revents, userdata)
        }
        Type::Realtime
        | Type::Boottime
        | Type::Monotonic
        | Type::RealtimeAlarm
        | Type::BoottimeAlarm => {
            let time = (*s).data.time;
            call!(time.callback, s, time.next, userdata)
        }
        Type::Signal => {
            let si = &raw const (*s).data.signal.siginfo;
            call!((*s).data.signal.callback, s, si, userdata)
        }
        Type::Child => call_child(s),
        Type::Defer | Type::Post | Type::Exit => call!((*s).data.handler, s, userdata),
        Type::Inotify => call_inotify(s),
        Type::MemoryPressure | Type::CpuPressure | Type::IoPressure => {
            call!((*s).data.pressure.callback, s, userdata)
        }
    }
}

unsafe fn source_dispatch(s: *mut sd_event_source) -> Result {
    // Both have to be known after the callback, which can free the source.
    let (type_, e) = ((*s).type_, (*s).event);
    let _protect = Protect::new(e);

    assert!(!(*s).ratelimited, "a rate limited source is dispatched");
    if !(*s).rate_limit.below() {
        return event_source_enter_ratelimited(s);
    }

    if matches!(type_, Type::Defer | Type::Exit) {
        // They are always pending, so this is how they get to the end of the queue.
        (*s).pending_iteration = (*e).iteration;
        event_source_pp_prioq_reshuffle(s);
    } else {
        source_set_pending(s, false);
    }
    maybe_mark_post_sources_pending(type_, e);

    let failed = if type_.is_pressure() {
        match source_pressure_initiate_dispatch(s) {
            Ok(true) => None,
            Ok(false) => return Ok(()),
            Err(Errno::EIO) => Some(neg(Errno::EIO)),
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let r = match failed {
        Some(r) => r,
        None => {
            if (*s).enabled == SD_EVENT_ONESHOT {
                source_set_enabled(s, SD_EVENT_OFF)?;
            }
            (*s).dispatching = true;
            let r = call_source(s);
            (*s).dispatching = false;
            r
        }
    };
    source_finish(s, e, type_, r, "Event source");
    // The callback may have added more of them.
    maybe_mark_post_sources_pending(type_, e);
    Ok(())
}

unsafe fn event_prepare(e: *mut sd_event) {
    while let Some(s) = (*e).prepare.peek() {
        if (*s).prepare_iteration == (*e).iteration || (*s).is_offline() {
            break;
        }
        (*s).prepare_iteration = (*e).iteration;
        (*e).prepare.reshuffle(s, &raw const (*s).prepare_index);

        let type_ = (*s).type_;
        (*s).dispatching = true;
        let r = call!((*s).prepare, s, (*s).userdata);
        (*s).dispatching = false;
        source_finish(s, e, type_, r, "Prepare callback of event source");
    }
}

unsafe fn dispatch_exit(e: *mut sd_event) -> c_int {
    let Some(p) = (*e).exit.peek().filter(|p| !(**p).is_offline()) else {
        (*e).state = SD_EVENT_FINISHED;
        return 0;
    };
    let _protect = Protect::new(e);
    (*e).iteration += 1;
    (*e).state = SD_EVENT_EXITING;
    let r = source_dispatch(p);
    (*e).state = SD_EVENT_INITIAL;
    r.map(|()| true).into_c()
}

unsafe fn event_next_pending(e: *mut sd_event) -> Option<*mut sd_event_source> {
    (*e).pending.peek().filter(|p| !(**p).is_offline())
}

/// Whether nothing can happen any more.
unsafe fn event_loop_idle(e: *mut sd_event) -> bool {
    let mut s = (*e).sources;
    while !s.is_null() {
        let waits_for_others = match (*s).type_ {
            Type::Exit => true,
            Type::Post => !(*s).pending,
            _ => false,
        };
        if (*s).enabled != SD_EVENT_OFF && !waits_for_others {
            return false;
        }
        s = (*s).sources.next;
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_prepare(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    assert_not_finished!(e);
    assert_return!((*e).state == SD_EVENT_INITIAL, neg(Errno::EBUSY));
    // Only here, since asking for the thread is a system call.
    assert_return!(
        (*e).default_event_ptr.is_null() || (*e).tid == libc::gettid(),
        neg(Errno::EREMOTEIO)
    );
    let _protect = Protect::new(e);

    (*e).ratelimit_expired = false;
    if !(*e).exit_requested && (*e).exit_on_idle && event_loop_idle(e) {
        sd_event_exit(e, 0);
    }
    if !(*e).exit_requested {
        (*e).iteration += 1;
        (*e).state = SD_EVENT_PREPARING;
        event_prepare(e);
        (*e).state = SD_EVENT_INITIAL;

        let armed = event_pressure_write_list(e)
            .and_then(|()| event_arm_timer(e, &raw mut (*e).realtime))
            .and_then(|()| event_arm_timer(e, &raw mut (*e).boottime))
            .and_then(|()| event_arm_timer(e, &raw mut (*e).monotonic))
            .and_then(|()| event_arm_timer(e, &raw mut (*e).realtime_alarm))
            .and_then(|()| event_arm_timer(e, &raw mut (*e).boottime_alarm));
        if let Err(error) = armed {
            return neg(error);
        }
        event_close_inode_data_fds(e);

        if event_next_pending(e).is_none()
            && !(*e).need_process_child
            && (*e).buffered_inotify_data_list.is_null()
        {
            (*e).state = SD_EVENT_ARMED;
            return 0;
        }
    }

    (*e).state = SD_EVENT_ARMED;
    let r = sd_event_wait(e, 0);
    if r == 0 {
        (*e).state = SD_EVENT_ARMED;
    }
    r
}

unsafe fn epoll_wait_usec(
    fd: c_int,
    events: &mut [libc::epoll_event],
    timeout: Usec,
) -> Result<usize> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static EPOLL_PWAIT2_ABSENT: AtomicBool = AtomicBool::new(false);
    let max = c_int::try_from(events.len()).unwrap_or(c_int::MAX);

    if timeout != USEC_INFINITY && !EPOLL_PWAIT2_ABSENT.load(Ordering::Relaxed) {
        let ts = timespec_store(timeout);
        let r = Errno::result(libc::syscall(
            libc::SYS_epoll_pwait2,
            fd,
            events.as_mut_ptr(),
            max,
            &raw const ts,
            ptr::null::<libc::sigset_t>(),
            0_usize,
        ));
        match r {
            // A filter for system calls may not know this one.
            Err(error) if errno_is_not_supported(error) || errno_is_privilege(error) => {
                EPOLL_PWAIT2_ABSENT.store(true, Ordering::Relaxed);
            }
            r => return r.map(|n| n as usize),
        }
    }
    let msec = if timeout == USEC_INFINITY {
        -1
    } else {
        c_int::try_from(timeout.div_ceil(USEC_PER_MSEC)).unwrap_or(c_int::MAX)
    };
    Errno::result(libc::epoll_wait(fd, events.as_mut_ptr(), max, msec)).map(|n| n as usize)
}

/// What epoll has to report. If there was more than fits, everything once more with more space.
unsafe fn fill_event_queue(e: *mut sd_event, mut timeout: Usec) -> Result<usize> {
    let wanted = (*e).n_sources.max(1);
    let queue = &mut (*e).event_queue;
    let nothing = libc::epoll_event { events: 0, u64: 0 };
    if queue.len() < wanted {
        queue.resize((wanted * 2).max(5), nothing);
    }
    if !(*e).buffered_inotify_data_list.is_null() {
        timeout = 0;
    }
    loop {
        let m = epoll_wait_usec((*e).epoll_fd, queue, timeout)?;
        if m < queue.len() || queue.len() >= wanted * 10 {
            return Ok(m);
        }
        queue.resize((queue.len() + wanted) * 2, nothing);
        timeout = 0;
    }
}

/// Whether there was something new, and the lowest priority of what was. Sources above `threshold` are left for later.
unsafe fn process_epoll(e: *mut sd_event, timeout: Usec, threshold: i64) -> Result<(bool, i64)> {
    let mut min_priority = threshold;
    let mut something_new = false;
    let m = fill_event_queue(e, timeout)?;
    if threshold == i64::MAX {
        (*e).timestamp = TripleTimestamp::now();
    }

    // Nothing below changes the queue.
    let queue = &(*e).event_queue;
    for ev in &queue[..m] {
        let (events, data) = (ev.events, ev.u64);
        if data == WAKEUP_WATCHDOG {
            flush_timer((*e).watchdog_fd, events)?;
            continue;
        }
        let object = ptr::with_exposed_provenance_mut::<c_void>(data as usize);
        something_new |= match *object.cast::<Wakeup>() {
            Wakeup::EventSource => {
                let s = object.cast::<sd_event_source>();
                if (*s).priority > threshold {
                    continue;
                }
                min_priority = min_priority.min((*s).priority);
                match (*s).type_ {
                    Type::Io => process_io(s, events),
                    Type::Child => process_pidfd(s)?,
                    _ => process_pressure(s, events),
                }
            }
            Wakeup::ClockData => {
                let d = object.cast::<ClockData>();
                if flush_timer((*d).fd, events)? {
                    (*d).next = USEC_INFINITY;
                }
                false
            }
            Wakeup::SignalData => process_signal(e, object.cast(), events, &mut min_priority)?,
            Wakeup::InotifyData => event_inotify_data_read(e, object.cast(), events, threshold)?,
        };
    }
    Ok((something_new, min_priority))
}

/// True if something is pending.
unsafe fn event_wait(e: *mut sd_event, mut timeout: Usec) -> Result<bool> {
    let mut threshold = i64::MAX;
    loop {
        // A source with a more important priority may have an event between epoll and the look at the children, so ask again for those.
        let (new, epoll_min_priority) = match process_epoll(e, timeout, threshold) {
            Err(Errno::EINTR) => return Ok(true),
            r => r?,
        };
        if !new && threshold < i64::MAX {
            break;
        }
        let Some(child_min_priority) = process_child(e, threshold)? else {
            break;
        };
        let lowest = epoll_min_priority.min(child_min_priority);
        if lowest == i64::MIN {
            break;
        }
        threshold = lowest - 1;
        timeout = 0;
    }

    process_watchdog(e)?;
    process_inotify(e)?;
    let t = (*e).timestamp;
    process_timer(t.realtime, &raw mut (*e).realtime)?;
    if process_timer(t.boottime, &raw mut (*e).boottime)? {
        (*e).ratelimit_expired = true;
    }
    process_timer(t.realtime, &raw mut (*e).realtime_alarm)?;
    process_timer(t.boottime, &raw mut (*e).boottime_alarm)?;
    process_timer(t.monotonic, &raw mut (*e).monotonic)?;

    // If the end of a rate limit was reported, the callback may have turned sources on that are more important than what is pending. They
    // are looked at in the next iteration, and sd_event_dispatch() does nothing in this one.
    Ok((*e).ratelimit_expired || event_next_pending(e).is_some())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_wait(e: *mut sd_event, timeout: u64) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    assert_not_finished!(e);
    assert_return!((*e).state == SD_EVENT_ARMED, neg(Errno::EBUSY));

    let r = if (*e).exit_requested {
        Ok(true)
    } else {
        event_wait(e, timeout)
    };
    (*e).state = if r == Ok(true) {
        SD_EVENT_PENDING
    } else {
        SD_EVENT_INITIAL
    };
    r.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_dispatch(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    assert_not_finished!(e);
    assert_return!((*e).state == SD_EVENT_PENDING, neg(Errno::EBUSY));

    if (*e).ratelimit_expired {
        (*e).state = SD_EVENT_INITIAL;
        return 1;
    }
    if (*e).exit_requested {
        return dispatch_exit(e);
    }
    let Some(p) = event_next_pending(e) else {
        (*e).state = SD_EVENT_INITIAL;
        return 1;
    };
    let _protect = Protect::new(e);
    (*e).state = SD_EVENT_RUNNING;
    let r = source_dispatch(p);
    (*e).state = SD_EVENT_INITIAL;
    r.map(|()| true).into_c()
}

unsafe fn profile_delays(e: *mut sd_event) {
    if !(*e).profile_delays || (*e).last_run_usec == 0 {
        return;
    }
    let this_run = now(libc::CLOCK_MONOTONIC);
    let l = this_run.saturating_sub((*e).last_run_usec).max(1).ilog2();
    (*e).delays[l as usize] += 1;
    if this_run - (*e).last_log_usec >= 5 * USEC_PER_SEC {
        let delays = std::mem::replace(&mut (*e).delays, [0; 64]);
        let text: String = delays.iter().map(|n| format!("{n} ")).collect();
        log_debug!("Event loop iterations: {text}");
        (*e).last_log_usec = this_run;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_run(e: *mut sd_event, timeout: u64) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    assert_not_finished!(e);
    assert_return!((*e).state == SD_EVENT_INITIAL, neg(Errno::EBUSY));

    profile_delays(e);
    let _protect = Protect::new(e);
    let mut r = sd_event_prepare(e);
    if r == 0 {
        r = sd_event_wait(e, timeout);
    }
    if (*e).profile_delays {
        (*e).last_run_usec = now(libc::CLOCK_MONOTONIC);
    }
    if r > 0 {
        r = sd_event_dispatch(e).min(0);
        return if r < 0 { r } else { 1 };
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_loop(e: *mut sd_event) -> c_int {
    let e = resolve!(e);
    assert_origin!(e);
    assert_return!((*e).state == SD_EVENT_INITIAL, neg(Errno::EBUSY));
    let _protect = Protect::new(e);
    loop {
        if (*e).state == SD_EVENT_FINISHED {
            return (*e).exit_code;
        }
        let r = sd_event_run(e, u64::MAX);
        if r < 0 {
            return r;
        }
    }
}

const _: () = assert!(
    offset_of!(libc::inotify_event, len) + 4 == INOTIFY_HEADER,
    "the name does not follow the length"
);
