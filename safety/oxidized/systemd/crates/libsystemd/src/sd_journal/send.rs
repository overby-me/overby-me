//! Messages for journald. Every function leaves `errno` as it was, so that a program can log an error and still look at it.

use std::ffi::{CStr, VaList, c_char, c_double, c_int, c_long, c_longlong, c_void};
use std::os::fd::IntoRawFd;
use std::slice;

use ::sd_journal::journal_send::{journal_stream_fd, sd_journal_sendv as sendv};
use sd_basic::fileio::LONG_LINE_MAX;
use sd_basic::log::{LOG_DEBUG, LOG_EMERG};
use sd_basic::{Errno, Result};

use crate::ffi::{Formatted, IntoC, assert_return, neg, text};

/// `PROTECT_ERRNO`
struct SavedErrno(c_int);

impl SavedErrno {
    fn new() -> Self {
        Self(Errno::last_raw())
    }
}

impl Drop for SavedErrno {
    fn drop(&mut self) {
        // Not one that cannot be.
        if self.0 >= 0 {
            Errno::set_raw(self.0);
        }
    }
}

/// `CODE_FILE=...` and `CODE_LINE=...`, which the macros of the header make, and the plain name of a function.
struct Location {
    file: *const c_char,
    line: *const c_char,
    func: *const c_char,
}

/// An empty field, which is an error, for a NULL.
///
/// # Safety
///
/// `s` is a C string that outlives the result, or NULL.
unsafe fn bytes<'a>(s: *const c_char) -> &'a [u8] {
    if s.is_null() {
        return &[];
    }
    // SAFETY: see above.
    unsafe { CStr::from_ptr(s) }.to_bytes()
}

impl Location {
    /// # Safety
    ///
    /// All are C strings, and only the last may not be NULL.
    unsafe fn fields(&self) -> [Vec<u8>; 3] {
        // SAFETY: see above.
        unsafe {
            let func = [b"CODE_FUNC=", CStr::from_ptr(self.func).to_bytes()].concat();
            [bytes(self.file).to_vec(), bytes(self.line).to_vec(), func]
        }
    }
}

fn send(fields: &[Vec<u8>]) -> c_int {
    let fields: Vec<_> = fields.iter().map(Vec::as_slice).collect();
    sendv(&fields).into_c()
}

