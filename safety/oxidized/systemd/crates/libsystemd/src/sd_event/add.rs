//! `sd_event_add_*()`

use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::os::fd::IntoRawFd;
use std::ptr;

use ::sd_event::pressure::PressureWatch;
use sd_basic::common_signal::trim_memory;
use sd_basic::fd_util::borrow_fd;
use sd_basic::pidfd_util::{pidfd_get_pid, pidfd_open};
use sd_basic::signal_util::{
    autoreaping_enabled, signal_is_blocked, signal_to_string, signal_valid,
};
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, Usec, clock_supported};
use sd_basic::{Errno, Result};

use super::inotify::{open_path, source_watch};
use super::source::{
    event_make_signal_data, event_source_time_prioq_put, setup_clock_data, sigset_of,
    source_child_pidfd_register, source_free, source_io_register, source_new,
    source_pressure_add_to_write_list, source_pressure_register, source_set_pending,
};
use super::{
    Child, Data, Inotify, Io, Pressure, SD_EVENT_ON, SD_EVENT_ONESHOT, SD_EVENT_SIGNAL_PROCMASK,
    Signal, Time, Type, assert_not_finished, assert_origin, clock_data, resolve, sd_event,
    sd_event_child_handler_t, sd_event_exit, sd_event_handler_t, sd_event_inotify_handler_t,
    sd_event_io_handler_t, sd_event_now, sd_event_signal_handler_t, sd_event_source,
    sd_event_source_get_event, sd_event_source_set_description, sd_event_time_handler_t,
};
use crate::ffi::{IntoC, assert_return, neg};

pub(super) const EVENT_DEFAULT_ACCURACY_USEC: Usec = 250 * USEC_PER_MSEC;

/// What may be asked for in `sd_event_add_io()`.
pub(super) const IO_EVENTS: u32 = (libc::EPOLLIN
    | libc::EPOLLOUT
    | libc::EPOLLRDHUP
    | libc::EPOLLPRI
    | libc::EPOLLERR
    | libc::EPOLLHUP
    | libc::EPOLLET) as u32;

/// Frees a source that could not be completed.
struct NewSource(*mut sd_event_source);

impl NewSource {
    /// Without `ret` the loop has the only reference.
    unsafe fn new(
        e: *mut sd_event,
        ret: *mut *mut sd_event_source,
        type_: Type,
        data: Data,
        userdata: *mut c_void,
        enabled: c_int,
    ) -> Self {
        let s = source_new(e, ret.is_null(), type_, data);
        (*s).userdata = userdata;
        (*s).enabled = enabled;
        Self(s)
    }

    unsafe fn give(self, ret: *mut *mut sd_event_source) {
        crate::ffi::put(ret, ManuallyDrop::new(self).0);
    }
}

impl Drop for NewSource {
    fn drop(&mut self) {
        // SAFETY: nobody else knows this source yet.
        unsafe { source_free(self.0) };
    }
}

/// What a source does without a callback: the loop ends, with the number that is in place of the pointer.
unsafe fn exit(s: *mut sd_event_source, userdata: *mut c_void) -> c_int {
    sd_event_exit(sd_event_source_get_event(s), userdata.addr() as c_int)
}

unsafe extern "C" fn generic_exit_callback(
    s: *mut sd_event_source,
    userdata: *mut c_void,
) -> c_int {
    exit(s, userdata)
}

unsafe extern "C" fn io_exit_callback(
    s: *mut sd_event_source,
    _fd: c_int,
    _revents: u32,
    userdata: *mut c_void,
) -> c_int {
    exit(s, userdata)
}

unsafe extern "C" fn time_exit_callback(
    s: *mut sd_event_source,
    _usec: u64,
    userdata: *mut c_void,
) -> c_int {
    exit(s, userdata)
}

unsafe extern "C" fn signal_exit_callback(
    s: *mut sd_event_source,
    _si: *const libc::signalfd_siginfo,
    userdata: *mut c_void,
) -> c_int {
    exit(s, userdata)
}

unsafe extern "C" fn child_exit_callback(
    s: *mut sd_event_source,
    _si: *const libc::siginfo_t,
    userdata: *mut c_void,
) -> c_int {
    exit(s, userdata)
}

