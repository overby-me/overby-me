//! What sources have in common: how they get into epoll and the queues, how they are turned on and off, and how they end.

use std::ffi::c_int;
use std::mem::MaybeUninit;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;

use sd_basic::fd_util::fd_move_above_stdio;
use sd_basic::time::RateLimit;
use sd_basic::{Errno, Result, log_debug};

use super::inotify::event_gc_inode_data;
use super::prioq::IDX_NULL;
use super::{
    ClockData, Data, Links, SD_EVENT_OFF, SD_EVENT_ONESHOT, SD_EVENT_PRIORITY_NORMAL, Type, Wakeup,
    clock_data, event_origin_changed, list_prepend, list_remove, safe_close, sd_event,
    sd_event_ref, sd_event_source, sd_event_unref,
};

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLOUT: u32 = libc::EPOLLOUT as u32;
const EPOLLONESHOT: u32 = libc::EPOLLONESHOT as u32;

pub(super) fn move_above_stdio(fd: c_int) -> c_int {
    // SAFETY: a new descriptor that nobody else has.
    fd_move_above_stdio(unsafe { OwnedFd::from_raw_fd(fd) }).into_raw_fd()
}

unsafe fn epoll_set(epoll_fd: c_int, op: c_int, fd: c_int, events: u32, data: u64) -> Result {
    let mut ev = libc::epoll_event { events, u64: data };
    Errno::result(libc::epoll_ctl(epoll_fd, op, fd, &raw mut ev)).map(drop)
}

/// For what only is readable: timers, signals and inotify. `data` is a pointer to something that starts with a [`Wakeup`].
pub(super) unsafe fn epoll_add(epoll_fd: c_int, fd: c_int, data: u64) -> Result {
    epoll_set(epoll_fd, libc::EPOLL_CTL_ADD, fd, EPOLLIN, data)
}

pub(super) unsafe fn epoll_delete(epoll_fd: c_int, fd: c_int) {
    if let Err(e) = Errno::result(libc::epoll_ctl(
        epoll_fd,
        libc::EPOLL_CTL_DEL,
        fd,
        ptr::null_mut(),
    )) {
        log_debug!(
            "Failed to remove file descriptor from epoll, ignoring: {}",
            e.desc()
        );
    }
}

/// `registered` is the flag of the source that says whether epoll has the descriptor.
unsafe fn source_register(
    s: *mut sd_event_source,
    registered: *mut bool,
    fd: c_int,
    events: u32,
) -> Result {
    let op = if *registered {
        libc::EPOLL_CTL_MOD
    } else {
        libc::EPOLL_CTL_ADD
    };
    epoll_set((*(*s).event).epoll_fd, op, fd, events, s as u64)?;
    *registered = true;
    Ok(())
}

unsafe fn source_unregister(s: *mut sd_event_source, registered: *mut bool, fd: c_int) {
    // epoll is shared with the parent after fork(), whose sources these are.
    if !event_origin_changed((*s).event) && *registered {
        epoll_delete((*(*s).event).epoll_fd, fd);
        *registered = false;
    }
}

fn oneshot(enabled: c_int) -> u32 {
    if enabled == SD_EVENT_ONESHOT {
        EPOLLONESHOT
    } else {
        0
    }
}

pub(super) unsafe fn source_io_register(
    s: *mut sd_event_source,
    enabled: c_int,
    events: u32,
) -> Result {
    let registered = &raw mut (*s).data.io.registered;
    source_register(s, registered, (*s).data.io.fd, events | oneshot(enabled))
}

unsafe fn source_io_unregister(s: *mut sd_event_source) {
    source_unregister(s, &raw mut (*s).data.io.registered, (*s).data.io.fd);
}

pub(super) unsafe fn source_child_pidfd_register(
    s: *mut sd_event_source,
    enabled: c_int,
) -> Result {
    let registered = &raw mut (*s).data.child.registered;
    source_register(
        s,
        registered,
        (*s).data.child.pidfd,
        EPOLLIN | oneshot(enabled),
    )
}

