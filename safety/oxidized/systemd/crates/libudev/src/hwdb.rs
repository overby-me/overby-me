use std::ffi::{CStr, c_char, c_uint};
use std::ptr;

use sd_basic::Errno;
use systemd_c::sd_hwdb::{sd_hwdb, sd_hwdb_enumerate, sd_hwdb_new, sd_hwdb_seek, sd_hwdb_unref};

use crate::list::{udev_list, udev_list_entry};
use crate::{failed, no, udev};

pub struct udev_hwdb {
    n_ref: u32,
    hwdb: *mut sd_hwdb,
    properties_list: Box<udev_list>,
}

impl Drop for udev_hwdb {
    fn drop(&mut self) {
        // SAFETY: a reference of our own.
        unsafe { sd_hwdb_unref(self.hwdb) };
    }
}

ref_unref!(udev_hwdb, udev_hwdb_ref, udev_hwdb_unref);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_hwdb_new(_udev: *mut udev) -> *mut udev_hwdb {
    let mut hwdb = ptr::null_mut();
    // SAFETY: a place for the result.
    let r = unsafe { sd_hwdb_new(&raw mut hwdb) };
    if r < 0 {
        return failed(r);
    }
    Box::into_raw(Box::new(udev_hwdb {
        n_ref: 1,
        hwdb,
        properties_list: udev_list::new(true),
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_hwdb_get_properties_list_entry(
    hwdb: *mut udev_hwdb,
    modalias: *const c_char,
    _flags: c_uint,
) -> *mut udev_list_entry {
    assert_return_errno!(!hwdb.is_null(), ptr::null_mut());
    assert_return_errno!(!modalias.is_null(), ptr::null_mut());
    let (mut key, mut value) = (ptr::null(), ptr::null());
    // SAFETY: a database, a C string, and places for the results, which are C strings.
    unsafe {
        let list = &mut (*hwdb).properties_list;
        list.cleanup();
        if sd_hwdb_seek((*hwdb).hwdb, modalias) >= 0 {
            while sd_hwdb_enumerate((*hwdb).hwdb, &raw mut key, &raw mut value) > 0 {
                list.add(CStr::from_ptr(key), Some(CStr::from_ptr(value)));
            }
        }
        let first = list.first();
        if first.is_null() {
            return no(Errno::ENODATA);
        }
        first
    }
}
