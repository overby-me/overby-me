use std::collections::HashMap;
use std::ffi::{c_char, c_int};
use std::ptr;

use ::sd_device::{DeviceEnumerator, EnumerationType, MatchInitializedType};
use sd_basic::{Errno, Result};

use super::{sd_device, sd_device_unref, wrap};
use crate::ffi::{IntoC, assert_return, neg, ref_unref, text};

pub struct sd_device_enumerator {
    n_ref: u32,
    enumerator: DeviceEnumerator,
    /// What was found last. C code has pointers to these, so they stay until the next scan.
    devices: Vec<*mut sd_device>,
    position: usize,
}

impl Drop for sd_device_enumerator {
    fn drop(&mut self) {
        for device in &self.devices {
            // SAFETY: a reference of our own.
            unsafe { sd_device_unref(*device) };
        }
    }
}

ref_unref!(
    sd_device_enumerator,
    sd_device_enumerator_ref,
    sd_device_enumerator_unref
);

impl sd_device_enumerator {
    /// The first of the devices that were found.
    fn first(&mut self) -> *mut sd_device {
        let Some(found) = self.enumerator.found() else {
            return ptr::null_mut();
        };
        let mut old: HashMap<_, _> = std::mem::take(&mut self.devices)
            .into_iter()
            // SAFETY: we have a reference to it.
            .map(|device| (unsafe { (*device).device.as_ptr() }, device))
            .collect();
        self.devices = found
            .into_iter()
            .map(|device| old.remove(&device.as_ptr()).unwrap_or_else(|| wrap(device)))
            .collect();
        for device in old.into_values() {
            // SAFETY: a reference of our own.
            unsafe { sd_device_unref(device) };
        }
        self.position = 0;
        self.at_position()
    }

    fn at_position(&self) -> *mut sd_device {
        self.devices
            .get(self.position)
            .copied()
            .unwrap_or(ptr::null_mut())
    }