unsafe fn source_child_pidfd_unregister(s: *mut sd_event_source) {
    source_unregister(
        s,
        &raw mut (*s).data.child.registered,
        (*s).data.child.pidfd,
    );
}

pub(super) unsafe fn source_pressure_register(s: *mut sd_event_source, enabled: c_int) -> Result {
    let events = if (*s).write_buffer.is_empty() {
        (*s).data.pressure.events | oneshot(enabled)
    } else {
        EPOLLOUT
    };
    let registered = &raw mut (*s).data.pressure.registered;
    source_register(s, registered, (*s).data.pressure.fd, events)
}

unsafe fn source_pressure_unregister(s: *mut sd_event_source) {
    let registered = &raw mut (*s).data.pressure.registered;
    source_unregister(s, registered, (*s).data.pressure.fd);
}

pub(super) unsafe fn source_pressure_add_to_write_list(s: *mut sd_event_source) {
    if !(*s).data.pressure.in_write_list {
        list_prepend!(write_list, &raw mut (*(*s).event).pressure_write_list, s);
        (*s).data.pressure.in_write_list = true;
    }
}

pub(super) unsafe fn source_pressure_remove_from_write_list(s: *mut sd_event_source) {
    if (*s).data.pressure.in_write_list {
        list_remove!(write_list, &raw mut (*(*s).event).pressure_write_list, s);
        (*s).data.pressure.in_write_list = false;
    }
}

#[repr(C)]
pub(super) struct SignalData {
    wakeup: Wakeup,
    pub(super) fd: c_int,
    priority: i64,
    pub(super) sigset: libc::sigset_t,
    /// The source whose signal was read, until it is dispatched.
    pub(super) current: *mut sd_event_source,
}

fn empty_sigset() -> libc::sigset_t {
    let mut ss = MaybeUninit::uninit();
    // SAFETY: sigemptyset() initializes it.
    unsafe {
        libc::sigemptyset(ss.as_mut_ptr());
        ss.assume_init()
    }
}

/// The set with only this signal, which has to be a valid one.
pub(super) fn sigset_of(sig: c_int) -> libc::sigset_t {
    let mut ss = empty_sigset();
    // SAFETY: an initialized set.
    unsafe { libc::sigaddset(&raw mut ss, sig) };
    ss
}

unsafe fn event_free_signal_data(e: *mut sd_event, d: *mut SignalData) {
    (*e).signal_data.remove(&(*d).priority);
    safe_close((*d).fd);
    drop(Box::from_raw(d));
}

unsafe fn signalfd(fd: c_int, sigset: *const libc::sigset_t) -> Result<c_int> {
    Errno::result(libc::signalfd(
        fd,
        sigset,
        libc::SFD_NONBLOCK | libc::SFD_CLOEXEC,
    ))
}

/// Makes the signalfd of the priority that the source of `sig` has receive this signal, too.
pub(super) unsafe fn event_make_signal_data(e: *mut sd_event, sig: c_int) -> Result {
    if event_origin_changed(e) {
        return Err(Errno::ECHILD);
    }
    let s = (*e).signal_sources[sig as usize];
    let priority = if s.is_null() {
        SD_EVENT_PRIORITY_NORMAL
    } else {
        (*s).priority
    };

    let known = (*e).signal_data.get(&priority).copied();
    let d = match known {
        Some(d) if libc::sigismember(&raw const (*d).sigset, sig) > 0 => return Ok(()),
        Some(d) => d,
        None => {
            let d = Box::into_raw(Box::new(SignalData {
                wakeup: Wakeup::SignalData,
                fd: -libc::EBADF,
                priority,
                sigset: empty_sigset(),
                current: ptr::null_mut(),
            }));
            (*e).signal_data.insert(priority, d);
            d
        }
    };

    let r = (|| {
        let mut sigset = (*d).sigset;
        libc::sigaddset(&raw mut sigset, sig);
        let fd = signalfd((*d).fd.max(-1), &raw const sigset)?;
        (*d).sigset = sigset;
        if (*d).fd >= 0 {
            return Ok(());
        }
        (*d).fd = move_above_stdio(fd);
        epoll_add((*e).epoll_fd, (*d).fd, d as u64)
    })();
    if r.is_err() && known.is_none() {
        event_free_signal_data(e, d);
    }
    r
}

