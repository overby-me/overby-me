//! libfido2 with the software token in the place of a device

use std::ffi::{CStr, c_char, c_int, c_uchar, c_void};

use sd_basic::dlsym_table;
use sd_basic::log::LOG_DEBUG;

use crate::library::{Device, FidoDev};
use crate::rust::frame::Transport;
use crate::{Error, Result};

type Str = *const c_char;

/// `fido_dev_io_t`
#[repr(C)]
struct Io {
    open: unsafe extern "C" fn(Str) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void),
    read: unsafe extern "C" fn(*mut c_void, *mut c_uchar, usize, c_int) -> c_int,
    write: unsafe extern "C" fn(*mut c_void, *const c_uchar, usize) -> c_int,
}

dlsym_table! {
    struct LibFido2("libfido2.so.1", without note) {
        fido_dev_set_io_functions: fn(*mut FidoDev, *const Io) -> c_int,
        fido_strerr: fn(c_int) -> Str,
    }
}

fn library() -> &'static LibFido2 {
    LibFido2::get(LOG_DEBUG).expect("libfido2.so.1 has to be in $LD_LIBRARY_PATH")
}

/// The path is the address of the [`Transport`].
unsafe extern "C" fn open(path: Str) -> *mut c_void {
    // SAFETY: the library passes on what it was given.
    let path = unsafe { CStr::from_ptr(path) }.to_str().unwrap();
    std::ptr::with_exposed_provenance_mut(path.parse().unwrap())
}

unsafe extern "C" fn close(_: *mut c_void) {}

unsafe extern "C" fn read<T: Transport>(
    a: *mut c_void,
    buf: *mut c_uchar,
    size: usize,
    _ms: c_int,
) -> c_int {
    // SAFETY: whoever called `with_device()` has it, and nobody else uses it.
    let a = unsafe { &mut *a.cast::<T>() };
    // SAFETY: a buffer of that size
    let buf = unsafe { std::slice::from_raw_parts_mut(buf, size) };
    a.read(buf).map_or(-1, |()| size as c_int)
}

unsafe extern "C" fn write<T: Transport>(
    a: *mut c_void,
    buf: *const c_uchar,
    size: usize,
) -> c_int {
    // SAFETY: as above
    let a = unsafe { &mut *a.cast::<T>() };
    // SAFETY: as above
    let buf = unsafe { std::slice::from_raw_parts(buf, size) };
    a.write(buf).map_or(-1, |()| size as c_int)
}

pub fn error_name(code: i32) -> String {
    // SAFETY: any number is allowed, and the result is a constant string.
    let name = unsafe { CStr::from_ptr((library().fido_strerr)(code)) };
    name.to_str().unwrap().to_owned()
}

/// `f` gets the token, open.
pub fn with_device<T: Transport, R>(a: &mut T, f: impl FnOnce(Result<Device>) -> R) -> R {
    let io = Io {
        open,
        close,
        read: read::<T>,
        write: write::<T>,
    };
    let path = std::ptr::from_mut(a).expose_provenance().to_string();
    let set = library().fido_dev_set_io_functions;
    f(Device::open_after(&path, |d| {
        // SAFETY: the device is valid, and the functions are copied.
        match unsafe { set(d, &raw const io) } {
            0 => Ok(()),
            _ => Err(Error::INTERNAL),
        }
    }))
}
