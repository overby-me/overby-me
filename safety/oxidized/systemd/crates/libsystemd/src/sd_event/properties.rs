//! `sd_event_source_*()`

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

use sd_basic::signal_util::signal_valid;
use sd_basic::time::{RateLimit, USEC_INFINITY, usec_add};
use sd_basic::{Errno, Result, log_debug};

use super::add::{EVENT_DEFAULT_ACCURACY_USEC, IO_EVENTS};
use super::inotify::source_set_inotify_priority;
use super::source::{
    event_make_signal_data, event_source_leave_ratelimit, event_source_pp_prioq_reshuffle,
    event_source_time_prioq_reshuffle, event_unmask_signal_data, pidfd_send_signal,
    source_disconnect, source_free, source_io_register, source_set_enabled, source_set_pending,
};
use super::{
    SD_EVENT_FINISHED, SD_EVENT_OFF, SD_EVENT_ON, SD_EVENT_ONESHOT, Type, assert_not_finished,
    assert_origin, event_origin_changed, sd_event, sd_event_destroy_t, sd_event_handler_t,
    sd_event_now, sd_event_ref, sd_event_source, sd_event_unref,
};
use crate::ffi::{IntoC, assert_return, neg, put};

const EPOLLET: u32 = libc::EPOLLET as u32;

macro_rules! assert_source {
    ($s:expr) => {
        assert_return!(!$s.is_null(), neg(Errno::EINVAL))
    };
}