/// The other way round. The last signal takes the descriptor with it.
pub(super) unsafe fn event_unmask_signal_data(e: *mut sd_event, d: *mut SignalData, sig: c_int) {
    let sigset = &raw mut (*d).sigset;
    if libc::sigismember(sigset, sig) == 0 {
        return;
    }
    libc::sigdelset(sigset, sig);
    if (1..super::NSIG as c_int).all(|sig| libc::sigismember(sigset, sig) <= 0) {
        event_free_signal_data(e, d);
    } else if !event_origin_changed(e)
        && let Err(error) = signalfd((*d).fd, sigset)
    {
        log_debug!("Failed to unset signal bit, ignoring: {}", error.desc());
    }
}

/// Stops to receive a signal if nobody wants it any more. It may be with the priority that it had, with that of its source, or with the
/// normal one, which is that of `SIGCHLD` for child sources.
pub(super) unsafe fn event_gc_signal_data(e: *mut sd_event, priority: i64, sig: c_int) {
    if sig == libc::SIGCHLD && (*e).n_online_child_sources > 0 {
        return;
    }
    let s = (*e).signal_sources[sig as usize];
    if !s.is_null() && !(*s).is_offline() {
        return;
    }
    let of_source = (!s.is_null()).then(|| (*s).priority);
    for priority in [Some(priority), of_source, Some(SD_EVENT_PRIORITY_NORMAL)] {
        let d = priority.and_then(|p| (*e).signal_data.get(&p).copied());
        if let Some(d) = d {
            event_unmask_signal_data(e, d, sig);
        }
    }
}

/// Has to be called when the order in which sources are dispatched changes.
pub(super) unsafe fn event_source_pp_prioq_reshuffle(s: *mut sd_event_source) {
    let e = (*s).event;
    if (*s).pending {
        (*e).pending.reshuffle(s, &raw const (*s).pending_index);
    }
    if (*s).prepare.is_some() {
        (*e).prepare.reshuffle(s, &raw const (*s).prepare_index);
    }
}

/// Has to be called when the time, the accuracy, the state or the rate limit changes.
pub(super) unsafe fn event_source_time_prioq_reshuffle(s: *mut sd_event_source) {
    let d = if (*s).ratelimited {
        &raw mut (*(*s).event).boottime
    } else if (*s).type_.is_time() {
        clock_data((*s).event, (*s).type_)
    } else {
        return;
    };
    (*d).earliest.reshuffle(s, &raw const (*s).earliest_index);
    (*d).latest.reshuffle(s, &raw const (*s).latest_index);
    (*d).needs_rearm = true;
}

pub(super) unsafe fn event_source_time_prioq_put(s: *mut sd_event_source, d: *mut ClockData) {
    assert!((*s).type_.can_rate_limit(), "a source that never waits");
    (*d).earliest.put(s, &raw mut (*s).earliest_index);
    (*d).latest.put(s, &raw mut (*s).latest_index);
    (*d).needs_rearm = true;
}

unsafe fn event_source_time_prioq_remove(s: *mut sd_event_source, d: *mut ClockData) {
    (*d).earliest.remove(s, &raw const (*s).earliest_index);
    (*d).latest.remove(s, &raw const (*s).latest_index);
    (*s).earliest_index = IDX_NULL;
    (*s).latest_index = IDX_NULL;
    (*d).needs_rearm = true;
}

