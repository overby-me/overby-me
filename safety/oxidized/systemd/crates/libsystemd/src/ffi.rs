//! Between C's arguments and Rust's.

use std::borrow::Cow;
use std::ffi::{CStr, VaList, c_char, c_int};
use std::mem::ManuallyDrop;
use std::ptr;

use sd_basic::path_util::path_from_bytes;
use sd_basic::{Errno, Result};

/// A mistake of the caller. As in C it is logged at debug level, and the function returns an error.
macro_rules! assert_return {
    ($condition:expr, $error:expr) => {
        if !$condition {
            sd_basic::log_debug!(
                "Assertion '{}' failed at {}:{}. Ignoring.",
                stringify!($condition),
                file!(),
                line!()
            );
            return $error;
        }
    };
}
pub(crate) use assert_return;

pub(crate) const fn neg(e: Errno) -> c_int {
    -(e as c_int)
}

/// What C returns: a negative errno, or what the function says about its success.
pub(crate) trait IntoC {
    fn into_c(self) -> c_int;
}

impl IntoC for () {
    fn into_c(self) -> c_int {
        0
    }
}

impl IntoC for bool {
    fn into_c(self) -> c_int {
        self.into()
    }
}

impl IntoC for c_int {
    fn into_c(self) -> c_int {
        self
    }
}

impl<T: IntoC> IntoC for Result<T> {
    fn into_c(self) -> c_int {
        self.map_or_else(neg, IntoC::into_c)
    }
}

/// `None` for NULL. Text that is not UTF-8 is `EINVAL`: C passes it on, but no name that the library knows has any.
///
/// # Safety
///
/// `s` is NULL or a C string that outlives the result.
pub(crate) unsafe fn opt_str<'a>(s: *const c_char) -> Result<Option<&'a str>> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: see above.
    let s = unsafe { CStr::from_ptr(s) };
    s.to_str().map(Some).map_err(|_e| Errno::EINVAL)
}

/// Something to look for among names of the kernel and of udev. None of them has the character that replaces what is not UTF-8, so
/// that is not found, as in C.
///
/// # Safety
///
/// `s` is a C string that outlives the result.
pub(crate) unsafe fn text<'a>(s: *const c_char) -> Cow<'a, str> {
    // SAFETY: see above.
    unsafe { CStr::from_ptr(s) }.to_string_lossy()
}

/// A path, which need not be UTF-8. What opens it uses `path_to_bytes()`.
///
/// # Safety
///
/// `s` is a C string that outlives the result.
pub(crate) unsafe fn path_text<'a>(s: *const c_char) -> Cow<'a, str> {
    // SAFETY: see above.
    path_from_bytes(unsafe { CStr::from_ptr(s) }.to_bytes())
}

/// Writes to where the caller wants the result, if it does.
///
/// # Safety
///
/// `ret` is NULL or valid for writes.
pub(crate) unsafe fn put<T>(ret: *mut T, value: T) {
    if !ret.is_null() {
        // SAFETY: see above.
        unsafe { ret.write(value) };
    }
}

/// An array of `n` elements that `free()` accepts, never NULL.
fn malloc_array<T>(n: usize) -> Result<*mut T> {
    let size = n.checked_mul(size_of::<T>()).ok_or(Errno::ENOMEM)?;
    // SAFETY: any size will do. malloc() aligns for every type that is used here.
    let p = unsafe { libc::malloc(size.max(1)) };
    if p.is_null() {
        return Err(Errno::ENOMEM);
    }
    Ok(p.cast())
}

/// A copy for the caller to free. Nothing after a NUL byte would arrive, so there must be none.
pub(crate) fn strdup(s: impl AsRef<[u8]>) -> Result<*mut c_char> {
    let s = s.as_ref();
    debug_assert!(!s.contains(&0), "a NUL byte in a C string");
    let p = malloc_array::<u8>(s.len() + 1)?;
    // SAFETY: there is room for the string and the NUL byte.
    unsafe {
        ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
        p.add(s.len()).write(0);
    }
    Ok(p.cast())
}

