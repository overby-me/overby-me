//! `src/shared/idn-util.c`: libidn2 is loaded when it is needed.

use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr::null_mut;

use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, dlsym_table, log_debug};

const IDN2_OK: c_int = 0;
const IDN2_TOO_BIG_DOMAIN: c_int = -205;
const IDN2_TOO_BIG_LABEL: c_int = -206;
const IDN2_2HYPHEN: c_int = -301;
const IDN2_DISALLOWED: c_int = -304;

const IDN2_NFC_INPUT: c_int = 1;
const IDN2_TRANSITIONAL: c_int = 4;
const IDN2_NONTRANSITIONAL: c_int = 8;

dlsym_table! {
    struct LibIdn2("libidn2.so.0") {
        idn2_lookup_u8: fn(*const u8, *mut *mut u8, c_int) -> c_int,
        idn2_strerror: fn(c_int) -> *const c_char,
        idn2_to_unicode_8z8z: fn(*const c_char, *mut *mut c_char, c_int) -> c_int,
    }
}

impl LibIdn2 {
    /// # Safety
    /// `s` is null or a string that the library has allocated.
    unsafe fn take(s: *mut c_char) -> Option<CString> {
        if s.is_null() {
            return None;
        }
        // SAFETY: it is a string, see above.
        let copy = unsafe { CStr::from_ptr(s) }.to_owned();
        // SAFETY: the library allocates with malloc(), and nobody uses it after this.
        unsafe { libc::free(s.cast()) };
        Some(copy)
    }

    fn lookup(&self, name: &CStr, flags: c_int) -> std::result::Result<CString, c_int> {
        let mut t = null_mut();
        // SAFETY: the name ends with a NUL, and the pointer for the result is valid.
        let r = unsafe {
            (self.idn2_lookup_u8)(name.as_ptr().cast(), &raw mut t, IDN2_NFC_INPUT | flags)
        };
        // SAFETY: the library has left it null or allocated a string for the caller.
        let t = unsafe { Self::take(t.cast()) };
        t.filter(|_| r == IDN2_OK).ok_or(r)
    }

    fn to_unicode(&self, name: &CStr) -> std::result::Result<CString, c_int> {
        let mut s = null_mut();
        // SAFETY: the name ends with a NUL, and the pointer for the result is valid.
        let r = unsafe { (self.idn2_to_unicode_8z8z)(name.as_ptr(), &raw mut s, 0) };
        // SAFETY: the library has left it null or allocated a string for the caller.
        let s = unsafe { Self::take(s) };
        s.filter(|_| r == IDN2_OK).ok_or(r)
    }

    fn strerror(&self, r: c_int) -> String {
        // SAFETY: takes any number.
        let s = unsafe { (self.idn2_strerror)(r) };
        // SAFETY: the library returns a constant string, also for numbers that it does not know.
        unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
    }
}

/// The name as it is in the DNS. `None` if it is to be used as it is, also because the library is not there.
pub fn dns_name_apply_idna(name: &str) -> Result<Option<String>> {
    let lib = match LibIdn2::get(LOG_DEBUG) {
        Err(Errno::EOPNOTSUPP) => return Ok(None),
        r => r?,
    };
    let cname = CString::new(name).ok().ok_or(Errno::EINVAL)?;

    // IDNA 2008, and if that does not allow the characters, 2003.
    let t = lib
        .lookup(&cname, IDN2_NONTRANSITIONAL)
        .or_else(|r| match r {
            IDN2_DISALLOWED => lib.lookup(&cname, IDN2_TRANSITIONAL),
            r => Err(r),
        });
    let t = match t {
        Ok(t) => t,
        Err(r) => {
            log_debug!("idn2_lookup_u8(\"{name}\") failed: {r}/{}", lib.strerror(r));
            return match r {
                // IDNA 2008 forbids some names with two hyphens that do exist.
                IDN2_2HYPHEN => Ok(None),
                IDN2_TOO_BIG_DOMAIN | IDN2_TOO_BIG_LABEL => Err(Errno::ENOSPC),
                _ => Err(Errno::EINVAL),
            };
        }
    };
    let result = t.to_string_lossy().into_owned();
    log_debug!("idn2_lookup_u8: {name} → {result}");

    if !name.starts_with("xn--") {
        match lib.to_unicode(&t) {
            Err(r) => {
                log_debug!(
                    "idn2_to_unicode_8z8z(\"{result}\") failed: {r}/{}",
                    lib.strerror(r)
                );
                return Ok(None);
            }
            Ok(s) if s != cname => {
                let s = s.to_string_lossy();
                log_debug!("idn2 roundtrip failed: \"{name}\" → \"{result}\" → \"{s}\", ignoring.");
                return Ok(None);
            }
            Ok(_) => {}
        }
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns_domain::dns_name_equal;

    #[test]
    fn apply_idna() {
        if LibIdn2::get(LOG_DEBUG).is_err() {
            eprintln!("skipped: no libidn2.so.0");
            return;
        }
        for (name, expected) in [
            ("", ""),
            ("foo", "foo"),
            ("foo.", "foo"),
            ("foo.bar", "foo.bar"),
            ("foo.bar.", "foo.bar"),
            ("föö", "xn--f-1gaa"),
            ("föö.", "xn--f-1gaa"),
            ("föö.bär", "xn--f-1gaa.xn--br-via"),
            ("föö.bär.", "xn--f-1gaa.xn--br-via"),
            ("xn--f-1gaa.xn--br-via", "xn--f-1gaa.xn--br-via"),
        ] {
            let result = dns_name_apply_idna(name).unwrap().unwrap();
            assert_eq!(
                dns_name_equal(&result, expected),
                Ok(true),
                "{name}: {result}"
            );
        }
        // Versions of the library differ in whether they accept these.
        for name in [
            "_443._tcp.fedoraproject.org",
            "_443",
            "gateway",
            "_gateway",
            "r3---sn-ab5l6ne7.googlevideo.com",
        ] {
            dns_name_apply_idna(name).unwrap();
        }
    }
}
