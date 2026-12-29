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

const LONG_DOUBLE: c_int = PA_DOUBLE | PA_FLAG_LONG_DOUBLE;

/// The types of the arguments of `format`.
///
/// # Safety
///
/// `format` is a C string.
unsafe fn argument_types(format: *const c_char) -> Vec<c_int> {
    let mut types = vec![0; 128];
    // SAFETY: see above, and there is room for as many types as we say.
    let n = unsafe { parse_printf_format(format, types.len(), types.as_mut_ptr()) };
    assert!(n < types.len(), "a format with too many arguments");
    types.truncate(n);
    types
}

/// `VA_FORMAT_ADVANCE()`: takes arguments out of the list, none of which is a `long double`.
///
/// # Safety
///
/// The next ones have these types.
#[expect(clippy::unreachable, reason = "C asserts it as well")]
unsafe fn skip_arguments(types: &[c_int], ap: &mut VaList<'_>) {
    const SHORT: c_int = PA_INT | PA_FLAG_SHORT;
    const LONG: c_int = PA_INT | PA_FLAG_LONG;
    const LONG_LONG: c_int = PA_INT | PA_FLAG_LONG_LONG;
    for t in types {
        // SAFETY: see above.
        unsafe {
            match *t {
                t if t & PA_FLAG_PTR != 0 => _ = ap.next_arg::<*const c_void>(),
                PA_STRING | PA_WSTRING | PA_POINTER => _ = ap.next_arg::<*const c_void>(),
                PA_INT | SHORT | PA_CHAR | PA_WCHAR => _ = ap.next_arg::<c_int>(),
                LONG => _ = ap.next_arg::<c_long>(),
                LONG_LONG => _ = ap.next_arg::<c_longlong>(),
                PA_FLOAT | PA_DOUBLE => _ = ap.next_arg::<c_double>(),
                t => unreachable!("an argument of the unknown type {t:#x}"),
            }
        }
    }
}

// Rust has no type for a `long double`, and each processor passes it in another way. But printf() can take one out of the
// list: once there was one, we do not advance the list anymore, and have what precedes an argument printed as well.

/// Conversions with a position, `%2$d`, for all of the types.
fn conversions(types: &[c_int]) -> Vec<u8> {
    let conversion = |(i, t): (usize, &c_int)| {
        let what = match *t {
            LONG_DOUBLE => ".0Le",
            PA_FLOAT | PA_DOUBLE => ".0e",
            t if t & PA_FLAG_PTR != 0 => "p",
            PA_STRING | PA_WSTRING | PA_POINTER => "p",
            t if t & PA_FLAG_LONG_LONG != 0 => "lld",
            t if t & PA_FLAG_LONG != 0 => "ld",
            _ => "d",
        };
        format!("%{}${what}", i + 1)
    };
    types
        .iter()
        .enumerate()
        .map(conversion)
        .collect::<String>()
        .into_bytes()
}

/// The same format for a list that has `n` more arguments in front.
fn move_positions(format: &[u8], n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(format.len());
    let mut rest = format;
    // Of the next argument, for conversions that name none.
    let mut next = n + 1;
    // "2$" at the start of `s` has two parts: the number, and what follows.
    let position = |s: &[u8]| -> Option<(usize, usize)> {
        let digits = s.iter().take_while(|b| b.is_ascii_digit()).count();
        let number = str::from_utf8(&s[..digits]).ok()?.parse::<usize>().ok()?;
        (s.get(digits) == Some(&b'$')).then_some((number, digits + 1))
    };
    while let Some(i) = rest.iter().position(|b| *b == b'%') {
        out.extend_from_slice(&rest[..=i]);
        rest = &rest[i + 1..];
        match rest.first() {
            // printf() fails then.
            None => break,
            Some(b @ (b'%' | b'm')) => {
                out.push(*b);
                rest = &rest[1..];
                continue;
            }
            Some(_) => {}
        }
        let own = position(rest).map(|(number, length)| {
            rest = &rest[length..];
            number + n
        });
        // The arguments of width and precision come first.
        let mut conversion = Vec::new();
        while let Some((b, r)) = rest.split_first() {
            rest = r;
            conversion.push(*b);
            if *b == b'*' {
                let number = if let Some((number, length)) = position(rest) {
                    rest = &rest[length..];
                    number + n
                } else {
                    next += 1;
                    next - 1
                };
                conversion.extend_from_slice(format!("{number}$").as_bytes());
            } else if b.is_ascii_alphabetic() && !b"hlLqjztZI".contains(b) {
                break;
            }
        }
        let own = own.unwrap_or_else(|| {
            next += 1;
            next - 1
        });
        out.extend_from_slice(format!("{own}$").as_bytes());
        out.extend_from_slice(&conversion);
    }
    out.extend_from_slice(rest);
    out
}