pub(super) unsafe fn setup_clock_data(
    e: *mut sd_event,
    d: *mut ClockData,
    clock: libc::clockid_t,
) -> Result {
    if (*d).fd >= 0 {
        return Ok(());
    }
    let flags = libc::TFD_NONBLOCK | libc::TFD_CLOEXEC;
    let fd = move_above_stdio(Errno::result(libc::timerfd_create(clock, flags))?);
    epoll_add((*e).epoll_fd, fd, d as u64).inspect_err(|_| {
        safe_close(fd);
    })?;
    (*d).fd = fd;
    Ok(())
}

pub(super) unsafe fn source_new(
    e: *mut sd_event,
    floating: bool,
    type_: Type,
    data: Data,
) -> *mut sd_event_source {
    let s = Box::into_raw(Box::new(sd_event_source {
        wakeup: Wakeup::EventSource,
        n_ref: 1,
        event: e,
        userdata: ptr::null_mut(),
        prepare: None,
        description: None,
        type_,
        enabled: SD_EVENT_OFF,
        pending: false,
        dispatching: false,
        floating,
        exit_on_failure: false,
        ratelimited: false,
        priority: SD_EVENT_PRIORITY_NORMAL,
        pending_index: IDX_NULL,
        prepare_index: IDX_NULL,
        exit_index: IDX_NULL,
        earliest_index: IDX_NULL,
        latest_index: IDX_NULL,
        pending_iteration: 0,
        prepare_iteration: 0,
        destroy_callback: None,
        ratelimit_expire_callback: None,
        rate_limit: RateLimit::new(0, 0),
        sources: Links::NONE,
        by_inode_data: Links::NONE,
        write_list: Links::NONE,
        write_buffer: Vec::new(),
        data,
    }));
    if !floating {
        sd_event_ref(e);
    }
    list_prepend!(sources, &raw mut (*e).sources, s);
    (*e).n_sources += 1;
    s
}

/// Takes the source out of the loop. It may have been the last one that needed it.
pub(super) unsafe fn source_disconnect(s: *mut sd_event_source) {
    let e = (*s).event;
    if e.is_null() {
        return;
    }
    assert!((*e).n_sources > 0, "a source that was not counted");

    match (*s).type_ {
        Type::Io => {
            if (*s).data.io.fd >= 0 {
                source_io_unregister(s);
            }
        }
        Type::Realtime
        | Type::Boottime
        | Type::Monotonic
        | Type::RealtimeAlarm
        | Type::BoottimeAlarm => {
            // Otherwise it is in the queue of another clock, see below.
            if !(*s).ratelimited {
                event_source_time_prioq_remove(s, clock_data(e, (*s).type_));
            }
        }
        Type::Signal => {
            let sig = (*s).data.signal.sig;
            if sig > 0 {
                (*e).signal_sources[sig as usize] = ptr::null_mut();
                event_gc_signal_data(e, (*s).priority, sig);
                if (*s).data.signal.unblock {
                    let ss = sigset_of(sig);
                    let r =
                        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const ss, ptr::null_mut());
                    if r != 0 {
                        let error = Errno::from_raw(r);
                        log_debug!("Failed to unblock signal {sig}, ignoring: {}", error.desc());
                    }
                }
            }
        }
        Type::Child => {
            if event_origin_changed(e) {
                (*s).data.child.process_owned = false;
            }
            let pid = (*s).data.child.pid;
            if pid > 0 {
                if !(*s).is_offline() {
                    assert!(
                        (*e).n_online_child_sources > 0,
                        "a child that was not counted"
                    );
                    (*e).n_online_child_sources -= 1;
                }
                assert!(
                    (*e).child_sources.remove(&pid).is_some(),
                    "an unknown child"
                );
            }
            if (*s).watches_pidfd() {
                source_child_pidfd_unregister(s);
            } else {
                event_gc_signal_data(e, (*s).priority, libc::SIGCHLD);
            }
        }
        Type::Defer => {}
        Type::Post => {
            (*e).post_sources.remove(&s);
        }
        Type::Exit => {
            (*e).exit.remove(s, &raw const (*s).exit_index);
        }
        Type::Inotify => {
            let inode_data = (*s).data.inotify.inode_data;
            if !inode_data.is_null() {
                let inotify_data = (*inode_data).inotify_data;
                list_remove!(by_inode_data, &raw mut (*inode_data).event_sources, s);
                (*s).data.inotify.inode_data = ptr::null_mut();
                if (*s).pending {
                    assert!(
                        (*inotify_data).n_pending > 0,
                        "an event that was not counted"
                    );
                    (*inotify_data).n_pending -= 1;
                }
                // The mask of the watch stays as it is if others watch the same inode: changing it would need the inode, which we
                // have no descriptor for any more. What nobody wants is ignored when it arrives.
                event_gc_inode_data(e, inode_data);
            }
        }
        Type::MemoryPressure | Type::CpuPressure | Type::IoPressure => {
            source_pressure_remove_from_write_list(s);
            source_pressure_unregister(s);
        }
    }

    if (*s).pending {
        (*e).pending.remove(s, &raw const (*s).pending_index);
    }
    if (*s).prepare.is_some() {
        (*e).prepare.remove(s, &raw const (*s).prepare_index);
    }
    if (*s).ratelimited {
        event_source_time_prioq_remove(s, &raw mut (*e).boottime);
    }

    (*s).event = ptr::null_mut();
    list_remove!(sources, &raw mut (*e).sources, s);
    (*e).n_sources -= 1;
    if !(*s).floating {
        sd_event_unref(e);
    }
}

