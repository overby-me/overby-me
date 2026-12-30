//! `src/basic/dlfcn-util.c`: libraries that are only loaded when they are needed.

use std::ffi::{CStr, CString, c_char};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::errno::strerror;
use crate::{Errno, Result};

static BLOCKED: AtomicBool = AtomicBool::new(false);

/// From now on only what is loaded already can be opened. To be called before entering a namespace
/// whose files are not to be trusted.
pub fn block_dlopen() {
    BLOCKED.store(true, Ordering::Relaxed);
}

/// Whoever calls `dlopen()` without this module has to ask first.
pub fn dlopen_blocked() -> bool {
    BLOCKED.load(Ordering::Relaxed)
}

fn dlerror() -> Option<String> {
    // SAFETY: it takes nothing, and its state belongs to this thread.
    let e = unsafe { libc::dlerror() };
    // SAFETY: NULL, or a string that is valid until the next call of a dl*() function in this thread.
    unsafe { copy_string(e) }
}

/// A string that belongs to a library, `None` for NULL.
///
/// # Safety
///
/// The pointer has to be one of the two.
pub(crate) unsafe fn copy_string(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: up to the caller.
    let s = unsafe { CStr::from_ptr(p) };
    Some(s.to_string_lossy().into_owned())
}

/// The same for a string that is ours to free. It is erased, since it may be a password.
///
/// # Safety
///
/// The pointer has to be NULL, or a string from malloc() that nobody uses after this.
pub(crate) unsafe fn take_string(p: *mut c_char) -> Option<String> {
    // SAFETY: up to the caller.
    let s = unsafe { copy_string(p) }?;
    // SAFETY: not NULL, and so a string.
    let len = unsafe { libc::strlen(p) };
    // SAFETY: the string has this length.
    unsafe { libc::explicit_bzero(p.cast(), len) };
    // SAFETY: from malloc(), and only we have it.
    unsafe { libc::free(p.cast()) };
    Some(s)
}

/// A shared library, which stays loaded for good.
#[derive(Clone, Copy, Debug)]
pub struct Library(*mut libc::c_void);

// SAFETY: a handle can be used from any thread, and is never closed.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

impl Library {
    /// `dlopen_safe()`. The error comes with the text of dlerror(), if any.
    pub fn open(filename: &str) -> std::result::Result<Self, (Errno, Option<String>)> {
        Self::open_with_flags(filename, 0)
    }

    fn open_with_flags(
        filename: &str,
        flags: libc::c_int,
    ) -> std::result::Result<Self, (Errno, Option<String>)> {
        let name = CString::new(filename).map_err(|_e| (Errno::EINVAL, None))?;
        let blocked = dlopen_blocked();
        let flags = flags
            | libc::RTLD_NOW
            | libc::RTLD_NODELETE
            | if blocked { libc::RTLD_NOLOAD } else { 0 };
        Errno::clear();
        // SAFETY: the name is a valid string, and the libraries we name have harmless constructors.
        let dl = unsafe { libc::dlopen(name.as_ptr(), flags) };
        if !dl.is_null() {
            return Ok(Self(dl));
        }
        let errno = Errno::last();
        let error = dlerror();
        if blocked {
            log_debug!(
                "Refusing loading of '{filename}', as loading further dlopen() modules has been blocked.: {}",
                strerror(Errno::EPERM)
            );
            return Err((Errno::EPERM, None));
        }
        Err((
            if errno == Errno::from_raw(0) {
                Errno::ENOPKG
            } else {
                errno
            },
            error,
        ))
    }

    /// `dlopen_verbose()`: `EOPNOTSUPP` if the library is not there.
    pub fn open_verbose(filename: &str, log_level: i32) -> Result<Self> {
        let dl = Self::open(filename).map_err(|(e, error)| {
            let error = error.unwrap_or_else(|| strerror(e));
            log_full!(
                log_level,
                "Shared library '{filename}' is not available: {error}"
            );
            Errno::EOPNOTSUPP
        })?;
        log_debug!("Loaded shared library '{filename}' via dlopen().");
        Ok(dl)
    }

    /// Only if it is in this process already.
    pub fn open_loaded(filename: &str, log_level: i32) -> Result<Self> {
        Self::open_with_flags(filename, libc::RTLD_NOLOAD).map_err(|_e| {
            log_full!(log_level, "Shared library '{filename}' is not loaded.");
            Errno::EOPNOTSUPP
        })
    }

    /// The address of a symbol, `ELIBBAD` if there is no such thing. Use `dlsym_table!` rather than
    /// casting it by hand.
    pub fn symbol(&self, symbol: &str, log_level: i32) -> Result<*mut libc::c_void> {
        let name = CString::new(symbol).map_err(|_e| Errno::EINVAL)?;
        // SAFETY: the handle is valid and the name a string.
        let p = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        if p.is_null() {
            log_full!(
                log_level,
                "Can't find symbol {symbol}: {}",
                dlerror().unwrap_or_default()
            );
            return Err(Errno::ELIBBAD);
        }
        Ok(p)
    }
}

