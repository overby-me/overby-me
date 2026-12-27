//! `src/shared/idn-util.c`: libidn2, which is loaded when it is needed.

use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr::null_mut;

use sd_basic::{Errno, Result, dlsym_table, log_debug};

pub use libsystemd_network::idn_util::dns_name_apply_idna;

const IDN2_OK: c_int = 0;

dlsym_table! {
    struct LibIdn2("libidn2.so.0") {
        idn2_strerror: fn(c_int) -> *const c_char,
        idn2_to_unicode_8z8z: fn(*const c_char, *mut *mut c_char, c_int) -> c_int,
    }
}

/// `EOPNOTSUPP` if there is no such library.
pub fn dlopen_idn(log_level: i32) -> Result {
    LibIdn2::get(log_level).map(|_| ())
}

/// The Unicode form of a label or name that may be in the form for the DNS. `EUCLEAN` if it is not valid.
pub fn idn2_to_unicode(name: &[u8], log_level: i32) -> Result<String> {
    let lib = LibIdn2::get(log_level)?;
    let name = CString::new(name).map_err(|_e| Errno::EINVAL)?;
    let mut s = null_mut();
    // SAFETY: the name is a string. The result is one that is ours if the function succeeds.
    let r = unsafe { (lib.idn2_to_unicode_8z8z)(name.as_ptr(), &raw mut s, 0) };
    if r != IDN2_OK || s.is_null() {
        // SAFETY: it takes any number.
        let e = unsafe { (lib.idn2_strerror)(r) };
        // SAFETY: a constant of the library, also for numbers it does not know.
        let e = unsafe { CStr::from_ptr(e) };
        log_debug!("Failed to undo IDNA: {}", e.to_string_lossy());
        return Err(Errno::EUCLEAN);
    }
    // SAFETY: the function has succeeded, so this is a string.
    let copy = unsafe { CStr::from_ptr(s) }.to_owned();
    // SAFETY: the library got it from malloc() for us, and it is not used again.
    unsafe { libc::free(s.cast()) };
    copy.into_string().map_err(|_e| Errno::EUCLEAN)
}

#[cfg(test)]
#[path = "tests/idn_util.rs"]
mod tests;