pub(super) unsafe fn waitid_pidfd(
    pidfd: c_int,
    si: *mut libc::siginfo_t,
    options: c_int,
) -> Result {
    let pidfd = pidfd.cast_unsigned();
    Errno::result(libc::waitid(libc::P_PIDFD, pidfd, si, options)).map(drop)
}

pub(super) unsafe fn pidfd_send_signal(
    pidfd: c_int,
    sig: c_int,
    si: *mut libc::siginfo_t,
    flags: u32,
) -> Result {
    let r = libc::syscall(libc::SYS_pidfd_send_signal, pidfd, sig, si, flags);
    Errno::result(r).map(drop)
}

pub(super) unsafe fn source_free(s: *mut sd_event_source) {
    source_disconnect(s);

    match (*s).type_ {
        Type::Io if (*s).data.io.owned => {
            safe_close((*s).data.io.fd);
        }
        Type::Child => {
            let child = &raw const (*s).data.child;
            if (*child).process_owned {
                assert!((*child).pid > 0, "a process without a number");
                if !(*child).exited {
                    let r = pidfd_send_signal((*child).pidfd, libc::SIGKILL, ptr::null_mut(), 0);
                    if let Err(e) = r
                        && e != Errno::ESRCH
                    {
                        let pid = (*child).pid;
                        log_debug!("Failed to kill process {pid}, ignoring: {}", e.desc());
                    }
                }
                if !(*child).waited {
                    let mut si = MaybeUninit::zeroed();
                    let _ = waitid_pidfd((*child).pidfd, si.as_mut_ptr(), libc::WEXITED);
                }
            }
            if (*child).pidfd_owned {
                safe_close((*child).pidfd);
            }
        }
        type_ if type_.is_pressure() => {
            safe_close((*s).data.pressure.fd);
        }
        _ => {}
    }

    if let Some(destroy) = (*s).destroy_callback {
        destroy((*s).userdata);
    }
    drop(Box::from_raw(s));
}