/// `dlopen_many_sym_or_warn()`: loads once, and tries again next time if that failed.
pub fn load_once<T>(
    cell: &'static OnceLock<T>,
    load: impl FnOnce() -> Result<T>,
) -> Result<&'static T> {
    if let Some(t) = cell.get() {
        return Ok(t);
    }
    let t = load()?;
    Ok(cell.get_or_init(|| t))
}

/// Declares a struct with a function pointer per symbol, and `fn get(log_level) -> Result<&'static
/// Self>`, which loads the library at the first call. The library has to be described in `dlopen_note`, or `without note` given,
/// or `loaded already`, which loads nothing.
///
/// ```ignore
/// dlsym_table! {
///     pub struct LibM("libm.so.6") {
///         cos: fn(f64) -> f64,
///     }
/// }
/// ```
#[macro_export]
macro_rules! dlsym_table {
    ($(#[$meta:meta])* $vis:vis struct $name:ident($file:tt $(, $($how:ident)+)?) {
        $($symbol:ident: fn($($arg:ty),* $(; $($var:tt)+)?) $(-> $ret:ty)?),+ $(,)?
    }) => {
        $(#[$meta])*
        $vis struct $name { $($vis $symbol: unsafe extern "C" fn($($arg),* $(, $($var)+)?) $(-> $ret)?),+ }

        impl $name {
            $vis fn get(log_level: i32) -> $crate::Result<&'static Self> {
                $crate::__dlsym_table_note!($file $($($how)+)?);
                static CELL: std::sync::OnceLock<$name> = std::sync::OnceLock::new();
                $crate::dlfcn_util::load_once(&CELL, || {
                    let library = $crate::__dlsym_table_open!($file, log_level $($($how)+)?)?;
                    Ok(Self {
                        $($symbol: {
                            let p = library.symbol(stringify!($symbol), log_level)?;
                            // SAFETY: the declaration above is that of the library's header.
                            unsafe {
                                std::mem::transmute::<
                                    *mut libc::c_void,
                                    unsafe extern "C" fn($($arg),* $(, $($var)+)?) $(-> $ret)?,
                                >(p)
                            }
                        }),+
                    })
                })
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dlsym_table_note {
    ($file:tt) => {
        $crate::dlopen_note!($file, suggested)
    };
    ($file:tt $($how:ident)+) => {};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dlsym_table_open {
    ($file:tt, $log_level:ident loaded already) => {
        $crate::dlfcn_util::Library::open_loaded($file, $log_level)
    };
    ($file:tt, $log_level:ident $(without note)?) => {
        $crate::dlfcn_util::Library::open_verbose($file, $log_level)
    };
}

#[cfg(test)]
mod tests {
    use super::{copy_string, take_string};
    use crate::log::LOG_DEBUG;

    dlsym_table! {
        struct LibM("libm.so.6", without note) {
            cos: fn(f64) -> f64,
        }
    }
    dlsym_table! {
        #[expect(dead_code, reason = "nobody gets one")]
        struct Incomplete("libm.so.6", without note) {
            there_is_no_such_function: fn(),
        }
    }
    dlsym_table! {
        #[expect(dead_code, reason = "nobody gets one")]
        struct Missing("libthere-is-no-such-library.so.1", without note) {
            f: fn(),
        }
    }

    #[test]
    fn strings_of_libraries() {
        // SAFETY: a string, and NULL.
        let copies = unsafe { [copy_string(c"abc".as_ptr()), copy_string(std::ptr::null())] };
        assert_eq!(copies, [Some("abc".to_owned()), None]);
        // SAFETY: strdup() returns a string from malloc(), which only this function has.
        assert_eq!(
            unsafe { take_string(libc::strdup(c"abc".as_ptr())) }.as_deref(),
            Some("abc")
        );
        // SAFETY: NULL is fine.
        assert_eq!(unsafe { take_string(std::ptr::null_mut()) }, None);
    }

    #[test]
    #[cfg_attr(libc_in_rust, ignore = "a static program loads no libraries")]
    fn symbols() {
        let m = LibM::get(LOG_DEBUG).unwrap();
        // SAFETY: a pure function.
        assert_eq!(unsafe { (m.cos)(0.0) }, 1.0);
        assert_eq!(
            Incomplete::get(LOG_DEBUG).err(),
            Some(crate::Errno::ELIBBAD)
        );
        assert_eq!(
            Missing::get(LOG_DEBUG).err(),
            Some(crate::Errno::EOPNOTSUPP)
        );
    }
}
