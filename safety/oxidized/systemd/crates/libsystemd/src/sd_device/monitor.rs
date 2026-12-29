use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::AsRawFd;
use std::ptr;

use ::sd_device::{DeviceMonitor, MonitorNetlinkGroup};
use sd_basic::io_util::flush_fd;
use sd_basic::log::{LogContext, log_context_enabled};
use sd_basic::{Errno, Result};

use super::{sd_device, sd_device_unref, wrap};
use crate::ffi::{IntoC, assert_return, neg, put, ref_unref, text};
use crate::sd_event::{
    SD_EVENT_OFF, SD_EVENT_ON, sd_event, sd_event_add_io, sd_event_default, sd_event_ref,
    sd_event_source, sd_event_source_get_enabled, sd_event_source_set_description,
    sd_event_source_set_enabled, sd_event_source_unref, sd_event_unref,
};

pub type sd_device_monitor_handler_t = Option<
    unsafe extern "C" fn(
        m: *mut sd_device_monitor,
        device: *mut sd_device,
        userdata: *mut c_void,
    ) -> c_int,
>;

pub struct sd_device_monitor {
    n_ref: u32,
    monitor: DeviceMonitor,
    description: Option<CString>,

    event: *mut sd_event,
    event_source: *mut sd_event_source,
    callback: sd_device_monitor_handler_t,
    userdata: *mut c_void,
}

impl Drop for sd_device_monitor {
    fn drop(&mut self) {
        // Before the socket is closed.
        // SAFETY: a monitor.
        unsafe { sd_device_monitor_detach_event(self) };
    }
}

ref_unref!(
    sd_device_monitor,
    sd_device_monitor_ref,
    sd_device_monitor_unref
);