/// What `format` prints with the arguments that come after those of `types`.
///
/// # Safety
///
/// The arguments of the list have these types, and then fit `format`, which is a C string.
unsafe fn format_after(types: &[c_int], format: &[u8], ap: &VaList<'_>) -> Result<Vec<u8>> {
    let before = [&*conversions(types), b"\0"].concat();
    // At the end, so that "%n" does not count them.
    let all = [&*move_positions(format, types.len()), &before].concat();
    // SAFETY: see above, and both are terminated.
    unsafe {
        let before = Formatted::new(before.as_ptr().cast(), ap.clone())?;
        let all = Formatted::new(all.as_ptr().cast(), ap.clone())?;
        // A NUL byte ends the field, as in C.
        let text = bytes(all.as_ptr());
        Ok(text[..text.len().min(all.len() - before.len())].to_vec())
    }
}

/// The fields of a list that has a format, its arguments, the next format, and so on until a NULL.
///
/// # Safety
///
/// It is like that.
unsafe fn format_fields(mut format: *const c_char, mut ap: VaList<'_>) -> Result<Vec<Vec<u8>>> {
    let mut fields = Vec::new();
    // Of all arguments from where the list is, once there is no way to advance it.
    let mut passed = Vec::new();
    while !format.is_null() {
        // SAFETY: see above.
        unsafe {
            let types = argument_types(format);
            if passed.is_empty() {
                let field = Formatted::new(format, ap.clone())?;
                fields.push(trim_end(bytes(field.as_ptr())).to_vec());
            } else {
                fields.push(trim_end(&format_after(&passed, bytes(format), &ap)?).to_vec());
            }
            if passed.is_empty() && !types.contains(&LONG_DOUBLE) {
                skip_arguments(&types, &mut ap);
                format = ap.next_arg::<*const c_char>();
                continue;
            }
            passed.extend(types);
            format = pointer_after(&passed, &ap)?;
            passed.push(PA_POINTER);
        }
    }
    Ok(fields)
}

/// The pointer that comes after the arguments of `types`.
///
/// # Safety
///
/// There is one, which is valid for as long as the caller says.
unsafe fn pointer_after(types: &[c_int], ap: &VaList<'_>) -> Result<*const c_char> {
    // SAFETY: see above.
    let text = unsafe { format_after(types, b"%p", ap) }?;
    let digits = str::from_utf8(&text)
        .ok()
        .and_then(|s| s.strip_prefix("0x"));
    // glibc prints "(nil)" for NULL.
    let address = digits.map_or(Some(0), |d| usize::from_str_radix(d, 16).ok());
    Ok(std::ptr::with_exposed_provenance(
        address.ok_or(Errno::EINVAL)?,
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// All fields as if there was a `long double` in the first one.
    #[expect(improper_ctypes_definitions, reason = "it is only called from Rust")]
    unsafe extern "C" fn text(first: *const c_char, args: ...) -> Vec<Vec<u8>> {
        let mut fields = Vec::new();
        let mut format = first;
        let mut passed = Vec::new();
        while !format.is_null() {
            // SAFETY: the tests pass a list like that of sd_journal_send().
            unsafe {
                fields.push(format_after(&passed, bytes(format), &args).unwrap());
                passed.extend(argument_types(format));
                format = pointer_after(&passed, &args).unwrap();
            }
            passed.push(PA_POINTER);
        }
        fields
    }

    #[test]
    fn positions() {
        let one = |format: &str, want: &str| {
            let got = move_positions(format.as_bytes(), 3);
            assert_eq!(String::from_utf8(got).unwrap(), want);
        };
        one("X=%d", "X=%4$d");
        one("%s=%5.3f%% %m %hhd", "%4$s=%5$5.3f%% %m %6$hhd");
        one("%*d|%-*.*Lf", "%5$*4$d|%8$-*6$.*7$Lf");
        one("%2$s %1$*3$ld %2$s", "%5$s %4$*6$ld %5$s");
        one("100%", "100%");
        one("%", "%");
    }

    #[test]
    fn fields_without_advancing_the_list() {
        // SAFETY: the arguments fit the formats, and NULL ends the list.
        let fields = unsafe {
            text(
                c"A=%d %s".as_ptr(),
                7,
                c"seven".as_ptr(),
                c"B=%.1f %c %lld %ld %hd".as_ptr(),
                2.5,
                c_int::from(b'x'),
                1_i64 << 40,
                -1_i64,
                3,
                c"C=%2$s %1$d %%".as_ptr(),
                8,
                c"eight".as_ptr(),
                c"D%c.".as_ptr(),
                0,
                c"E=%*d|%.*s".as_ptr(),
                4,
                1,
                2,
                c"cut".as_ptr(),
                std::ptr::null::<c_char>(),
            )
        };
        let fields: Vec<_> = fields.iter().map(|f| str::from_utf8(f).unwrap()).collect();
        assert_eq!(
            fields,
            [
                "A=7 seven",
                "B=2.5 x 1099511627776 -1 3",
                "C=eight 8 %",
                "D",
                "E=   1|cu"
            ]
        );
    }
}