/// Whether this changed anything.
pub(super) unsafe fn source_set_pending(s: *mut sd_event_source, b: bool) -> bool {
    assert!((*s).type_ != Type::Exit, "exit sources are never pending");
    if (*s).pending == b {
        return false;
    }
    let e = (*s).event;
    (*s).pending = b;
    if b {
        (*s).pending_iteration = (*e).iteration;
        (*e).pending.put(s, &raw mut (*s).pending_index);
    } else {
        let removed = (*e).pending.remove(s, &raw const (*s).pending_index);
        assert!(removed, "a pending source that is not in the queue");
    }

    if (*s).type_.is_time() {
        event_source_time_prioq_reshuffle(s);
    }
    if (*s).type_ == Type::Signal
        && !b
        && let Some(&d) = (*e).signal_data.get(&(*s).priority)
        && (*d).current == s
    {
        (*d).current = ptr::null_mut();
    }
    if (*s).type_ == Type::Inotify {
        let inotify_data = (*(*s).data.inotify.inode_data).inotify_data;
        if b {
            (*inotify_data).n_pending += 1;
        } else {
            assert!(
                (*inotify_data).n_pending > 0,
                "an event that was not counted"
            );
            (*inotify_data).n_pending -= 1;
        }
    }
    true
}

/// Defer and exit sources are always pending, no matter whether they are on.
fn keeps_pending(type_: Type) -> bool {
    matches!(type_, Type::Defer | Type::Exit)
}

unsafe fn event_source_offline(s: *mut sd_event_source, enabled: c_int, ratelimited: bool) {
    if (*s).enabled != SD_EVENT_OFF && enabled == SD_EVENT_OFF && !keeps_pending((*s).type_) {
        source_set_pending(s, false);
    }
    let was_offline = (*s).is_offline();
    (*s).enabled = enabled;
    (*s).ratelimited = ratelimited;

    let e = (*s).event;
    match (*s).type_ {
        Type::Io => source_io_unregister(s),
        Type::Signal => event_gc_signal_data(e, (*s).priority, (*s).data.signal.sig),
        Type::Child => {
            if !was_offline {
                assert!(
                    (*e).n_online_child_sources > 0,
                    "a child that was not counted"
                );
                (*e).n_online_child_sources -= 1;
            }
            if (*s).watches_pidfd() {
                source_child_pidfd_unregister(s);
            } else {
                event_gc_signal_data(e, (*s).priority, libc::SIGCHLD);
            }
        }
        Type::Exit => (*e).exit.reshuffle(s, &raw const (*s).exit_index),
        Type::MemoryPressure | Type::CpuPressure | Type::IoPressure => {
            source_pressure_unregister(s)
        }
        _ => {}
    }
    event_source_time_prioq_reshuffle(s);
}

unsafe fn event_source_online(
    s: *mut sd_event_source,
    enabled: c_int,
    ratelimited: bool,
) -> Result {
    if (*s).enabled == SD_EVENT_OFF && enabled != SD_EVENT_OFF && !keeps_pending((*s).type_) {
        source_set_pending(s, false);
    }
    if enabled == SD_EVENT_OFF || ratelimited {
        (*s).enabled = enabled;
        (*s).ratelimited = ratelimited;
        return Ok(());
    }
    let was_online = !(*s).is_offline();

    let e = (*s).event;
    match (*s).type_ {
        Type::Io => source_io_register(s, enabled, (*s).data.io.events)?,
        Type::Signal => {
            let sig = (*s).data.signal.sig;
            event_make_signal_data(e, sig)
                .inspect_err(|_| event_gc_signal_data(e, (*s).priority, sig))?;
        }
        Type::Child => {
            if (*s).watches_pidfd() {
                source_child_pidfd_register(s, enabled)?;
            } else {
                event_make_signal_data(e, libc::SIGCHLD)
                    .inspect_err(|_| event_gc_signal_data(e, (*s).priority, libc::SIGCHLD))?;
            }
            if !was_online {
                (*e).n_online_child_sources += 1;
            }
        }
        // There are no events before the buffer was written, and epoll would report an error.
        Type::MemoryPressure | Type::CpuPressure | Type::IoPressure
            if (*s).write_buffer.is_empty() =>
        {
            source_pressure_register(s, enabled)?;
        }
        _ => {}
    }

    (*s).enabled = enabled;
    (*s).ratelimited = ratelimited;
    if (*s).type_ == Type::Exit {
        (*e).exit.reshuffle(s, &raw const (*s).exit_index);
    }
    event_source_time_prioq_reshuffle(s);
    Ok(())
}

