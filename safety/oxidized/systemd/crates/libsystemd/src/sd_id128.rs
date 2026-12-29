//! `sd-id128.h`

use std::ffi::{c_char, c_int};
use std::ptr;

use sd_basic::id128::{self, Id128};
use sd_basic::{Errno, Result};

use crate::ffi::{IntoC, assert_return, neg, opt_str, put};

/// A union in C, of 16 bytes and two integers: that makes it as aligned as they are, and it is passed in two registers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sd_id128_t {
    qwords: [u64; 2],
}

impl From<Id128> for sd_id128_t {
    fn from(id: Id128) -> Self {
        let (a, b) = id.bytes.split_at(8);
        Self {
            qwords: [a, b].map(|q| u64::from_ne_bytes(q.try_into().unwrap_or_default())),
        }
    }
}

impl From<sd_id128_t> for Id128 {
    fn from(id: sd_id128_t) -> Self {
        let mut bytes = [0; 16];
        for (to, q) in bytes.as_chunks_mut().0.iter_mut().zip(id.qwords) {
            *to = q.to_ne_bytes();
        }
        Self::from_bytes(bytes)
    }
}

/// # Safety
///
/// `ret` is NULL or valid for writes.
unsafe fn put_id(ret: *mut sd_id128_t, id: Result<Id128>) -> c_int {
    // SAFETY: see above.
    id.map(|id| unsafe { put(ret, id.into()) }).into_c()
}

/// # Safety
///
/// There is room for `text` and a NUL byte at `s`.
unsafe fn write_text(s: *mut c_char, text: &str) -> *mut c_char {
    // SAFETY: see above.
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr().cast(), s, text.len());
        s.add(text.len()).write(0);
    }
    s
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_id128_to_string(id: sd_id128_t, s: *mut c_char) -> *mut c_char {
    assert_return!(!s.is_null(), ptr::null_mut());
    // SAFETY: the caller has SD_ID128_STRING_MAX bytes there.
    unsafe { write_text(s, &Id128::from(id).to_string()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_id128_to_uuid_string(id: sd_id128_t, s: *mut c_char) -> *mut c_char {
    assert_return!(!s.is_null(), ptr::null_mut());
    // SAFETY: the caller has SD_ID128_UUID_STRING_MAX bytes there.
    unsafe { write_text(s, &Id128::from(id).to_uuid_string()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_id128_from_string(s: *const c_char, ret: *mut sd_id128_t) -> c_int {
    assert_return!(!s.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string, and a place for the result or NULL.
    unsafe {
        let id = opt_str(s).and_then(|s| id128::sd_id128_from_string(s.unwrap_or_default()));
        put_id(ret, id)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_id128_string_equal(s: *const c_char, id: sd_id128_t) -> c_int {
    // SAFETY: a C string or NULL.
    let s = unsafe { opt_str(s) };
    s.and_then(|s| s.map_or(Ok(false), |s| id128::sd_id128_string_equal(s, id.into())))
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_id128_randomize(ret: *mut sd_id128_t) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { put_id(ret, Ok(id128::sd_id128_randomize())) }
}

macro_rules! ids {
    ($($name:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(ret: *mut sd_id128_t) -> c_int {
            // SAFETY: a place for the result or NULL.
            unsafe { put_id(ret, id128::$name()) }
        }
    )*};
}

ids! {
    sd_id128_get_machine;
    sd_id128_get_boot;
    sd_id128_get_invocation;
}

macro_rules! app_specific_ids {
    ($($name:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(app_id: sd_id128_t, ret: *mut sd_id128_t) -> c_int {
            assert_return!(!ret.is_null(), neg(Errno::EINVAL));
            // SAFETY: a place for the result.
            unsafe { put_id(ret, id128::$name(app_id.into())) }
        }
    )*};
}

app_specific_ids! {
    sd_id128_get_machine_app_specific;
    sd_id128_get_boot_app_specific;
    sd_id128_get_invocation_app_specific;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_id128_get_app_specific(
    base: sd_id128_t,
    app_id: sd_id128_t,
    ret: *mut sd_id128_t,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe {
        put_id(
            ret,
            id128::sd_id128_get_app_specific(base.into(), app_id.into()),
        )
    }
}