    fn next(&mut self, of: Option<EnumerationType>) -> *mut sd_device {
        let listed = self.enumerator.listed();
        if listed.is_none() || of.is_some() && of != listed {
            return ptr::null_mut();
        }
        if self.position + 1 >= self.devices.len() {
            return ptr::null_mut();
        }
        self.position += 1;
        self.at_position()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_enumerator_new(ret: *mut *mut sd_device_enumerator) -> c_int {
    assert!(!ret.is_null(), "a place for the result");
    let new = Box::new(sd_device_enumerator {
        n_ref: 1,
        enumerator: DeviceEnumerator::new(),
        devices: Vec::new(),
        position: 0,
    });
    // SAFETY: a place for the result.
    unsafe { ret.write(Box::into_raw(new)) };
    0
}

macro_rules! iterate {
    ($($first:ident $next:ident: $scan:ident, $type:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $first(enumerator: *mut sd_device_enumerator) -> *mut sd_device {
            assert_return!(!enumerator.is_null(), ptr::null_mut());
            // SAFETY: an enumerator.
            let e = unsafe { &mut *enumerator };
            if e.enumerator.$scan().is_err() {
                return ptr::null_mut();
            }
            e.first()
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $next(enumerator: *mut sd_device_enumerator) -> *mut sd_device {
            assert_return!(!enumerator.is_null(), ptr::null_mut());
            // SAFETY: an enumerator.
            unsafe { (*enumerator).next(Some(EnumerationType::$type)) }
        }
    )*};
}

iterate! {
    sd_device_enumerator_get_device_first sd_device_enumerator_get_device_next: scan_devices, Devices;
    sd_device_enumerator_get_subsystem_first sd_device_enumerator_get_subsystem_next: scan_subsystems, Subsystems;
}

// What only libudev uses

/// # Safety
///
/// `enumerator` is an enumerator.
pub unsafe fn device_enumerator_scan_devices(enumerator: *mut sd_device_enumerator) -> Result {
    // SAFETY: see above.
    unsafe { (*enumerator).enumerator.scan_devices() }
}

/// # Safety
///
/// `enumerator` is an enumerator.
pub unsafe fn device_enumerator_scan_subsystems(enumerator: *mut sd_device_enumerator) -> Result {
    // SAFETY: see above.
    unsafe { (*enumerator).enumerator.scan_subsystems() }
}

/// # Safety
///
/// Both are what they are called.
pub unsafe fn device_enumerator_add_device(
    enumerator: *mut sd_device_enumerator,
    device: *mut sd_device,
) -> bool {
    // SAFETY: see above.
    unsafe { (*enumerator).enumerator.add_device(&(*device).device) }
}

/// # Safety
///
/// `enumerator` is an enumerator.
pub unsafe fn device_enumerator_add_match_is_initialized(
    enumerator: *mut sd_device_enumerator,
    t: MatchInitializedType,
) {
    // SAFETY: see above.
    unsafe { (*enumerator).enumerator.add_match_is_initialized(t) };
}

/// `FOREACH_DEVICE_AND_SUBSYSTEM()`: whatever was found, the caller has scanned before.
///
/// # Safety
///
/// `enumerator` is an enumerator.
pub unsafe fn device_enumerator_get_first(enumerator: *mut sd_device_enumerator) -> *mut sd_device {
    // SAFETY: see above.
    unsafe { (*enumerator).first() }
}

/// # Safety
///
/// `enumerator` is an enumerator.
pub unsafe fn device_enumerator_get_next(enumerator: *mut sd_device_enumerator) -> *mut sd_device {
    // SAFETY: see above.
    unsafe { (*enumerator).next(None) }
}

// Conditions

macro_rules! conditions {
    ($($name:ident: $add:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(enumerator: *mut sd_device_enumerator, name: *const c_char) -> c_int {
            assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
            assert_return!(!name.is_null(), neg(Errno::EINVAL));
            // SAFETY: an enumerator and a C string.
            unsafe { (*enumerator).enumerator.$add(&text(name)) }.into_c()
        }
    )*};
}

conditions! {
    sd_device_enumerator_add_match_sysname: add_match_sysname;
    sd_device_enumerator_add_nomatch_sysname: add_nomatch_sysname;
    sd_device_enumerator_add_match_tag: add_match_tag;
}

macro_rules! conditions_with_value {
    ($($name:ident: $add:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            enumerator: *mut sd_device_enumerator,
            name: *const c_char,
            value: *const c_char,
        ) -> c_int {
            assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
            assert_return!(!name.is_null(), neg(Errno::EINVAL));
            // SAFETY: an enumerator, and C strings of which only the second may be NULL.
            unsafe {
                let value = (!value.is_null()).then(|| text(value));
                (*enumerator).enumerator.$add(&text(name), value.as_deref())
            }
            .into_c()
        }
    )*};
}

conditions_with_value! {
    sd_device_enumerator_add_match_property: add_match_property;
    sd_device_enumerator_add_match_property_required: add_match_property_required;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_enumerator_add_match_subsystem(
    enumerator: *mut sd_device_enumerator,
    subsystem: *const c_char,
    match_: c_int,
) -> c_int {
    assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
    assert_return!(!subsystem.is_null(), neg(Errno::EINVAL));
    // SAFETY: an enumerator and a C string.
    unsafe {
        (*enumerator)
            .enumerator
            .add_match_subsystem(&text(subsystem), match_ != 0)
    }
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_enumerator_add_match_sysattr(
    enumerator: *mut sd_device_enumerator,
    sysattr: *const c_char,
    value: *const c_char,
    match_: c_int,
) -> c_int {
    assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
    assert_return!(!sysattr.is_null(), neg(Errno::EINVAL));
    // SAFETY: an enumerator, and C strings of which only the second may be NULL.
    unsafe {
        let value = (!value.is_null()).then(|| text(value));
        (*enumerator)
            .enumerator
            .add_match_sysattr(&text(sysattr), value.as_deref(), match_ != 0)
    }
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_enumerator_add_match_parent(
    enumerator: *mut sd_device_enumerator,
    parent: *mut sd_device,
) -> c_int {
    assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
    assert_return!(!parent.is_null(), neg(Errno::EINVAL));
    // SAFETY: an enumerator and a device.
    unsafe { (*enumerator).enumerator.add_match_parent(&(*parent).device) }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_enumerator_allow_uninitialized(
    enumerator: *mut sd_device_enumerator,
) -> c_int {
    assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
    // SAFETY: an enumerator.
    unsafe { (*enumerator).enumerator.allow_uninitialized() };
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_enumerator_add_all_parents(
    enumerator: *mut sd_device_enumerator,
) -> c_int {
    assert_return!(!enumerator.is_null(), neg(Errno::EINVAL));
    // SAFETY: an enumerator.
    unsafe { (*enumerator).enumerator.add_all_parents() };
    1
}
