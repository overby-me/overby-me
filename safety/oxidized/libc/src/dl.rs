//! There is no dynamic linker, and nothing can be loaded: a library in C would bring glibc along, and two C libraries in one process do not work.
use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};

static FAILED: AtomicBool = AtomicBool::new(false);

#[no_mangle]
pub extern "C" fn dlopen(_name: *const c_char, _flags: c_int) -> *mut c_void {
    FAILED.store(true, Ordering::Relaxed);
    null_mut()
}

#[no_mangle]
pub extern "C" fn dlmopen(
    _namespace: core::ffi::c_long,
    name: *const c_char,
    flags: c_int,
) -> *mut c_void {
    dlopen(name, flags)
}

#[no_mangle]
pub extern "C" fn dlsym(_handle: *mut c_void, _name: *const c_char) -> *mut c_void {
    FAILED.store(true, Ordering::Relaxed);
    null_mut()
}

#[no_mangle]
pub extern "C" fn dlclose(_handle: *mut c_void) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn dlerror() -> *mut c_char {
    if FAILED.swap(false, Ordering::Relaxed) {
        c"this program is static and cannot load libraries"
            .as_ptr()
            .cast_mut()
    } else {
        null_mut()
    }
}

#[no_mangle]
pub extern "C" fn dladdr(_address: *const c_void, _info: *mut libc::Dl_info) -> c_int {
    0
}

/// There is one object, the program.
#[no_mangle]
pub unsafe extern "C" fn dl_iterate_phdr(
    f: Option<unsafe extern "C" fn(*mut libc::dl_phdr_info, usize, *mut c_void) -> c_int>,
    data: *mut c_void,
) -> c_int {
    let image = crate::start::image();
    let mut info: libc::dl_phdr_info = core::mem::zeroed();
    info.dlpi_addr = image.base as u64;
    info.dlpi_name = c"".as_ptr();
    info.dlpi_phdr = image.phdrs;
    info.dlpi_phnum = image.count as u16;
    info.dlpi_adds = 1;
    f.map_or(0, |f| {
        f(&raw mut info, size_of::<libc::dl_phdr_info>(), data)
    })
}