unsafe extern "C" fn inotify_exit_callback(
    s: *mut sd_event_source,
    _event: *const libc::inotify_event,
    userdata: *mut c_void,
) -> c_int {
    exit(s, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_io(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    fd: c_int,
    events: u32,
    callback: sd_event_io_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_return!(events & !IO_EVENTS == 0, neg(Errno::EINVAL));
    assert_not_finished!(e);
    assert_origin!(e);

    let io = Io {
        callback: callback.or(Some(io_exit_callback)),
        fd,
        events,
        revents: 0,
        registered: false,
        owned: false,
    };
    let s = NewSource::new(e, ret, Type::Io, Data { io }, userdata, SD_EVENT_ON);
    source_io_register(s.0, SD_EVENT_ON, events)
        .map(|()| s.give(ret))
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_time(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    clock: libc::clockid_t,
    usec: u64,
    accuracy: u64,
    callback: sd_event_time_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_return!(accuracy != u64::MAX, neg(Errno::EINVAL));
    assert_not_finished!(e);
    assert_origin!(e);

    let Some(type_) = Type::from_clock(clock).filter(|_| clock_supported(clock)) else {
        return neg(Errno::EOPNOTSUPP);
    };
    let d = clock_data(e, type_);
    if let Err(error) = setup_clock_data(e, d, clock) {
        return neg(error);
    }
    let time = Time {
        callback: callback.or(Some(time_exit_callback)),
        next: usec,
        accuracy: if accuracy == 0 {
            EVENT_DEFAULT_ACCURACY_USEC
        } else {
            accuracy
        },
    };
    let s = NewSource::new(e, ret, type_, Data { time }, userdata, SD_EVENT_ONESHOT);
    event_source_time_prioq_put(s.0, d);
    s.give(ret);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_time_relative(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    clock: libc::clockid_t,
    usec: u64,
    accuracy: u64,
    callback: sd_event_time_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let mut t = 0;
    let r = sd_event_now(e, clock, &raw mut t);
    if r < 0 {
        return r;
    }
    if usec >= USEC_INFINITY - t {
        return neg(Errno::EOVERFLOW);
    }
    sd_event_add_time(e, ret, clock, t + usec, accuracy, callback, userdata)
}

/// Whether the signal was not blocked before.
unsafe fn block_signal(sig: c_int) -> Result<bool> {
    let (new, mut old) = (sigset_of(sig), MaybeUninit::uninit());
    let r = libc::pthread_sigmask(libc::SIG_BLOCK, &raw const new, old.as_mut_ptr());
    if r != 0 {
        return Err(Errno::from_raw(r));
    }
    Ok(libc::sigismember(old.as_ptr(), sig) == 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_signal(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    sig: c_int,
    callback: sd_event_signal_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_not_finished!(e);
    assert_origin!(e);

    let block_it = sig & SD_EVENT_SIGNAL_PROCMASK != 0;
    let sig = sig & !SD_EVENT_SIGNAL_PROCMASK;
    assert_return!(signal_valid(sig), neg(Errno::EINVAL));
    if !block_it {
        match signal_is_blocked(sig) {
            Ok(true) => {}
            Ok(false) => return neg(Errno::EBUSY),
            Err(error) => return neg(error),
        }
    }
    if !(*e).signal_sources[sig as usize].is_null() {
        return neg(Errno::EBUSY);
    }

    let signal = Signal {
        callback: callback.or(Some(signal_exit_callback)),
        siginfo: MaybeUninit::zeroed().assume_init(),
        sig,
        unblock: false,
    };
    let s = NewSource::new(e, ret, Type::Signal, Data { signal }, userdata, SD_EVENT_ON);
    (*e).signal_sources[sig as usize] = s.0;
    (|| {
        if block_it {
            // Undone when the source is freed, also right now if the next step fails.
            (*s.0).data.signal.unblock = block_signal(sig)?;
        }
        event_make_signal_data(e, sig)?;
        (*s.0).description = std::ffi::CString::new(signal_to_string(sig)).ok();
        Ok(())
    })()
    .map(|()| s.give(ret))
    .into_c()
}

fn verify_sigchld(options: c_int) -> Result {
    // Other changes than the end of a process only arrive as a signal.
    if options & (libc::WSTOPPED | libc::WCONTINUED) != 0 && !signal_is_blocked(libc::SIGCHLD)? {
        return Err(Errno::EBUSY);
    }
    // The kernel would leave nothing to wait for.
    if options & libc::WEXITED != 0 && autoreaping_enabled()? {
        return Err(Errno::EBUSY);
    }
    Ok(())
}

const CHILD_OPTIONS: c_int = libc::WEXITED | libc::WSTOPPED | libc::WCONTINUED | libc::WNOWAIT;

/// `open` returns the pidfd, and whether it belongs to the source.
unsafe fn add_child(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    pid: libc::pid_t,
    open: impl FnOnce() -> Result<(c_int, bool)>,
    options: c_int,
    callback: sd_event_child_handler_t,
    userdata: *mut c_void,
) -> Result {
    if (*e).child_sources.contains_key(&pid) {
        return Err(Errno::EBUSY);
    }
    let (pidfd, pidfd_owned) = open()?;
    let child = Child {
        callback: callback.or(Some(child_exit_callback)),
        siginfo: MaybeUninit::zeroed().assume_init(),
        // Only once everything has worked, since then the loop has counted the source.
        pid: 0,
        options,
        pidfd,
        registered: false,
        pidfd_owned,
        process_owned: false,
        exited: false,
        waited: false,
    };
    let s = NewSource::new(
        e,
        ret,
        Type::Child,
        Data { child },
        userdata,
        SD_EVENT_ONESHOT,
    );
    if (*s.0).watches_pidfd() {
        source_child_pidfd_register(s.0, SD_EVENT_ONESHOT)?;
    } else {
        event_make_signal_data(e, libc::SIGCHLD)?;
        (*e).need_process_child = true;
    }
    (*e).child_sources.insert(pid, s.0);
    (*s.0).data.child.pid = pid;
    (*e).n_online_child_sources += 1;
    s.give(ret);
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_child(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    pid: libc::pid_t,
    options: c_int,
    callback: sd_event_child_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_return!(pid > 1, neg(Errno::EINVAL));
    assert_return!(options & !CHILD_OPTIONS == 0, neg(Errno::EINVAL));
    assert_return!(options != 0, neg(Errno::EINVAL));
    assert_not_finished!(e);
    assert_origin!(e);
    // Also if something else is waited for than the exit: it keeps the number from being used again.
    let open = || Ok((pidfd_open(pid, 0)?.into_raw_fd(), true));
    verify_sigchld(options)
        .and_then(|()| add_child(e, ret, pid, open, options, callback, userdata))
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_child_pidfd(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    pidfd: c_int,
    options: c_int,
    callback: sd_event_child_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_return!(pidfd >= 0, neg(Errno::EBADF));
    assert_return!(options & !CHILD_OPTIONS == 0, neg(Errno::EINVAL));
    assert_return!(options != 0, neg(Errno::EINVAL));
    assert_not_finished!(e);
    assert_origin!(e);
    verify_sigchld(options)
        .and_then(|()| pidfd_get_pid(borrow_fd(pidfd)))
        .and_then(|pid| {
            let open = || Ok((pidfd, false));
            add_child(e, ret, pid, open, options, callback, userdata)
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_defer(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    callback: sd_event_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_not_finished!(e);
    assert_origin!(e);
    let data = Data {
        handler: callback.or(Some(generic_exit_callback)),
    };
    let s = NewSource::new(e, ret, Type::Defer, data, userdata, SD_EVENT_ONESHOT);
    source_set_pending(s.0, true);
    s.give(ret);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_post(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    callback: sd_event_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_not_finished!(e);
    assert_origin!(e);
    let data = Data {
        handler: callback.or(Some(generic_exit_callback)),
    };
    let s = NewSource::new(e, ret, Type::Post, data, userdata, SD_EVENT_ON);
    (*e).post_sources.insert(s.0);
    s.give(ret);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_exit(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    callback: sd_event_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_return!(callback.is_some(), neg(Errno::EINVAL));
    assert_not_finished!(e);
    assert_origin!(e);
    let data = Data { handler: callback };
    let s = NewSource::new(e, ret, Type::Exit, data, userdata, SD_EVENT_ONESHOT);
    (*e).exit.put(s.0, &raw mut (*s.0).exit_index);
    s.give(ret);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_event_trim_memory() -> c_int {
    trim_memory();
    0
}

unsafe extern "C" fn memory_pressure_callback(
    _s: *mut sd_event_source,
    _userdata: *mut c_void,
) -> c_int {
    sd_event_trim_memory()
}

/// For the other resources there is nothing that would help.
unsafe extern "C" fn no_pressure_callback(
    _s: *mut sd_event_source,
    _userdata: *mut c_void,
) -> c_int {
    0
}

unsafe fn add_pressure(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    type_: Type,
    resource: &str,
    callback: sd_event_handler_t,
    userdata: *mut c_void,
) -> Result {
    let (fd, write_buffer, events, locked) = PressureWatch::new(resource)?.into_parts();
    let pressure = Pressure {
        callback,
        fd: fd.into_raw_fd(),
        registered: false,
        locked,
        in_write_list: false,
        events,
        revents: 0,
    };
    let s = NewSource::new(e, ret, type_, Data { pressure }, userdata, SD_EVENT_ON);
    (*s.0).write_buffer = write_buffer;
    // epoll only works after the kernel was told what to watch. That is written when the loop runs, so that the caller can still change
    // the parameters.
    if (*s.0).write_buffer.is_empty() {
        source_pressure_register(s.0, SD_EVENT_ON)?;
    } else {
        source_pressure_add_to_write_list(s.0);
    }
    s.give(ret);
    Ok(())
}

macro_rules! add_pressure {
    ($($name:ident = $type:ident, $resource:literal, $default:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            e: *mut sd_event,
            ret: *mut *mut sd_event_source,
            callback: sd_event_handler_t,
            userdata: *mut c_void,
        ) -> c_int {
            let e = resolve!(e);
            assert_not_finished!(e);
            assert_origin!(e);
            let callback = callback.or(Some($default));
            add_pressure(e, ret, Type::$type, $resource, callback, userdata).into_c()
        }
    )*};
}

add_pressure! {
    sd_event_add_memory_pressure = MemoryPressure, "memory", memory_pressure_callback;
    sd_event_add_cpu_pressure = CpuPressure, "cpu", no_pressure_callback;
    sd_event_add_io_pressure = IoPressure, "io", no_pressure_callback;
}

#[expect(
    clippy::too_many_arguments,
    reason = "those of the C function, and who owns the descriptor"
)]
unsafe fn add_inotify(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    fd: c_int,
    donated: Option<std::os::fd::OwnedFd>,
    path: *const c_char,
    mask: u32,
    callback: sd_event_inotify_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let e = resolve!(e);
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_not_finished!(e);
    assert_origin!(e);
    // All that this does is to combine the masks of sources, so the caller cannot do it as well.
    if mask & libc::IN_MASK_ADD != 0 {
        return neg(Errno::EINVAL);
    }
    let mut st = MaybeUninit::uninit();
    if let Err(error) = Errno::result(libc::fstat(fd, st.as_mut_ptr())) {
        return neg(error);
    }

    let inotify = Inotify {
        callback: callback.or(Some(inotify_exit_callback)),
        mask,
        inode_data: ptr::null_mut(),
    };
    let enabled = if mask & libc::IN_ONESHOT != 0 {
        SD_EVENT_ONESHOT
    } else {
        SD_EVENT_ON
    };
    let s = NewSource::new(e, ret, Type::Inotify, Data { inotify }, userdata, enabled);
    if let Err(error) = source_watch(s.0, fd, donated, &st.assume_init()) {
        return neg(error);
    }
    if !path.is_null() {
        sd_event_source_set_description(s.0, path);
    }
    s.give(ret);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_inotify_fd(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    fd: c_int,
    mask: u32,
    callback: sd_event_inotify_handler_t,
    userdata: *mut c_void,
) -> c_int {
    add_inotify(e, ret, fd, None, ptr::null(), mask, callback, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_event_add_inotify(
    e: *mut sd_event,
    ret: *mut *mut sd_event_source,
    path: *const c_char,
    mask: u32,
    callback: sd_event_inotify_handler_t,
    userdata: *mut c_void,
) -> c_int {
    use std::os::fd::AsRawFd;
    assert_return!(!path.is_null(), neg(Errno::EINVAL));
    match open_path(CStr::from_ptr(path), mask) {
        Ok(fd) => {
            let raw = fd.as_raw_fd();
            add_inotify(e, ret, raw, Some(fd), path, mask, callback, userdata)
        }
        Err(error) => neg(error),
    }
}
