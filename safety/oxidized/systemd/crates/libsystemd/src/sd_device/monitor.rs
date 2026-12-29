use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::AsRawFd;
use std::ptr;

use ::sd_device::{DeviceMonitor, MonitorNetlinkGroup};
use sd_basic::{Errno, Result};

use super::{sd_device, wrap};
use crate::ffi::{IntoC, assert_return, neg, put, ref_unref, text};

pub struct sd_device_monitor {
    n_ref: u32,
    monitor: DeviceMonitor,
    description: Option<CString>,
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
