use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use ::sd_device::MonitorNetlinkGroup;
use sd_basic::fd_util::borrow_fd;
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::{Errno, Result};
use systemd_c::sd_device::{
    device_monitor_new_full, sd_device, sd_device_monitor,
    sd_device_monitor_filter_add_match_subsystem_devtype, sd_device_monitor_filter_add_match_tag,
    sd_device_monitor_filter_remove, sd_device_monitor_filter_update, sd_device_monitor_get_fd,
    sd_device_monitor_receive, sd_device_monitor_set_receive_buffer_size, sd_device_monitor_unref,
};

use crate::device::{udev_device, udev_device_new};
use crate::{failed, no, udev};

const EINVAL: c_int = -(Errno::EINVAL as c_int);

pub struct udev_monitor {
    udev: *mut udev,
    n_ref: u32,
    monitor: *mut sd_device_monitor,
}

impl Drop for udev_monitor {
    fn drop(&mut self) {
        // SAFETY: a reference of our own.
        unsafe { sd_device_monitor_unref(self.monitor) };
    }
}

ref_unref!(udev_monitor, udev_monitor_ref, udev_monitor_unref);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_new_from_netlink(
    udev: *mut udev,
    name: *const c_char,
) -> *mut udev_monitor {
    // SAFETY: a C string or NULL.
    let name = (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_bytes());
    let group = match name {
        None => MonitorNetlinkGroup::None,
        Some(b"udev") => MonitorNetlinkGroup::Udev,
        Some(b"kernel") => MonitorNetlinkGroup::Kernel,
        Some(_) => return no(Errno::EINVAL),
    };
    match device_monitor_new_full(group) {
        Ok(monitor) => Box::into_raw(Box::new(udev_monitor {
            udev,
            n_ref: 1,
            monitor,
        })),
        Err(e) => no(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_filter_update(udev_monitor: *mut udev_monitor) -> c_int {
    assert_return!(!udev_monitor.is_null(), EINVAL);
    // SAFETY: a monitor.
    unsafe { sd_device_monitor_filter_update((*udev_monitor).monitor) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_enable_receiving(udev_monitor: *mut udev_monitor) -> c_int {
    // SAFETY: the same argument.
    unsafe { udev_monitor_filter_update(udev_monitor) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_set_receive_buffer_size(
    udev_monitor: *mut udev_monitor,
    size: c_int,
) -> c_int {
    assert_return!(!udev_monitor.is_null(), EINVAL);
    // A negative size is a very large one, as in C.
    let size = size as usize;
    // SAFETY: a monitor.
    unsafe { sd_device_monitor_set_receive_buffer_size((*udev_monitor).monitor, size) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_get_udev(udev_monitor: *mut udev_monitor) -> *mut udev {
    assert_return!(!udev_monitor.is_null(), ptr::null_mut());
    // SAFETY: a monitor.
    unsafe { (*udev_monitor).udev }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_get_fd(udev_monitor: *mut udev_monitor) -> c_int {
    assert_return!(!udev_monitor.is_null(), EINVAL);
    // SAFETY: a monitor.
    unsafe { sd_device_monitor_get_fd((*udev_monitor).monitor) }
}

/// Whether there is another message, without waiting for one.
///
/// # Safety
///
/// `monitor` is a monitor.
unsafe fn has_message(monitor: *mut sd_device_monitor) -> Result<bool> {
    loop {
        // SAFETY: see above. The descriptor is only used for this call.
        let fd = unsafe { borrow_fd(sd_device_monitor_get_fd(monitor)) };
        match fd_wait_for_event(fd, libc::POLLIN, 0) {
            Err(Errno::EINTR) => {}
            r => return Ok(r? != 0),
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_receive_device(
    udev_monitor: *mut udev_monitor,
) -> *mut udev_device {
    assert_return!(!udev_monitor.is_null(), ptr::null_mut());
    // SAFETY: a monitor, and a place for the result.
    unsafe {
        let mut device: *mut sd_device = ptr::null_mut();
        loop {
            let r = sd_device_monitor_receive((*udev_monitor).monitor, &raw mut device);
            if r < 0 {
                return failed(r);
            }
            if r > 0 {
                return udev_device_new((*udev_monitor).udev, device);
            }
            // That one did not pass the filter.
            match has_message((*udev_monitor).monitor) {
                Ok(true) => {}
                Ok(false) => return no(Errno::EAGAIN),
                Err(e) => return no(e),
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_filter_add_match_subsystem_devtype(
    udev_monitor: *mut udev_monitor,
    subsystem: *const c_char,
    devtype: *const c_char,
) -> c_int {
    assert_return!(!udev_monitor.is_null(), EINVAL);
    // SAFETY: a monitor, and C strings or NULL.
    unsafe {
        sd_device_monitor_filter_add_match_subsystem_devtype(
            (*udev_monitor).monitor,
            subsystem,
            devtype,
        )
    }
    .min(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_filter_add_match_tag(
    udev_monitor: *mut udev_monitor,
    tag: *const c_char,
) -> c_int {
    assert_return!(!udev_monitor.is_null(), EINVAL);
    // SAFETY: a monitor, and a C string or NULL.
    unsafe { sd_device_monitor_filter_add_match_tag((*udev_monitor).monitor, tag) }.min(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_monitor_filter_remove(udev_monitor: *mut udev_monitor) -> c_int {
    assert_return!(!udev_monitor.is_null(), EINVAL);
    // SAFETY: a monitor.
    unsafe { sd_device_monitor_filter_remove((*udev_monitor).monitor) }
}