macro_rules! assert_type {
    ($s:expr, $type:ident) => {
        assert_return!((*$s).type_ == Type::$type, neg(Errno::EDOM))
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_ref(s: *mut sd_event_source) -> *mut sd_event_source {
    if !s.is_null() {
        assert!((*s).n_ref > 0, "a reference to a freed event source");
        (*s).n_ref += 1;
    }
    s
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_unref(s: *mut sd_event_source) -> *mut sd_event_source {
    if !s.is_null() {
        assert!((*s).n_ref > 0, "a reference to a freed event source");
        (*s).n_ref -= 1;
        if (*s).n_ref == 0 {
            // While its callback runs the source stays there, but out of epoll, so that the callback can close the descriptor.
            if (*s).dispatching {
                source_disconnect(s);
            } else {
                source_free(s);
            }
        }
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_disable_unref(
    s: *mut sd_event_source,
) -> *mut sd_event_source {
    let r = sd_event_source_set_enabled(s, SD_EVENT_OFF);
    if r < 0 {
        log_debug!(
            "Failed to disable event source {s:p} ({}): {}",
            (*s).describe(),
            Errno::from_raw(-r).desc()
        );
    }
    sd_event_source_unref(s)
}

/// 1 if that changed the description.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_description(
    s: *mut sd_event_source,
    description: *const c_char,
) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    let new = (!description.is_null()).then(|| CStr::from_ptr(description));
    if new == (*s).description.as_deref() {
        return 0;
    }
    // The new one may be a part of the old one, so that has to be freed last.
    let new = new.map(CStr::to_owned);
    drop(std::mem::replace(&mut (*s).description, new));
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_description(
    s: *mut sd_event_source,
    ret: *mut *const c_char,
) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    let Some(description) = &(*s).description else {
        return neg(Errno::ENXIO);
    };
    ret.write(description.as_ptr());
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_event(s: *mut sd_event_source) -> *mut sd_event {
    assert_return!(!s.is_null(), ptr::null_mut());
    assert_return!(!event_origin_changed((*s).event), ptr::null_mut());
    (*s).event
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_userdata(s: *mut sd_event_source) -> *mut c_void {
    assert_return!(!s.is_null(), ptr::null_mut());
    assert_return!(!event_origin_changed((*s).event), ptr::null_mut());
    (*s).userdata
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_userdata(
    s: *mut sd_event_source,
    userdata: *mut c_void,
) -> *mut c_void {
    assert_return!(!s.is_null(), ptr::null_mut());
    assert_return!(!event_origin_changed((*s).event), ptr::null_mut());
    std::mem::replace(&mut (*s).userdata, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_pending(s: *mut sd_event_source) -> c_int {
    assert_source!(s);
    assert_return!((*s).type_ != Type::Exit, neg(Errno::EDOM));
    assert_not_finished!((*s).event);
    assert_origin!((*s).event);
    (*s).pending.into()
}

/// Something that only sources of one type have, returned as it is.
macro_rules! get {
    ($($name:ident: $type:ident = $($part:ident).+;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(s: *mut sd_event_source) -> c_int {
            assert_source!(s);
            assert_type!(s, $type);
            assert_origin!((*s).event);
            (*s).data.$($part).+.into()
        }
    )*};
}

get! {
    sd_event_source_get_io_fd: Io = io.fd;
    sd_event_source_get_io_fd_own: Io = io.owned;
    sd_event_source_get_signal: Signal = signal.sig;
    sd_event_source_get_child_pidfd: Child = child.pidfd;
    sd_event_source_get_child_pidfd_own: Child = child.pidfd_owned;
    sd_event_source_get_child_process_own: Child = child.process_owned;
}

/// Likewise, written to where the caller wants it.
macro_rules! get_into {
    ($($name:ident: $type:ident = $($part:ident).+: $t:ty;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(s: *mut sd_event_source, ret: *mut $t) -> c_int {
            assert_source!(s);
            assert_return!(!ret.is_null(), neg(Errno::EINVAL));
            assert_type!(s, $type);
            assert_origin!((*s).event);
            ret.write((*s).data.$($part).+);
            0
        }
    )*};
}

get_into! {
    sd_event_source_get_io_events: Io = io.events: u32;
    sd_event_source_get_child_pid: Child = child.pid: libc::pid_t;
    sd_event_source_get_inotify_mask: Inotify = inotify.mask: u32;
}

macro_rules! set_own {
    ($($name:ident: $type:ident = $($part:ident).+;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(s: *mut sd_event_source, own: c_int) -> c_int {
            assert_source!(s);
            assert_type!(s, $type);
            assert_origin!((*s).event);
            (*s).data.$($part).+ = own != 0;
            0
        }
    )*};
}

set_own! {
    sd_event_source_set_io_fd_own: Io = io.owned;
    sd_event_source_set_child_pidfd_own: Child = child.pidfd_owned;
    sd_event_source_set_child_process_own: Child = child.process_owned;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_io_fd(s: *mut sd_event_source, fd: c_int) -> c_int {
    assert_source!(s);
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_type!(s, Io);
    assert_origin!((*s).event);

    let saved_fd = (*s).data.io.fd;
    if saved_fd == fd {
        return 0;
    }
    (*s).data.io.fd = fd;
    if (*s).data.io.registered {
        (*s).data.io.registered = false;
        if let Err(error) = source_io_register(s, (*s).enabled, (*s).data.io.events) {
            (*s).data.io.fd = saved_fd;
            (*s).data.io.registered = true;
            return neg(error);
        }
        // It may be closed already.
        let epoll_fd = (*(*s).event).epoll_fd;
        libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_DEL, saved_fd, ptr::null_mut());
    }
    if (*s).data.io.owned {
        super::safe_close(saved_fd);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_io_events(
    s: *mut sd_event_source,
    events: u32,
) -> c_int {
    assert_source!(s);
    assert_type!(s, Io);
    assert_return!(events & !IO_EVENTS == 0, neg(Errno::EINVAL));
    assert_not_finished!((*s).event);
    assert_origin!((*s).event);

    // With edges, setting the same again means to start over.
    if (*s).data.io.events == events && events & EPOLLET == 0 {
        return 0;
    }
    source_set_pending(s, false);
    if !(*s).is_offline()
        && let Err(error) = source_io_register(s, (*s).enabled, events)
    {
        return neg(error);
    }
    (*s).data.io.events = events;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_io_revents(
    s: *mut sd_event_source,
    ret: *mut u32,
) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_type!(s, Io);
    assert_origin!((*s).event);
    if !(*s).pending {
        return neg(Errno::ENODATA);
    }
    ret.write((*s).data.io.revents);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_priority(
    s: *mut sd_event_source,
    ret: *mut i64,
) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_origin!((*s).event);
    ret.write((*s).priority);
    0
}

unsafe fn set_priority(s: *mut sd_event_source, priority: i64) -> Result {
    let e = (*s).event;
    match (*s).type_ {
        Type::Inotify => source_set_inotify_priority(s, priority)?,
        Type::Signal if !(*s).is_offline() => {
            let old_priority = (*s).priority;
            let old = (*e).signal_data.get(&old_priority).copied();
            let Some(old) = old else {
                return Err(Errno::ENOENT);
            };
            let sig = (*s).data.signal.sig;
            (*s).priority = priority;
            event_make_signal_data(e, sig).inspect_err(|_| (*s).priority = old_priority)?;
            event_unmask_signal_data(e, old, sig);
        }
        _ => (*s).priority = priority,
    }
    event_source_pp_prioq_reshuffle(s);
    if (*s).type_ == Type::Exit {
        (*e).exit.reshuffle(s, &raw const (*s).exit_index);
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_priority(
    s: *mut sd_event_source,
    priority: i64,
) -> c_int {
    assert_source!(s);
    assert_not_finished!((*s).event);
    assert_origin!((*s).event);
    if (*s).priority == priority {
        return 0;
    }
    set_priority(s, priority).into_c()
}

/// Without a source and `ret` this is a way to ask whether there is one that is on.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_enabled(
    s: *mut sd_event_source,
    ret: *mut c_int,
) -> c_int {
    if s.is_null() && ret.is_null() {
        return 0;
    }
    assert_source!(s);
    assert_origin!((*s).event);
    put(ret, (*s).enabled);
    ((*s).enabled != SD_EVENT_OFF).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_enabled(
    s: *mut sd_event_source,
    enabled: c_int,
) -> c_int {
    assert_return!(
        matches!(enabled, SD_EVENT_OFF | SD_EVENT_ON | SD_EVENT_ONESHOT),
        neg(Errno::EINVAL)
    );
    if enabled == SD_EVENT_OFF && s.is_null() {
        return 0;
    }
    assert_source!(s);
    assert_origin!((*s).event);
    if (*(*s).event).state == SD_EVENT_FINISHED {
        return if enabled == SD_EVENT_OFF {
            0
        } else {
            neg(Errno::ESTALE)
        };
    }
    source_set_enabled(s, enabled).into_c()
}

macro_rules! assert_time {
    ($s:expr) => {
        assert_return!((*$s).type_.is_time(), neg(Errno::EDOM))
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_time(s: *mut sd_event_source, ret: *mut u64) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_time!(s);
    assert_origin!((*s).event);
    ret.write((*s).data.time.next);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_time(s: *mut sd_event_source, usec: u64) -> c_int {
    assert_source!(s);
    assert_time!(s);
    assert_not_finished!((*s).event);
    assert_origin!((*s).event);
    source_set_pending(s, false);
    (*s).data.time.next = usec;
    event_source_time_prioq_reshuffle(s);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_time_relative(
    s: *mut sd_event_source,
    usec: u64,
) -> c_int {
    assert_source!(s);
    assert_time!(s);
    assert_origin!((*s).event);
    if usec == USEC_INFINITY {
        return sd_event_source_set_time(s, USEC_INFINITY);
    }
    let mut t = 0;
    let r = sd_event_now((*s).event, (*s).type_.clock(), &raw mut t);
    if r < 0 {
        return r;
    }
    match usec_add(t, usec) {
        USEC_INFINITY => neg(Errno::EOVERFLOW),
        usec => sd_event_source_set_time(s, usec),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_time_accuracy(
    s: *mut sd_event_source,
    ret: *mut u64,
) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_time!(s);
    assert_origin!((*s).event);
    ret.write((*s).data.time.accuracy);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_time_accuracy(
    s: *mut sd_event_source,
    usec: u64,
) -> c_int {
    assert_source!(s);
    assert_return!(usec != u64::MAX, neg(Errno::EINVAL));
    assert_time!(s);
    assert_not_finished!((*s).event);
    assert_origin!((*s).event);
    source_set_pending(s, false);
    (*s).data.time.accuracy = if usec == 0 {
        EVENT_DEFAULT_ACCURACY_USEC
    } else {
        usec
    };
    event_source_time_prioq_reshuffle(s);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_time_clock(
    s: *mut sd_event_source,
    ret: *mut libc::clockid_t,
) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_time!(s);
    assert_origin!((*s).event);
    ret.write((*s).type_.clock());
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_send_child_signal(
    s: *mut sd_event_source,
    sig: c_int,
    si: *const libc::siginfo_t,
    flags: c_uint,
) -> c_int {
    assert_source!(s);
    assert_type!(s, Child);
    assert_origin!((*s).event);
    assert_return!(signal_valid(sig), neg(Errno::EINVAL));
    if (*s).data.child.exited {
        return neg(Errno::ESRCH);
    }
    // The kernel's interface may change it.
    let mut copy = (!si.is_null()).then(|| si.read());
    let si = copy.as_mut().map_or(ptr::null_mut(), ptr::from_mut);
    pidfd_send_signal((*s).data.child.pidfd, sig, si, flags).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_inotify_path(
    s: *mut sd_event_source,
    ret: *mut *const c_char,
) -> c_int {
    assert_source!(s);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_type!(s, Inotify);
    assert_origin!((*s).event);
    let inode_data = (*s).data.inotify.inode_data;
    if inode_data.is_null() {
        return neg(Errno::ESTALE);
    }
    let path: &Option<CString> = &(*inode_data).path;
    let Some(path) = path else {
        return neg(Errno::ENOSYS);
    };
    ret.write(path.as_ptr());
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_prepare(
    s: *mut sd_event_source,
    callback: sd_event_handler_t,
) -> c_int {
    assert_source!(s);
    assert_return!((*s).type_ != Type::Exit, neg(Errno::EDOM));
    assert_not_finished!((*s).event);
    assert_origin!((*s).event);

    let e = (*s).event;
    let had = (*s).prepare.is_some();
    (*s).prepare = callback;
    if callback.is_some() && !had {
        (*e).prepare.put(s, &raw mut (*s).prepare_index);
    } else if callback.is_none() && had {
        (*e).prepare.remove(s, &raw const (*s).prepare_index);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_destroy_callback(
    s: *mut sd_event_source,
    callback: sd_event_destroy_t,
) -> c_int {
    assert_source!(s);
    assert_return!(!(*s).event.is_null(), neg(Errno::EINVAL));
    assert_origin!((*s).event);
    (*s).destroy_callback = callback;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_destroy_callback(
    s: *mut sd_event_source,
    ret: *mut sd_event_destroy_t,
) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    put(ret, (*s).destroy_callback);
    (*s).destroy_callback.is_some().into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_floating(s: *mut sd_event_source) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    (*s).floating.into()
}

/// The reference between the source and the loop changes its direction.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_floating(s: *mut sd_event_source, b: c_int) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    let b = b != 0;
    if (*s).floating == b {
        return 0;
    }
    (*s).floating = b;
    if b {
        sd_event_source_ref(s);
        sd_event_unref((*s).event);
    } else {
        sd_event_ref((*s).event);
        sd_event_source_unref(s);
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_exit_on_failure(s: *mut sd_event_source) -> c_int {
    assert_source!(s);
    assert_return!((*s).type_ != Type::Exit, neg(Errno::EDOM));
    assert_origin!((*s).event);
    (*s).exit_on_failure.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_exit_on_failure(
    s: *mut sd_event_source,
    b: c_int,
) -> c_int {
    assert_source!(s);
    assert_return!((*s).type_ != Type::Exit, neg(Errno::EDOM));
    assert_origin!((*s).event);
    let b = b != 0;
    let changed = (*s).exit_on_failure != b;
    (*s).exit_on_failure = b;
    changed.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_ratelimit(
    s: *mut sd_event_source,
    interval_usec: u64,
    burst: c_uint,
) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    assert_return!((*s).type_.can_rate_limit(), neg(Errno::EDOM));
    if let Err(error) = event_source_leave_ratelimit(s, false) {
        return neg(error);
    }
    (*s).rate_limit = RateLimit::new(interval_usec, burst);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_set_ratelimit_expire_callback(
    s: *mut sd_event_source,
    callback: sd_event_handler_t,
) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    (*s).ratelimit_expire_callback = callback;
    0
}

unsafe fn has_ratelimit(s: *mut sd_event_source) -> bool {
    let interval = (*s).rate_limit.interval;
    let burst = (*s).rate_limit.burst;
    interval > 0 && burst > 0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_get_ratelimit(
    s: *mut sd_event_source,
    ret_interval_usec: *mut u64,
    ret_burst: *mut c_uint,
) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    if !(*s).type_.can_rate_limit() {
        return neg(Errno::EDOM);
    }
    if !has_ratelimit(s) {
        return neg(Errno::ENOEXEC);
    }
    put(ret_interval_usec, (*s).rate_limit.interval);
    put(ret_burst, (*s).rate_limit.burst);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_is_ratelimited(s: *mut sd_event_source) -> c_int {
    assert_source!(s);
    assert_origin!((*s).event);
    ((*s).type_.can_rate_limit() && has_ratelimit(s) && (*s).ratelimited).into()
}

/// 1 if the source was rate limited.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_source_leave_ratelimit(s: *mut sd_event_source) -> c_int {
    assert_source!(s);
    if !(*s).type_.can_rate_limit() || !has_ratelimit(s) || !(*s).ratelimited {
        return 0;
    }
    event_source_leave_ratelimit(s, false)
        .map(|_called| true)
        .into_c()
}

/// Changes what will be written, `<type> <threshold> <window>` with a NUL byte. 1 if it is something else than before.
unsafe fn set_pressure(
    s: *mut sd_event_source,
    change: impl FnOnce(&[u8], &[u8]) -> Vec<u8>,
) -> Result<bool> {
    // Whoever has told us how to watch does not want it to be changed.
    if (*s).data.pressure.locked {
        return Err(Errno::EBUSY);
    }
    let buffer = &mut (*s).write_buffer;
    let space = buffer.iter().position(|c| *c == b' ');
    let (type_, rest) = buffer.split_at(space.ok_or(Errno::EINVAL)?);
    if !matches!(type_, b"some" | b"full") {
        return Err(Errno::EINVAL);
    }
    let new = change(type_, rest);
    let changed = *buffer != new;
    *buffer = new;
    Ok(changed)
}

macro_rules! pressure {
    ($($set_type:ident $set_period:ident: $type:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $set_type(s: *mut sd_event_source, ty: *const c_char) -> c_int {
            assert_source!(s);
            assert_type!(s, $type);
            assert_return!(!ty.is_null(), neg(Errno::EINVAL));
            assert_origin!((*s).event);
            let ty = CStr::from_ptr(ty).to_bytes();
            if !matches!(ty, b"some" | b"full") {
                return neg(Errno::EINVAL);
            }
            set_pressure(s, |_, rest| [ty, rest].concat()).into_c()
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $set_period(
            s: *mut sd_event_source,
            threshold_usec: u64,
            window_usec: u64,
        ) -> c_int {
            assert_source!(s);
            assert_type!(s, $type);
            assert_origin!((*s).event);
            if [threshold_usec, window_usec].iter().any(|t| matches!(*t, 0 | u64::MAX)) {
                return neg(Errno::ERANGE);
            }
            if threshold_usec > window_usec {
                return neg(Errno::EINVAL);
            }
            let period = format!(" {threshold_usec} {window_usec}\0");
            set_pressure(s, |ty, _| [ty, period.as_bytes()].concat()).into_c()
        }
    )*};
}

pressure! {
    sd_event_source_set_memory_pressure_type sd_event_source_set_memory_pressure_period: MemoryPressure;
    sd_event_source_set_cpu_pressure_type sd_event_source_set_cpu_pressure_period: CpuPressure;
    sd_event_source_set_io_pressure_type sd_event_source_set_io_pressure_period: IoPressure;
}