/// Frees what is in it unless it was completed, so that an allocation that fails in the middle leaks nothing.
struct PartialStrv(*mut *mut c_char, usize);

impl Drop for PartialStrv {
    fn drop(&mut self) {
        // SAFETY: the first `self.1` elements are strings of strdup(), and the array is one of malloc_array().
        unsafe {
            for i in 0..self.1 {
                libc::free(self.0.add(i).read().cast());
            }
            libc::free(self.0.cast());
        }
    }
}

/// A list that ends with NULL. The caller frees it and each string in it.
pub(crate) fn strv<S: AsRef<[u8]>>(l: &[S]) -> Result<*mut *mut c_char> {
    let mut a = PartialStrv(malloc_array(l.len() + 1)?, 0);
    for s in l {
        let s = strdup(s)?;
        // SAFETY: there is room for all strings and the NULL.
        unsafe { a.0.add(a.1).write(s) };
        a.1 += 1;
    }
    // SAFETY: likewise.
    unsafe { a.0.add(a.1).write(ptr::null_mut()) };
    Ok(ManuallyDrop::new(a).0)
}

/// A copy of the elements, for the caller to free.
pub(crate) fn array<T: Copy>(l: &[T]) -> Result<*mut T> {
    let p = malloc_array(l.len())?;
    // SAFETY: there is room for as many.
    unsafe { ptr::copy_nonoverlapping(l.as_ptr(), p, l.len()) };
    Ok(p)
}

unsafe extern "C" {
    fn vasprintf(strp: *mut *mut c_char, format: *const c_char, ap: VaList<'_>) -> c_int;
}

/// The text that `printf()` would print, or NULL if there is no format, and its length.
pub(crate) struct Formatted(*mut c_char, usize);

impl Formatted {
    /// # Safety
    ///
    /// `format` is NULL or a C string, and the arguments fit it.
    pub(crate) unsafe fn new(format: *const c_char, ap: VaList<'_>) -> Result<Self> {
        let mut s = ptr::null_mut();
        if format.is_null() {
            return Ok(Self(s, 0));
        }
        // SAFETY: see above.
        let n = unsafe { vasprintf(&raw mut s, format, ap) };
        match usize::try_from(n) {
            Ok(n) => Ok(Self(s, n)),
            Err(_) => Err(Errno::ENOMEM),
        }
    }

    /// Unlike `strlen()` with what comes after a NUL byte.
    pub(crate) const fn len(&self) -> usize {
        self.1
    }

    pub(crate) const fn as_ptr(&self) -> *const c_char {
        self.0
    }

    /// For the caller to free.
    pub(crate) fn into_raw(self) -> *mut c_char {
        ManuallyDrop::new(self).0
    }
}

impl Drop for Formatted {
    fn drop(&mut self) {
        // SAFETY: NULL or from vasprintf().
        unsafe { libc::free(self.0.cast()) };
    }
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
pub(crate) use ref_unref;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strv_ends_with_null() {
        let l = strv(&["a", "", "bc"]).unwrap();
        // SAFETY: what strv() promises.
        unsafe {
            for (i, want) in [c"a", c"", c"bc"].into_iter().enumerate() {
                assert_eq!(CStr::from_ptr(l.add(i).read()), want);
                libc::free(l.add(i).read().cast());
            }
            assert!(l.add(3).read().is_null());
            libc::free(l.cast());
        }
    }

    #[test]
    fn empty_array_can_be_freed() {
        let p = array::<u32>(&[]).unwrap();
        assert!(!p.is_null());
        // SAFETY: from malloc().
        unsafe { libc::free(p.cast()) };
    }

    #[test]
    fn errors_are_negative() {
        assert_eq!(Err::<(), _>(Errno::ENXIO).into_c(), -libc::ENXIO);
        assert_eq!(Ok(true).into_c(), 1);
        assert_eq!(Ok(()).into_c(), 0);
    }
}
