//! `sd-hwdb.h`

use std::ffi::{CStr, c_char, c_int};

use sd_basic::{Errno, Result};
// The struct below has the name of the crate.
use ::sd_hwdb::Hwdb;

use crate::ffi::{IntoC, assert_return, neg, ref_unref};

pub struct sd_hwdb {
    n_ref: u32,
    hwdb: Hwdb,
}

ref_unref!(sd_hwdb, sd_hwdb_ref, sd_hwdb_unref);

/// # Safety
///
/// `ret` is valid for writes.
unsafe fn put_new(ret: *mut *mut sd_hwdb, hwdb: Result<Hwdb>) -> c_int {
    hwdb.map(|hwdb| {
        let new = Box::into_raw(Box::new(sd_hwdb { n_ref: 1, hwdb }));
        // SAFETY: see above.
        unsafe { ret.write(new) };
    })
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_hwdb_new(ret: *mut *mut sd_hwdb) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { put_new(ret, Hwdb::new()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_hwdb_new_from_path(
    path: *const c_char,
    ret: *mut *mut sd_hwdb,
) -> c_int {
    // SAFETY: a C string or NULL.
    let path = unsafe { crate::ffi::opt_str(path) };
    assert_return!(
        !matches!(path, Ok(None | Some(""))) && !ret.is_null(),
        neg(Errno::EINVAL)
    );
    let hwdb = path.and_then(|path| Hwdb::new_from_path(path.unwrap_or_default()));
    // SAFETY: a place for the result.
    unsafe { put_new(ret, hwdb) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_hwdb_get(
    hwdb: *mut sd_hwdb,
    modalias: *const c_char,
    key: *const c_char,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!hwdb.is_null(), neg(Errno::EINVAL));
    assert_return!(!modalias.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a database, strings of which only the key may be NULL, and a place for the result.
    unsafe {
        let modalias = CStr::from_ptr(modalias).to_bytes();
        let key = if key.is_null() {
            &[]
        } else {
            CStr::from_ptr(key).to_bytes()
        };
        (*hwdb)
            .hwdb
            .get_cstr(modalias, key)
            .map(|value| ret.write(value.as_ptr()))
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_hwdb_seek(hwdb: *mut sd_hwdb, modalias: *const c_char) -> c_int {
    assert_return!(!hwdb.is_null(), neg(Errno::EINVAL));
    assert_return!(!modalias.is_null(), neg(Errno::EINVAL));
    // SAFETY: a database and a C string.
    unsafe { (*hwdb).hwdb.seek(CStr::from_ptr(modalias).to_bytes()) }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_hwdb_enumerate(
    hwdb: *mut sd_hwdb,
    ret_key: *mut *const c_char,
    ret_value: *mut *const c_char,
) -> c_int {
    assert_return!(!hwdb.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret_key.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret_value.is_null(), neg(Errno::EINVAL));
    // SAFETY: a database, and places for the results.
    unsafe {
        (*hwdb)
            .hwdb
            .enumerate_cstr()
            .map(|property| {
                property.is_some_and(|(key, value)| {
                    ret_key.write(key.as_ptr());
                    ret_value.write(value.as_ptr());
                    true
                })
            })
            .into_c()
    }
}
