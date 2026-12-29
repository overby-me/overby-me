//! `bus-error.c`

use std::ffi::{CStr, VaList, c_char, c_int};
use std::sync::{Mutex, PoisonError};

use ::sd_bus::error::bus_error_name_to_errno as builtin_name_to_errno;
use sd_basic::errno::{errno_from_name, errno_to_name};
use sd_basic::utf8::utf8_escape_non_printable;

use super::types::{ErrorMaps, sd_bus_error, sd_bus_error_map};
use super::util::*;
use crate::ffi::Formatted;

pub(super) const SD_BUS_ERROR_ACCESS_DENIED: &CStr = c"org.freedesktop.DBus.Error.AccessDenied";
pub(super) const SD_BUS_ERROR_DISCONNECTED: &CStr = c"org.freedesktop.DBus.Error.Disconnected";
pub(super) const SD_BUS_ERROR_FAILED: &CStr = c"org.freedesktop.DBus.Error.Failed";
pub(super) const SD_BUS_ERROR_INCONSISTENT_MESSAGE: &CStr =
    c"org.freedesktop.DBus.Error.InconsistentMessage";
pub(super) const SD_BUS_ERROR_INVALID_ARGS: &CStr = c"org.freedesktop.DBus.Error.InvalidArgs";
pub(super) const SD_BUS_ERROR_INVALID_SIGNATURE: &CStr =
    c"org.freedesktop.DBus.Error.InvalidSignature";
pub(super) const SD_BUS_ERROR_NO_MEMORY: &CStr = c"org.freedesktop.DBus.Error.NoMemory";
pub(super) const SD_BUS_ERROR_NO_REPLY: &CStr = c"org.freedesktop.DBus.Error.NoReply";
pub(super) const SD_BUS_ERROR_PROPERTY_READ_ONLY: &CStr =
    c"org.freedesktop.DBus.Error.PropertyReadOnly";
pub(super) const SD_BUS_ERROR_TIMEOUT: &CStr = c"org.freedesktop.DBus.Error.Timeout";
pub(super) const SD_BUS_ERROR_UNKNOWN_INTERFACE: &CStr =
    c"org.freedesktop.DBus.Error.UnknownInterface";
pub(super) const SD_BUS_ERROR_UNKNOWN_METHOD: &CStr = c"org.freedesktop.DBus.Error.UnknownMethod";
pub(super) const SD_BUS_ERROR_UNKNOWN_OBJECT: &CStr = c"org.freedesktop.DBus.Error.UnknownObject";
pub(super) const SD_BUS_ERROR_UNKNOWN_PROPERTY: &CStr =
    c"org.freedesktop.DBus.Error.UnknownProperty";
pub(super) const SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN: &CStr =
    c"org.freedesktop.DBus.Error.UnixProcessIdUnknown";

const BUS_ERROR_OOM: sd_bus_error =
    sd_bus_error::constant(SD_BUS_ERROR_NO_MEMORY, c"Out of memory");
const BUS_ERROR_FAILED: sd_bus_error =
    sd_bus_error::constant(SD_BUS_ERROR_FAILED, c"Operation failed");

/// So that nobody makes a table without the macros.
const BUS_ERROR_MAP_END_MARKER: c_int = -(b'x' as c_int);

static ADDITIONAL_ERROR_MAPS: ErrorMaps = ErrorMaps(Mutex::new(Vec::new()));

unsafe extern "C" {
    /// GNU's: the result is a constant for what it knows, and `buf` otherwise.
    fn strerror_r(error: c_int, buf: *mut c_char, n: usize) -> *mut c_char;
}

/// The entries of a table before its end marker.
unsafe fn entries(map: *const sd_bus_error_map) -> impl Iterator<Item = *const sd_bus_error_map> {
    let mut m = map;
    std::iter::from_fn(move || {
        // SAFETY: a table ends with the marker, and nothing after it is read.
        unsafe {
            let this = m;
            if (*this).code == BUS_ERROR_MAP_END_MARKER {
                return None;
            }
            m = m.add(1);
            Some(this)
        }
    })
}