fn trim_end(s: &[u8]) -> &[u8] {
    let l = s
        .iter()
        .rposition(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    &s[..l.map_or(0, |i| i + 1)]
}

/// # Safety
///
/// The arguments fit `format`, which is a C string or NULL.
unsafe fn printv(
    priority: c_int,
    location: Option<&Location>,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let _errno = SavedErrno::new();
    assert_return!(priority >= LOG_EMERG, neg(Errno::EINVAL));
    assert_return!(priority <= LOG_DEBUG, neg(Errno::EINVAL));
    assert_return!(!format.is_null(), neg(Errno::EINVAL));
    // SAFETY: see above.
    unsafe {
        let message = match Formatted::new(format, ap) {
            Ok(message) => message,
            Err(e) => return neg(e),
        };
        let message = bytes(message.as_ptr());
        if message.len() >= LONG_LINE_MAX - 8 {
            return neg(Errno::ENOBUFS);
        }
        let message = trim_end(message);
        if message.is_empty() {
            return 0;
        }
        let mut fields = vec![
            [b"MESSAGE=", message].concat(),
            format!("PRIORITY={priority}").into_bytes(),
        ];
        if let Some(location) = location {
            fields.extend(location.fields());
        }
        send(&fields)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_print(
    priority: c_int,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: the caller's arguments fit the format.
    unsafe { printv(priority, None, format, args) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_printv(
    priority: c_int,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    // SAFETY: likewise.
    unsafe { printv(priority, None, format, ap) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_print_with_location(
    priority: c_int,
    file: *const c_char,
    line: *const c_char,
    func: *const c_char,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: likewise, and the location consists of C strings.
    unsafe { printv(priority, Some(&Location { file, line, func }), format, args) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_printv_with_location(
    priority: c_int,
    file: *const c_char,
    line: *const c_char,
    func: *const c_char,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    // SAFETY: likewise.
    unsafe { printv(priority, Some(&Location { file, line, func }), format, ap) }
}

// printf.h of glibc
const PA_INT: c_int = 0;
const PA_CHAR: c_int = 1;
const PA_WCHAR: c_int = 2;
const PA_STRING: c_int = 3;
const PA_WSTRING: c_int = 4;
const PA_POINTER: c_int = 5;
const PA_FLOAT: c_int = 6;
const PA_DOUBLE: c_int = 7;
const PA_FLAG_LONG_LONG: c_int = 1 << 8;
const PA_FLAG_LONG_DOUBLE: c_int = PA_FLAG_LONG_LONG;
const PA_FLAG_LONG: c_int = 1 << 9;
const PA_FLAG_SHORT: c_int = 1 << 10;
const PA_FLAG_PTR: c_int = 1 << 11;

unsafe extern "C" {
    fn parse_printf_format(fmt: *const c_char, n: usize, argtypes: *mut c_int) -> usize;
}

/// Takes a `long double` out of the list. Rust has no type for it, but how it is passed is fixed.
///
/// # Safety
///
/// It is the next argument.
#[cfg(target_arch = "x86_64")]
unsafe fn skip_long_double(ap: &mut VaList<'_>) -> Result {
    #[repr(C)]
    struct Inner {
        gp_offset: u32,
        fp_offset: u32,
        overflow_arg_area: *const c_void,
        reg_save_area: *const c_void,
    }
    const { assert!(size_of::<Inner>() == size_of::<VaList<'_>>(), "va_list") };
    let ap = (&raw mut *ap).cast::<Inner>();
    // SAFETY: the layout of va_list is part of the ABI. There a long double is always on the stack, aligned to 16 bytes.
    unsafe {
        let p = (*ap).overflow_arg_area.cast::<u8>();
        (*ap).overflow_arg_area = p.add(p.align_offset(16) + 16).cast();
    }
    Ok(())
}

/// Likewise. It is as large as a vector register, and on the stack if there is none left.
///
/// # Safety
///
/// It is the next argument.
#[cfg(target_arch = "aarch64")]
unsafe fn skip_long_double(ap: &mut VaList<'_>) -> Result {
    #[repr(C)]
    struct Inner {
        stack: *const c_void,
        gr_top: *const c_void,
        vr_top: *const c_void,
        gr_offs: c_int,
        vr_offs: c_int,
    }
    const { assert!(size_of::<Inner>() == size_of::<VaList<'_>>(), "va_list") };
    let ap = (&raw mut *ap).cast::<Inner>();
    // SAFETY: the layout of va_list is part of the ABI.
    unsafe {
        if (*ap).vr_offs < 0 {
            (*ap).vr_offs += 16;
        } else {
            let p = (*ap).stack.cast::<u8>();
            (*ap).stack = p.add(p.align_offset(16) + 16).cast();
        }
    }
    Ok(())
}

/// Nobody has looked up yet how it is passed on others.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn skip_long_double(_ap: &mut VaList<'_>) -> Result {
    Err(Errno::EOPNOTSUPP)
}

/// `VA_FORMAT_ADVANCE()`: takes the arguments of `format` out of the list.
///
/// # Safety
///
/// They are the next ones.
#[expect(
    clippy::panic_in_result_fn,
    clippy::unreachable,
    reason = "C asserts both as well"
)]
unsafe fn skip_arguments(format: *const c_char, ap: &mut VaList<'_>) -> Result {
    let mut types = [0; 128];
    // SAFETY: a C string, and room for as many types as we say. The arguments have those types.
    unsafe {
        let n = parse_printf_format(format, types.len(), types.as_mut_ptr());
        assert!(n < types.len(), "a format with too many arguments");
        for t in &types[..n] {
            const SHORT: c_int = PA_INT | PA_FLAG_SHORT;
            const LONG: c_int = PA_INT | PA_FLAG_LONG;
            const LONG_LONG: c_int = PA_INT | PA_FLAG_LONG_LONG;
            const LONG_DOUBLE: c_int = PA_DOUBLE | PA_FLAG_LONG_DOUBLE;
            match *t {
                t if t & PA_FLAG_PTR != 0 => _ = ap.next_arg::<*const c_void>(),
                PA_STRING | PA_WSTRING | PA_POINTER => _ = ap.next_arg::<*const c_void>(),
                PA_INT | SHORT | PA_CHAR | PA_WCHAR => _ = ap.next_arg::<c_int>(),
                LONG => _ = ap.next_arg::<c_long>(),
                LONG_LONG => _ = ap.next_arg::<c_longlong>(),
                PA_FLOAT | PA_DOUBLE => _ = ap.next_arg::<c_double>(),
                LONG_DOUBLE => skip_long_double(ap)?,
                t => unreachable!("an argument of the unknown type {t:#x}"),
            }
        }
    }
    Ok(())
}

/// The fields of a list that has a format, its arguments, the next format, and so on until a NULL.
///
/// # Safety
///
/// It is like that.
unsafe fn format_fields(mut format: *const c_char, mut ap: VaList<'_>) -> Result<Vec<Vec<u8>>> {
    let mut fields = Vec::new();
    while !format.is_null() {
        // SAFETY: see above.
        unsafe {
            let field = Formatted::new(format, ap.clone())?;
            fields.push(trim_end(bytes(field.as_ptr())).to_vec());
            skip_arguments(format, &mut ap)?;
            format = ap.next_arg::<*const c_char>();
        }
    }
    Ok(fields)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_send(format: *const c_char, args: ...) -> c_int {
    let _errno = SavedErrno::new();
    // SAFETY: the caller's arguments are such a list.
    match unsafe { format_fields(format, args) } {
        Ok(fields) => send(&fields),
        Err(e) => neg(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_send_with_location(
    file: *const c_char,
    line: *const c_char,
    func: *const c_char,
    format: *const c_char,
    args: ...
) -> c_int {
    let _errno = SavedErrno::new();
    // SAFETY: likewise, and the location consists of C strings.
    unsafe {
        match format_fields(format, args) {
            Ok(fields) => {
                let location = Location { file, line, func }.fields();
                send(&location.into_iter().chain(fields).collect::<Vec<_>>())
            }
            Err(e) => neg(e),
        }
    }
}

/// # Safety
///
/// `iov` has `n` elements, and what they point to is as long as they say.
unsafe fn send_iovec(iov: *const libc::iovec, n: c_int, location: Option<&Location>) -> c_int {
    let _errno = SavedErrno::new();
    assert_return!(!iov.is_null(), neg(Errno::EINVAL));
    let n = usize::try_from(n).unwrap_or_default();
    assert_return!(n > 0, neg(Errno::EINVAL));
    // SAFETY: see above. What is empty is an error, so the pointer does not matter.
    unsafe {
        let fields = slice::from_raw_parts(iov, n).iter().map(|v| {
            if v.iov_base.is_null() || v.iov_len == 0 {
                return &[][..];
            }
            slice::from_raw_parts(v.iov_base.cast(), v.iov_len)
        });
        let location = location.map(|l| l.fields());
        let location = location.iter().flatten().map(Vec::as_slice);
        sendv(&fields.chain(location).collect::<Vec<_>>()).into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_sendv(iov: *const libc::iovec, n: c_int) -> c_int {
    // SAFETY: as many fields as the caller says.
    unsafe { send_iovec(iov, n, None) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_sendv_with_location(
    file: *const c_char,
    line: *const c_char,
    func: *const c_char,
    iov: *const libc::iovec,
    n: c_int,
) -> c_int {
    // SAFETY: likewise, and the location consists of C strings.
    unsafe { send_iovec(iov, n, Some(&Location { file, line, func })) }
}

/// # Safety
///
/// `message` is a C string or NULL.
unsafe fn perror(message: *const c_char, location: Option<&Location>) -> c_int {
    let errno = SavedErrno::new();
    Errno::clear();
    let mut error = [0u8; 1024];
    // SAFETY: as much room as we say. The text is that of the C library, in the language of the program, also for unknown numbers.
    let error = unsafe {
        libc::strerror_r(errno.0, error.as_mut_ptr().cast(), error.len() - 1);
        bytes(error.as_ptr().cast())
    };
    // SAFETY: see above.
    let message = unsafe { bytes(message) };
    let separator: &[u8] = if message.is_empty() { b"" } else { b": " };
    // SAFETY: C strings.
    let mut fields = location.map_or_else(Vec::new, |l| unsafe { l.fields() }.to_vec());
    fields.extend([
        b"PRIORITY=3".to_vec(),
        [b"MESSAGE=", message, separator, error].concat(),
        format!("ERRNO={}", errno.0).into_bytes(),
    ]);
    send(&fields)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_perror(message: *const c_char) -> c_int {
    // SAFETY: a C string or NULL.
    unsafe { perror(message, None) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_perror_with_location(
    file: *const c_char,
    line: *const c_char,
    func: *const c_char,
    message: *const c_char,
) -> c_int {
    // SAFETY: likewise, and the location consists of C strings.
    unsafe { perror(message, Some(&Location { file, line, func })) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_stream_fd(
    identifier: *const c_char,
    priority: c_int,
    level_prefix: c_int,
) -> c_int {
    // SAFETY: a C string or NULL.
    unsafe {
        sd_journal_stream_fd_with_namespace(std::ptr::null(), identifier, priority, level_prefix)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_stream_fd_with_namespace(
    name_space: *const c_char,
    identifier: *const c_char,
    priority: c_int,
    level_prefix: c_int,
) -> c_int {
    assert_return!(priority >= LOG_EMERG, neg(Errno::EINVAL));
    assert_return!(priority <= LOG_DEBUG, neg(Errno::EINVAL));
    // SAFETY: C strings or NULL.
    unsafe {
        let namespace = (!name_space.is_null()).then(|| text(name_space));
        journal_stream_fd(
            namespace.as_deref(),
            bytes(identifier),
            priority,
            level_prefix != 0,
        )
        .map(IntoRawFd::into_raw_fd)
        .into_c()
    }
}
