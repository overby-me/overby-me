//! libudev.so.1: the C interface of upstream's `src/libudev/libudev.h`, on top of that of `sd-device.h`, as in upstream.
//!
//! It has rules of its own: many functions return NULL and set `errno`, and lists are sorted copies that stay until the same function
//! is called again after a change. `libudev.sym` is upstream's.

#![allow(non_camel_case_types, reason = "the names are those of the C header")]
#![allow(
    clippy::missing_safety_doc,
    reason = "the contract of each function is upstream's documentation"
)]
#![allow(
    clippy::missing_panics_doc,
    reason = "as in C, only a program that uses freed objects sees a failed assertion"
)]
#![allow(
    clippy::multiple_unsafe_ops_per_block,
    reason = "whatever a function does with its arguments is allowed by the same promise of its caller"
)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use sd_basic::Errno;
use sd_basic::device_nodes::encode_devnode_name_to;
use sd_basic::log::{log_get_max_level, log_set_max_level};

/// A mistake of the caller. As in C it is logged at debug level.
macro_rules! assert_return {
    ($condition:expr, $value:expr) => {
        if !$condition {
            sd_basic::log_debug!(
                "Assertion '{}' failed at {}:{}. Ignoring.",
                stringify!($condition),
                file!(),
                line!()
            );
            return $value;
        }
    };
}

/// Likewise, and says so in `errno`.
macro_rules! assert_return_errno {
    ($condition:expr, $value:expr) => {
        assert_return!($condition, {
            sd_basic::Errno::EINVAL.set();
            $value
        });
    };
}

/// `DEFINE_PUBLIC_TRIVIAL_REF_UNREF_FUNC()`, for a struct in a `Box` with a field `n_ref`. As in C only one thread at a time may use it.
macro_rules! ref_unref {
    ($type:ident, $ref:ident, $unref:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $ref(p: *mut $type) -> *mut $type {
            if !p.is_null() {
                // SAFETY: the caller has a reference, so it is there.
                unsafe {
                    assert!((*p).n_ref > 0, "a reference to a freed object");
                    (*p).n_ref += 1;
                }
            }
            p
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $unref(p: *mut $type) -> *mut $type {
            if !p.is_null() {
                // SAFETY: likewise, and this was the last one if none is left. It was made with Box::into_raw().
                unsafe {
                    assert!((*p).n_ref > 0, "a reference to a freed object");
                    (*p).n_ref -= 1;
                    if (*p).n_ref == 0 {
                        drop(Box::from_raw(p));
                    }
                }
            }
            std::ptr::null_mut()
        }
    };
}

mod device;
mod enumerate;
mod hwdb;
mod list;
mod monitor;
mod queue;

/// Nothing to point to, for the reason in `errno`.
fn no<T>(e: Errno) -> *mut T {
    e.set();
    ptr::null_mut()
}

/// Likewise, for the negative number of the function that failed.
fn failed<T>(r: c_int) -> *mut T {
    no(Errno::from_raw(-r))
}

/// The library context, which nothing in here needs any more.
pub struct udev {
    n_ref: u32,
    userdata: *mut c_void,
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_new() -> *mut udev {
    Box::into_raw(Box::new(udev {
        n_ref: 1,
        userdata: ptr::null_mut(),
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_ref(udev: *mut udev) -> *mut udev {
    if !udev.is_null() {
        // SAFETY: the caller has a reference, so it is there.
        unsafe {
            assert!((*udev).n_ref > 0, "a reference to a freed object");
            (*udev).n_ref += 1;
        }
    }
    udev
}

/// Unlike all others this returns the object if there are more references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_unref(udev: *mut udev) -> *mut udev {
    if udev.is_null() {
        return udev;
    }
    // SAFETY: likewise, and this was the last one if none is left.
    unsafe {
        assert!((*udev).n_ref > 0, "a reference to a freed object");
        (*udev).n_ref -= 1;
        if (*udev).n_ref > 0 {
            return udev;
        }
        drop(Box::from_raw(udev));
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_get_userdata(udev: *mut udev) -> *mut c_void {
    assert_return!(!udev.is_null(), ptr::null_mut());
    // SAFETY: a context.
    unsafe { (*udev).userdata }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_set_userdata(udev: *mut udev, userdata: *mut c_void) {
    if !udev.is_null() {
        // SAFETY: a context.
        unsafe { (*udev).userdata = userdata };
    }
}

/// Never calls the function, in upstream as well.
#[unsafe(no_mangle)]
pub extern "C" fn udev_set_log_fn(_udev: *mut udev, _log_fn: *const c_void) {}

#[unsafe(no_mangle)]
pub extern "C" fn udev_get_log_priority(_udev: *mut udev) -> c_int {
    log_get_max_level()
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_set_log_priority(_udev: *mut udev, priority: c_int) {
    log_set_max_level(priority);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_util_encode_string(
    str_: *const c_char,
    str_enc: *mut c_char,
    len: usize,
) -> c_int {
    let einval = -(Errno::EINVAL as c_int);
    if str_.is_null() || str_enc.is_null() || len == 0 {
        return einval;
    }
    // SAFETY: a C string, and as much room as the caller says. Nothing is said about what is in it, so no reference to it.
    unsafe {
        let (encoded, complete) = encode_devnode_name_to(CStr::from_ptr(str_).to_bytes(), len);
        ptr::copy_nonoverlapping(encoded.as_ptr(), str_enc.cast(), encoded.len());
        str_enc.add(encoded.len()).write(0);
        if complete { 0 } else { einval }
    }
}