unsafe fn bus_error_name_to_errno(name: *const c_char) -> c_int {
    let s = cs(name);
    if let Some(errno) = s.strip_prefix(b"System.Error.") {
        // Not as an `Errno`, which does not know the newest ones.
        let errno = str::from_utf8(errno).ok().and_then(errno_from_name);
        return errno.unwrap_or(EIO);
    }
    let maps = ADDITIONAL_ERROR_MAPS
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for map in maps.iter() {
        for m in entries(*map) {
            if streq((*m).name, name) {
                assert!((*m).code > 0, "checked when the table was added");
                return (*m).code;
            }
        }
    }
    str::from_utf8(s).map_or(EIO, |s| builtin_name_to_errno(s) as c_int)
}

const fn errno_to_bus_error_const(error: c_int) -> sd_bus_error {
    let (name, message) = match error {
        ENOMEM => return BUS_ERROR_OOM,
        EPERM | EACCES => (SD_BUS_ERROR_ACCESS_DENIED, c"Access denied"),
        EINVAL => (SD_BUS_ERROR_INVALID_ARGS, c"Invalid argument"),
        ESRCH => (SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN, c"No such process"),
        ENOENT => (
            c"org.freedesktop.DBus.Error.FileNotFound",
            c"File not found",
        ),
        EEXIST => (c"org.freedesktop.DBus.Error.FileExists", c"File exists"),
        ETIMEDOUT | ETIME => (SD_BUS_ERROR_TIMEOUT, c"Timed out"),
        EIO => (c"org.freedesktop.DBus.Error.IOError", c"Input/output error"),
        ENETRESET | ECONNABORTED | ECONNRESET => (SD_BUS_ERROR_DISCONNECTED, c"Disconnected"),
        EOPNOTSUPP => (c"org.freedesktop.DBus.Error.NotSupported", c"Not supported"),
        EADDRNOTAVAIL => (
            c"org.freedesktop.DBus.Error.BadAddress",
            c"Address not available",
        ),
        ENOBUFS => (
            c"org.freedesktop.DBus.Error.LimitsExceeded",
            c"Limits exceeded",
        ),
        EADDRINUSE => (
            c"org.freedesktop.DBus.Error.AddressInUse",
            c"Address in use",
        ),
        EBADMSG => (SD_BUS_ERROR_INCONSISTENT_MESSAGE, c"Inconsistent message"),
        _ => return sd_bus_error::NULL,
    };
    sd_bus_error::constant(name, message)
}

/// The name for an errno, without a message that fits. The error was NULL before.
unsafe fn set_name_for_errno(e: *mut sd_bus_error, error: c_int) -> bool {
    *e = errno_to_bus_error_const(error);
    if !(*e).name.is_null() {
        return true;
    }
    // No part of a name may start with a digit, so an errno without a name has none here either.
    let Some(name) = errno_to_name(error) else {
        *e = BUS_ERROR_FAILED;
        return true;
    };
    let name = to_c(format!("System.Error.{name}"));
    if name.is_null() {
        *e = BUS_ERROR_OOM;
        return false;
    }
    (*e).name = name;
    (*e)._need_free = 1;
    true
}