/// `sd_event_source_set_enabled()` for a source whose loop is not finished.
pub(super) unsafe fn source_set_enabled(s: *mut sd_event_source, enabled: c_int) -> Result {
    if (*s).enabled == enabled {
        return Ok(());
    }
    if enabled == SD_EVENT_OFF {
        event_source_offline(s, enabled, (*s).ratelimited);
    } else {
        event_source_online(s, enabled, (*s).ratelimited)?;
    }
    event_source_pp_prioq_reshuffle(s);
    Ok(())
}

/// Until the end of the interval it is treated like a timer of `CLOCK_BOOTTIME`.
pub(super) unsafe fn event_source_enter_ratelimited(s: *mut sd_event_source) -> Result {
    if (*s).ratelimited {
        return Ok(());
    }
    let e = (*s).event;
    let boottime = &raw mut (*e).boottime;
    setup_clock_data(e, boottime, libc::CLOCK_BOOTTIME)?;
    if (*s).type_.is_time() {
        event_source_time_prioq_remove(s, clock_data(e, (*s).type_));
    }
    event_source_time_prioq_put(s, boottime);
    event_source_offline(s, (*s).enabled, true);
    event_source_pp_prioq_reshuffle(s);
    log_debug!(
        "Event source {s:p} ({}) entered rate limit state.",
        (*s).describe()
    );
    Ok(())
}

/// Whether the callback for this was called. It may have freed the source.
pub(super) unsafe fn event_source_leave_ratelimit(
    s: *mut sd_event_source,
    run_callback: bool,
) -> Result<bool> {
    if !(*s).ratelimited {
        return Ok(false);
    }
    let e = (*s).event;
    let boottime = &raw mut (*e).boottime;
    event_source_time_prioq_remove(s, boottime);
    let own = clock_data(e, (*s).type_);
    if !own.is_null() {
        event_source_time_prioq_put(s, own);
    }
    if let Err(error) = event_source_online(s, (*s).enabled, false) {
        // Back to where it was. Maybe it works in the next iteration.
        if !own.is_null() {
            event_source_time_prioq_remove(s, own);
        }
        event_source_time_prioq_put(s, boottime);
        return Err(error);
    }

    event_source_pp_prioq_reshuffle(s);
    (*s).rate_limit.reset();
    log_debug!(
        "Event source {s:p} ({}) left rate limit state.",
        (*s).describe()
    );

    let Some(callback) = (*s).ratelimit_expire_callback.filter(|_| run_callback) else {
        return Ok(false);
    };
    (*s).dispatching = true;
    let r = callback(s, (*s).userdata);
    (*s).dispatching = false;
    source_finish(
        s,
        e,
        (*s).type_,
        r,
        "Ratelimit expiry callback of event source",
    );
    Ok(true)
}

/// After a callback: an error turns the source off, or ends the loop, and a source without references is freed now.
pub(super) unsafe fn source_finish(
    s: *mut sd_event_source,
    e: *mut sd_event,
    type_: Type,
    r: c_int,
    what: &str,
) {
    if r < 0 {
        log_debug!(
            "{what} {} (type {}) returned error, {}: {}",
            (*s).describe(),
            type_.as_str(),
            if (*s).exit_on_failure {
                "exiting"
            } else {
                "disabling"
            },
            Errno::from_raw(-r).desc()
        );
        if (*s).exit_on_failure {
            super::sd_event_exit(e, r);
        }
    }
    if (*s).n_ref == 0 {
        source_free(s);
    } else if r < 0 {
        let r = super::sd_event_source_set_enabled(s, SD_EVENT_OFF);
        assert!(r >= 0, "a source cannot be turned off");
    }
}