/// `device_monitor_new_full()` without a descriptor, also for libudev.
pub fn device_monitor_new_full(group: MonitorNetlinkGroup) -> Result<*mut sd_device_monitor> {
    let monitor = DeviceMonitor::new_full(group, None)?;
    Ok(Box::into_raw(Box::new(sd_device_monitor {
        n_ref: 1,
        monitor,
        description: None,
        event: ptr::null_mut(),
        event_source: ptr::null_mut(),
        callback: None,
        userdata: ptr::null_mut(),
    })))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_new(ret: *mut *mut sd_device_monitor) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    device_monitor_new_full(MonitorNetlinkGroup::Udev)
        .map(|m| unsafe { ret.write(m) })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_set_receive_buffer_size(
    m: *mut sd_device_monitor,
    size: usize,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor.
    unsafe { (*m).monitor.set_receive_buffer_size(size) }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_get_fd(m: *mut sd_device_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor.
    unsafe { (*m).monitor.fd().as_raw_fd() }
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_device_monitor_get_events(m: *mut sd_device_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    libc::EPOLLIN
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_get_timeout(
    m: *mut sd_device_monitor,
    ret: *mut u64,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result or NULL.
    unsafe { put(ret, u64::MAX) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_set_description(
    m: *mut sd_device_monitor,
    description: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and a C string or NULL.
    unsafe {
        let m = &mut *m;
        let new = (!description.is_null()).then(|| CStr::from_ptr(description).to_owned());
        if m.description == new {
            return 0;
        }
        let shown = new.as_deref().map(CStr::to_string_lossy);
        m.monitor.set_description(shown.as_deref());
        m.description = new;
        if !m.event_source.is_null() {
            sd_event_source_set_description(m.event_source, description);
        }
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_get_description(
    m: *mut sd_device_monitor,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and a place for the result.
    unsafe {
        let description = (*m).description.as_deref();
        ret.write(description.map_or(ptr::null(), CStr::as_ptr));
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_is_running(m: *mut sd_device_monitor) -> c_int {
    if m.is_null() {
        return 0;
    }
    // SAFETY: a monitor, whose source is NULL if it was never started.
    unsafe { sd_event_source_get_enabled((*m).event_source, ptr::null_mut()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_stop(m: *mut sd_device_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, whose source is NULL if it was never started.
    unsafe {
        if let Err(e) = (*m).monitor.stop() {
            return neg(e);
        }
        sd_event_source_set_enabled((*m).event_source, SD_EVENT_OFF)
    }
}

/// The callback may do anything with the monitor, also free it, so nothing refers to it any more once it was called.
unsafe extern "C" fn event_handler(
    _s: *mut sd_event_source,
    _fd: c_int,
    _revents: u32,
    userdata: *mut c_void,
) -> c_int {
    let m = userdata.cast::<sd_device_monitor>();
    let mut device = ptr::null_mut();
    // SAFETY: the monitor owns the source that calls this. The device belongs to us, and the callback takes a reference if it needs one.
    unsafe {
        if sd_device_monitor_receive(m, &raw mut device) <= 0 {
            return 0;
        }
        let _context =
            log_context_enabled().then(|| LogContext::push((*device).device.make_log_fields()));
        let r = (*m).callback.map_or(0, |f| f(m, device, (*m).userdata));
        sd_device_unref(device);
        r
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_start(
    m: *mut sd_device_monitor,
    callback: sd_device_monitor_handler_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, with a loop from here on.
    unsafe {
        if (*m).event.is_null() {
            let r = sd_device_monitor_attach_event(m, ptr::null_mut());
            if r < 0 {
                return r;
            }
        }
        let r = sd_device_monitor_filter_update(m);
        if r < 0 {
            return r;
        }
        (*m).callback = callback;
        (*m).userdata = userdata;

        if (*m).event_source.is_null() {
            let r = sd_event_add_io(
                (*m).event,
                &raw mut (*m).event_source,
                sd_device_monitor_get_fd(m),
                libc::EPOLLIN.cast_unsigned(),
                Some(event_handler),
                m.cast(),
            );
            if r < 0 {
                return r;
            }
            let description = (*m).description.as_deref().unwrap_or(c"sd-device-monitor");
            sd_event_source_set_description((*m).event_source, description.as_ptr());
            return 0;
        }

        let r = sd_device_monitor_is_running(m);
        if r < 0 {
            return r;
        }
        if r == 0 {
            // Whatever arrived while it was stopped is outdated.
            let resumed = flush_fd((*m).monitor.fd()).and_then(|_n| (*m).monitor.start());
            if let Err(e) = resumed {
                return neg(e);
            }
        }
        sd_event_source_set_enabled((*m).event_source, SD_EVENT_ON)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_detach_event(m: *mut sd_device_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and references of its own or NULL.
    unsafe {
        (*m).event_source = sd_event_source_unref((*m).event_source);
        (*m).event = sd_event_unref((*m).event);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_attach_event(
    m: *mut sd_device_monitor,
    event: *mut sd_event,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and a loop or NULL.
    unsafe {
        assert_return!((*m).event.is_null(), neg(Errno::EBUSY));
        if event.is_null() {
            return sd_event_default(&raw mut (*m).event).min(0);
        }
        (*m).event = sd_event_ref(event);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_get_event(m: *mut sd_device_monitor) -> *mut sd_event {
    assert_return!(!m.is_null(), ptr::null_mut());
    // SAFETY: a monitor.
    unsafe { (*m).event }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_get_event_source(
    m: *mut sd_device_monitor,
) -> *mut sd_event_source {
    assert_return!(!m.is_null(), ptr::null_mut());
    // SAFETY: a monitor.
    unsafe { (*m).event_source }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_receive(
    m: *mut sd_device_monitor,
    ret: *mut *mut sd_device,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and a place for the result.
    unsafe {
        (*m).monitor
            .receive()
            .map(|device| {
                let passes = device.is_some();
                ret.write(device.map_or(ptr::null_mut(), wrap));
                passes
            })
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_filter_update(m: *mut sd_device_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor.
    unsafe { (*m).monitor.filter_update() }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_filter_remove(m: *mut sd_device_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor.
    unsafe { (*m).monitor.filter_remove() }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_filter_add_match_subsystem_devtype(
    m: *mut sd_device_monitor,
    subsystem: *const c_char,
    devtype: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!subsystem.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and C strings of which only the second may be NULL.
    unsafe {
        let devtype = (!devtype.is_null()).then(|| text(devtype));
        (*m).monitor
            .filter_add_match_subsystem_devtype(&text(subsystem), devtype.as_deref());
    }
    // C has the same pair several times, and says that each of them is new.
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_filter_add_match_tag(
    m: *mut sd_device_monitor,
    tag: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!tag.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor and a C string.
    unsafe { (*m).monitor.filter_add_match_tag(&text(tag)) }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_filter_add_match_sysattr(
    m: *mut sd_device_monitor,
    sysattr: *const c_char,
    value: *const c_char,
    match_: c_int,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!sysattr.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor, and C strings of which only the second may be NULL.
    unsafe {
        let value = (!value.is_null()).then(|| text(value));
        (*m).monitor
            .filter_add_match_sysattr(&text(sysattr), value.as_deref(), match_ != 0)
    }
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_monitor_filter_add_match_parent(
    m: *mut sd_device_monitor,
    device: *mut sd_device,
    match_: c_int,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a monitor and a device.
    unsafe {
        (*m).monitor
            .filter_add_match_parent(&(*device).device, match_ != 0)
    }
    .into_c()
}