pub(super) unsafe fn bus_error_is_dirty(e: *const sd_bus_error) -> bool {
    !e.is_null() && (!(*e).name.is_null() || !(*e).message.is_null() || (*e)._need_free != 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_free(e: *mut sd_bus_error) {
    if e.is_null() {
        return;
    }
    if (*e)._need_free > 0 {
        free((*e).name);
        free((*e).message);
    }
    *e = sd_bus_error::NULL;
}

/// Everything that is set has an errno.
unsafe fn negative(name: *const c_char) -> c_int {
    let r = bus_error_name_to_errno(name);
    assert!(r > 0, "an error that is none");
    -r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_set(
    e: *mut sd_bus_error,
    name: *const c_char,
    message: *const c_char,
) -> c_int {
    if name.is_null() {
        return 0;
    }
    if !e.is_null() {
        assert_return!(!bus_error_is_dirty(e), -EINVAL);
        (*e).name = strdup(name);
        if (*e).name.is_null() {
            *e = BUS_ERROR_OOM;
            return -ENOMEM;
        }
        // Without memory for the message there is at least the name.
        (*e).message = strdup(message);
        (*e)._need_free = 1;
    }
    negative(name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_setfv(
    e: *mut sd_bus_error,
    name: *const c_char,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    if name.is_null() {
        return 0;
    }
    if !e.is_null() {
        assert_return!(!bus_error_is_dirty(e), -EINVAL);
        (*e).name = strdup(name);
        if (*e).name.is_null() {
            *e = BUS_ERROR_OOM;
            return -ENOMEM;
        }
        if let Ok(message) = Formatted::new(format, ap)
            && let Some(message) = opt_cs(message.as_ptr())
        {
            (*e).message = to_c(utf8_escape_non_printable(message));
        }
        (*e)._need_free = 1;
    }
    negative(name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_setf(
    e: *mut sd_bus_error,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> c_int {
    if format.is_null() {
        sd_bus_error_set(e, name, format)
    } else {
        sd_bus_error_setfv(e, name, format, args)
    }
}

/// `sd_bus_error_setf()` for the library itself.
pub(super) unsafe fn bus_error_set(e: *mut sd_bus_error, name: &CStr, message: &str) -> c_int {
    // Where printf() writes a NUL byte the text ends.
    let message = message.split('\0').next().unwrap_or_default();
    let message = Owned::<c_char>(to_c(utf8_escape_non_printable(message)));
    sd_bus_error_set(e, name.as_ptr(), message.0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_copy(
    dest: *mut sd_bus_error,
    e: *const sd_bus_error,
) -> c_int {
    if sd_bus_error_is_set(e) == 0 {
        return 0;
    }
    if !dest.is_null() {
        assert_return!(!bus_error_is_dirty(dest), -EINVAL);
        if (*e)._need_free == 0 {
            *dest = *e;
        } else {
            (*dest).name = strdup((*e).name);
            if (*dest).name.is_null() {
                *dest = BUS_ERROR_OOM;
                return -ENOMEM;
            }
            (*dest).message = strdup((*e).message);
            (*dest)._need_free = 1;
        }
    }
    -bus_error_name_to_errno((*e).name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_move(dest: *mut sd_bus_error, e: *mut sd_bus_error) -> c_int {
    if sd_bus_error_is_set(e) == 0 {
        if !dest.is_null() {
            *dest = sd_bus_error::NULL;
        }
        return 0;
    }
    let r = -bus_error_name_to_errno((*e).name);
    if dest.is_null() {
        sd_bus_error_free(e);
    } else {
        *dest = *e;
        *e = sd_bus_error::NULL;
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_set_const(
    e: *mut sd_bus_error,
    name: *const c_char,
    message: *const c_char,
) -> c_int {
    if name.is_null() {
        return 0;
    }
    if !e.is_null() {
        assert_return!(!bus_error_is_dirty(e), -EINVAL);
        *e = sd_bus_error {
            name,
            message,
            _need_free: 0,
        };
    }
    -bus_error_name_to_errno(name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_is_set(e: *const sd_bus_error) -> c_int {
    (!e.is_null() && !(*e).name.is_null()).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_has_name(
    e: *const sd_bus_error,
    name: *const c_char,
) -> c_int {
    (!e.is_null() && streq_ptr((*e).name, name)).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_has_names_sentinel(
    e: *const sd_bus_error,
    mut args: ...
) -> c_int {
    if sd_bus_error_is_set(e) == 0 {
        return 0;
    }
    loop {
        let p = args.next_arg::<*const c_char>();
        if p.is_null() {
            return 0;
        }
        if streq(p, (*e).name) {
            return 1;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_get_errno(e: *const sd_bus_error) -> c_int {
    if sd_bus_error_is_set(e) == 0 {
        return 0;
    }
    bus_error_name_to_errno((*e).name)
}

/// Makes the text of the errno the message. A constant error stays one if the text is a constant.
unsafe fn bus_error_strerror(e: *mut sd_bus_error, error: c_int) {
    let mut buf = [0; 1024];
    let x = strerror_r(error, buf.as_mut_ptr(), buf.len());
    if (*e)._need_free <= 0 {
        if !std::ptr::eq(x, buf.as_ptr()) {
            (*e).message = x;
            return;
        }
        let name = strdup((*e).name);
        if name.is_null() {
            return;
        }
        (*e).name = name;
        (*e).message = std::ptr::null();
        (*e)._need_free = 1;
    }
    let message = strdup(x);
    if !message.is_null() {
        free((*e).message);
        (*e).message = message;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_set_errno(e: *mut sd_bus_error, error: c_int) -> c_int {
    let error = error.wrapping_abs();
    if e.is_null() {
        return -error;
    }
    if error == 0 {
        return 0;
    }
    assert_return!(!bus_error_is_dirty(e), -EINVAL);
    if set_name_for_errno(e, error) {
        bus_error_strerror(e, error);
    }
    -error
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_set_errnofv(
    e: *mut sd_bus_error,
    error: c_int,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let error = error.wrapping_abs();
    if e.is_null() {
        return -error;
    }
    if error == 0 {
        return 0;
    }
    assert_return!(!bus_error_is_dirty(e), -EINVAL);
    let saved_errno = nix::errno::Errno::last_raw();
    let r = set_errno_and_message(e, error, format, ap);
    nix::errno::Errno::set_raw(saved_errno);
    r
}

unsafe fn set_errno_and_message(
    e: *mut sd_bus_error,
    error: c_int,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    if !set_name_for_errno(e, error) {
        return -ENOMEM;
    }
    if !format.is_null() {
        // For %m.
        nix::errno::Errno::set_raw(error);
        if let Ok(message) = Formatted::new(format, ap) {
            let name = if (*e)._need_free > 0 {
                (*e).name
            } else {
                strdup((*e).name)
            };
            if !name.is_null() {
                *e = sd_bus_error {
                    name,
                    message: message.into_raw(),
                    _need_free: 1,
                };
                return -error;
            }
        }
    }
    bus_error_strerror(e, error);
    -error
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_set_errnof(
    e: *mut sd_bus_error,
    error: c_int,
    format: *const c_char,
    args: ...
) -> c_int {
    if format.is_null() {
        sd_bus_error_set_errno(e, error)
    } else {
        sd_bus_error_set_errnofv(e, error, format, args)
    }
}

/// `sd_bus_error_set_errnof()` for the library itself.
pub(super) unsafe fn bus_error_set_errno(
    e: *mut sd_bus_error,
    error: c_int,
    message: &str,
) -> c_int {
    let message = Owned::<c_char>(to_c(message));
    sd_bus_error_set_errnof(e, error, c"%s".as_ptr(), message.0)
}

/// What to show to a human.
pub(super) unsafe fn bus_error_message(e: *const sd_bus_error, error: c_int) -> String {
    // The bus is a little too verbose with this one.
    if sd_bus_error_has_name(e, SD_BUS_ERROR_ACCESS_DENIED.as_ptr()) != 0 {
        return "Access denied".into();
    }
    if !e.is_null()
        && let Some(message) = opt_cs((*e).message)
    {
        return String::from_utf8_lossy(message).into_owned();
    }
    sd_basic::errno::errno_to_string(error.wrapping_abs())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_error_add_map(map: *const sd_bus_error_map) -> c_int {
    assert_return!(!map.is_null(), -EINVAL);
    assert_return!(
        entries(map).all(|m| !(*m).name.is_null() && (*m).code > 0),
        -EINVAL
    );
    let mut maps = ADDITIONAL_ERROR_MAPS
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if maps.contains(&map) {
        return 0;
    }
    maps.push(map);
    1
}
