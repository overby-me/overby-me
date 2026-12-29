use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use sd_basic::{Errno, Result};
use sd_device::MatchInitializedType;
use systemd_c::sd_device::{
    device_enumerator_add_device, device_enumerator_add_match_is_initialized,
    device_enumerator_get_first, device_enumerator_get_next, device_enumerator_scan_devices,
    device_enumerator_scan_subsystems, sd_device_enumerator, sd_device_enumerator_add_match_parent,
    sd_device_enumerator_add_match_property, sd_device_enumerator_add_match_subsystem,
    sd_device_enumerator_add_match_sysattr, sd_device_enumerator_add_match_sysname,
    sd_device_enumerator_add_match_tag, sd_device_enumerator_allow_uninitialized,
    sd_device_enumerator_new, sd_device_enumerator_unref, sd_device_get_syspath,
    sd_device_new_from_syspath, sd_device_unref,
};

use crate::device::udev_device;
use crate::list::{udev_list, udev_list_entry};
use crate::{failed, no, udev};

const EINVAL: c_int = -(Errno::EINVAL as c_int);

pub struct udev_enumerate {
    udev: *mut udev,
    n_ref: u32,
    devices_list: Box<udev_list>,
    /// A scan does not reset this, only a new condition does.
    devices_uptodate: bool,
    enumerator: *mut sd_device_enumerator,
}

impl Drop for udev_enumerate {
    fn drop(&mut self) {
        // SAFETY: a reference of our own.
        unsafe { sd_device_enumerator_unref(self.enumerator) };
    }
}

ref_unref!(udev_enumerate, udev_enumerate_ref, udev_enumerate_unref);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_new(udev: *mut udev) -> *mut udev_enumerate {
    let mut enumerator = ptr::null_mut();
    // SAFETY: a place for the result, which is an enumerator then.
    unsafe {
        let r = sd_device_enumerator_new(&raw mut enumerator);
        if r < 0 {
            return failed(r);
        }
        sd_device_enumerator_allow_uninitialized(enumerator);
    }
    Box::into_raw(Box::new(udev_enumerate {
        udev,
        n_ref: 1,
        devices_list: udev_list::new(false),
        devices_uptodate: false,
        enumerator,
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_get_udev(udev_enumerate: *mut udev_enumerate) -> *mut udev {
    assert_return_errno!(!udev_enumerate.is_null(), ptr::null_mut());
    // SAFETY: a context.
    unsafe { (*udev_enumerate).udev }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_get_list_entry(
    udev_enumerate: *mut udev_enumerate,
) -> *mut udev_list_entry {
    assert_return_errno!(!udev_enumerate.is_null(), ptr::null_mut());
    // SAFETY: a context, and devices of its enumerator, which stay until the next scan.
    unsafe {
        let e = &mut *udev_enumerate;
        if !e.devices_uptodate {
            e.devices_list.cleanup();
            let mut device = device_enumerator_get_first(e.enumerator);
            while !device.is_null() {
                let mut syspath = ptr::null();
                let r = sd_device_get_syspath(device, &raw mut syspath);
                if r < 0 {
                    return failed(r);
                }
                e.devices_list.add(CStr::from_ptr(syspath), None);
                device = device_enumerator_get_next(e.enumerator);
            }
            e.devices_uptodate = true;
        }
        let first = e.devices_list.first();
        if first.is_null() {
            return no(Errno::ENODATA);
        }
        first
    }
}

/// What the caller gets for a condition. Whether it is a new one does not matter here.
///
/// # Safety
///
/// `udev_enumerate` is a context.
unsafe fn added(udev_enumerate: *mut udev_enumerate, r: c_int) -> c_int {
    if r < 0 {
        return r;
    }
    // SAFETY: see above.
    unsafe { (*udev_enumerate).devices_uptodate = false };
    0
}

macro_rules! conditions {
    ($($name:ident: $add:ident $(, $extra:expr)*;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(udev_enumerate: *mut udev_enumerate, name: *const c_char) -> c_int {
            assert_return!(!udev_enumerate.is_null(), EINVAL);
            if name.is_null() {
                return 0;
            }
            // SAFETY: a context and a C string.
            unsafe { added(udev_enumerate, $add((*udev_enumerate).enumerator, name $(, $extra)*)) }
        }
    )*};
}

conditions! {
    udev_enumerate_add_match_subsystem: sd_device_enumerator_add_match_subsystem, 1;
    udev_enumerate_add_nomatch_subsystem: sd_device_enumerator_add_match_subsystem, 0;
    udev_enumerate_add_match_sysname: sd_device_enumerator_add_match_sysname;
    udev_enumerate_add_match_tag: sd_device_enumerator_add_match_tag;
}

macro_rules! conditions_with_value {
    ($($name:ident: $add:ident $(, $extra:expr)*;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            udev_enumerate: *mut udev_enumerate,
            name: *const c_char,
            value: *const c_char,
        ) -> c_int {
            assert_return!(!udev_enumerate.is_null(), EINVAL);
            if name.is_null() {
                return 0;
            }
            // SAFETY: a context, and C strings of which only the second may be NULL.
            unsafe { added(udev_enumerate, $add((*udev_enumerate).enumerator, name, value $(, $extra)*)) }
        }
    )*};
}

conditions_with_value! {
    udev_enumerate_add_match_sysattr: sd_device_enumerator_add_match_sysattr, 1;
    udev_enumerate_add_nomatch_sysattr: sd_device_enumerator_add_match_sysattr, 0;
    udev_enumerate_add_match_property: sd_device_enumerator_add_match_property;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_add_match_parent(
    udev_enumerate: *mut udev_enumerate,
    parent: *mut udev_device,
) -> c_int {
    assert_return!(!udev_enumerate.is_null(), EINVAL);
    if parent.is_null() {
        return 0;
    }
    // SAFETY: a context and a device.
    unsafe {
        let enumerator = (*udev_enumerate).enumerator;
        added(
            udev_enumerate,
            sd_device_enumerator_add_match_parent(enumerator, (*parent).device),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_add_match_is_initialized(
    udev_enumerate: *mut udev_enumerate,
) -> c_int {
    assert_return!(!udev_enumerate.is_null(), EINVAL);
    // SAFETY: a context.
    unsafe {
        device_enumerator_add_match_is_initialized(
            (*udev_enumerate).enumerator,
            MatchInitializedType::Compat,
        );
        added(udev_enumerate, 0)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_add_syspath(
    udev_enumerate: *mut udev_enumerate,
    syspath: *const c_char,
) -> c_int {
    assert_return!(!udev_enumerate.is_null(), EINVAL);
    if syspath.is_null() {
        return 0;
    }
    // SAFETY: a context, a C string, and a place for the result.
    unsafe {
        let mut device = ptr::null_mut();
        let r = sd_device_new_from_syspath(&raw mut device, syspath);
        if r < 0 {
            return r;
        }
        device_enumerator_add_device((*udev_enumerate).enumerator, device);
        sd_device_unref(device);
        added(udev_enumerate, 0)
    }
}

fn scanned(r: Result) -> c_int {
    r.map_or_else(|e| -(e as c_int), |()| 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_scan_devices(udev_enumerate: *mut udev_enumerate) -> c_int {
    assert_return!(!udev_enumerate.is_null(), EINVAL);
    // SAFETY: a context.
    scanned(unsafe { device_enumerator_scan_devices((*udev_enumerate).enumerator) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_enumerate_scan_subsystems(
    udev_enumerate: *mut udev_enumerate,
) -> c_int {
    assert_return!(!udev_enumerate.is_null(), EINVAL);
    // SAFETY: a context.
    scanned(unsafe { device_enumerator_scan_subsystems((*udev_enumerate).enumerator) })
}
