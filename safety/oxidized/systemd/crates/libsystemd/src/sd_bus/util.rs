//! What all of these modules need: C strings, memory of `malloc()`, intrusive lists, and owners of objects.

use std::borrow::Cow;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::ptr;

use sd_basic::hexdecoct::hexchar;

use super::error::sd_bus_error_free;
use super::types::{sd_bus, sd_bus_creds, sd_bus_error, sd_bus_message, sd_bus_slot, sd_bus_track};
use super::{
    sd_bus_creds_unref, sd_bus_message_unref, sd_bus_slot_unref, sd_bus_track_unref, sd_bus_unref,
};

pub(super) use crate::ffi::assert_return;
pub(super) use libc::{
    EACCES, EADDRINUSE, EADDRNOTAVAIL, EALREADY, EBADF, EBADMSG, EBUSY, ECHILD, ECONNABORTED,
    ECONNREFUSED, ECONNRESET, EEXIST, EINTR, EINVAL, EIO, EMSGSIZE, ENETRESET, ENOBUFS, ENODATA,
    ENOENT, ENOMEM, ENOMSG, ENOPKG, ENOTCONN, ENXIO, EOPNOTSUPP, EPERM, EPROTO, ESRCH, ESTALE,
    ETIME, ETIMEDOUT,
};

/// Returns from the function if the result is negative, and is the result otherwise.
macro_rules! check {
    ($call:expr) => {{
        let r = $call;
        if r < 0 {
            return r;
        }
        r
    }};
}
pub(super) use check;

macro_rules! list_prepend {
    ($next:ident, $prev:ident, $head:expr, $item:expr) => {{
        let item = $item;
        (*item).$next = $head;
        (*item).$prev = std::ptr::null_mut();
        if !(*item).$next.is_null() {
            (*(*item).$next).$prev = item;
        }
        $head = item;
    }};
}
pub(super) use list_prepend;

macro_rules! list_remove {
    ($next:ident, $prev:ident, $head:expr, $item:expr) => {{
        let item = $item;
        let (next, prev) = ((*item).$next, (*item).$prev);
        if !next.is_null() {
            (*next).$prev = prev;
        }
        if prev.is_null() {
            assert!($head == item, "not in this list");
            $head = next;
        } else {
            (*prev).$next = next;
        }
        (*item).$next = std::ptr::null_mut();
        (*item).$prev = std::ptr::null_mut();
    }};
}
pub(super) use list_remove;

/// `LIST_FOREACH()`: the body may remove the element it is called for, but no other one.
macro_rules! list_foreach {
    ($next:ident, $i:ident, $head:expr, $body:block) => {{
        let mut next = $head;
        while !next.is_null() {
            let $i = next;
            next = (*$i).$next;
            $body
        }
    }};
}
pub(super) use list_foreach;

/// The bytes before the NUL byte.
pub(super) unsafe fn cs<'a>(s: *const c_char) -> &'a [u8] {
    CStr::from_ptr(s).to_bytes()
}

/// Text that is known to be ASCII, or that nobody minds to lose if it is not.
pub(super) unsafe fn text<'a>(s: *const c_char) -> &'a str {
    CStr::from_ptr(s).to_str().unwrap_or_default()
}

/// `None` for NULL.
pub(super) unsafe fn opt_cs<'a>(s: *const c_char) -> Option<&'a [u8]> {
    if s.is_null() { None } else { Some(cs(s)) }
}

pub(super) unsafe fn streq(a: *const c_char, b: *const c_char) -> bool {
    libc::strcmp(a, b) == 0
}

/// NULL only equals NULL.
pub(super) unsafe fn streq_ptr(a: *const c_char, b: *const c_char) -> bool {
    opt_cs(a) == opt_cs(b)
}

pub(super) unsafe fn is(a: *const c_char, b: &CStr) -> bool {
    !a.is_null() && CStr::from_ptr(a) == b
}

pub(super) unsafe fn isempty(s: *const c_char) -> bool {
    s.is_null() || *s == 0
}

pub(super) fn strempty(s: *const c_char) -> *const c_char {
    if s.is_null() { c"".as_ptr() } else { s }
}

/// What follows the prefix, or NULL.
pub(super) unsafe fn startswith(s: *const c_char, prefix: *const c_char) -> *const c_char {
    let l = libc::strlen(prefix);
    if libc::strncmp(s, prefix, l) == 0 {
        s.add(l)
    } else {
        ptr::null()
    }
}

/// `strna()`, for messages.
pub(super) struct Na(pub *const c_char);

impl fmt::Display for Na {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: only made for strings that are there while the message is written.
        f.write_str(
            &unsafe { opt_cs(self.0) }.map_or(Cow::Borrowed("n/a"), String::from_utf8_lossy),
        )
    }
}

pub(super) unsafe fn free<T>(p: *const T) {
    libc::free(p.cast_mut().cast());
}

/// A copy from `malloc()`, or NULL without memory or without a string.
pub(super) unsafe fn strdup(s: *const c_char) -> *mut c_char {
    if s.is_null() {
        ptr::null_mut()
    } else {
        libc::strdup(s)
    }
}

pub(super) unsafe fn strndup(s: *const c_char, n: usize) -> *mut c_char {
    libc::strndup(s, n)
}

/// `mfree()` and an assignment.
pub(super) unsafe fn replace(p: *mut *mut c_char, with: *mut c_char) {
    free(p.replace(with));
}

/// 1 if it was changed. The new string may be a part of the old one.
pub(super) unsafe fn free_and_strdup(p: *mut *mut c_char, s: *const c_char) -> c_int {
    if streq_ptr(*p, s) {
        return 0;
    }
    let t = strdup(s);
    if t.is_null() && !s.is_null() {
        return -ENOMEM;
    }
    replace(p, t);
    1
}

/// A copy of what Rust made. There is no NUL byte in it.
pub(super) fn to_c(s: impl AsRef<[u8]>) -> *mut c_char {
    crate::ffi::strdup(s).unwrap_or(ptr::null_mut())
}

/// `strextend()`: false without memory, and then the string is as it was.
pub(super) unsafe fn strextend(p: *mut *mut c_char, parts: &[&[u8]]) -> bool {
    let old = if (*p).is_null() { 0 } else { libc::strlen(*p) };
    let added: usize = parts.iter().map(|part| part.len()).sum();
    let new: *mut u8 = libc::realloc((*p).cast(), old + added + 1).cast();
    if new.is_null() {
        return false;
    }
    let mut at = new.add(old);
    for part in parts {
        ptr::copy_nonoverlapping(part.as_ptr(), at, part.len());
        at = at.add(part.len());
    }
    at.write(0);
    *p = new.cast();
    true
}

pub(super) unsafe fn strv_free(l: *mut *mut c_char) {
    if !l.is_null() {
        let mut i = l;
        while !(*i).is_null() {
            free(*i);
            i = i.add(1);
        }
        free(l);
    }
}

pub(super) unsafe fn strv_length(l: *const *mut c_char) -> usize {
    let mut n = 0;
    if !l.is_null() {
        while !(*l.add(n)).is_null() {
            n += 1;
        }
    }
    n
}

/// The strings of a list, which may be NULL.
pub(super) unsafe fn strv_iter<'a>(
    l: *const *mut c_char,
) -> impl Iterator<Item = *const c_char> + use<'a> {
    let mut l = l;
    std::iter::from_fn(move || {
        // SAFETY: the list ends with NULL, and nothing after that is read.
        unsafe {
            if l.is_null() || (*l).is_null() {
                return None;
            }
            let s = (*l).cast_const();
            l = l.add(1);
            Some(s)
        }
    })
}

/// `strv_extend_with_size()`: a copy of the string at the end of the list, which has `n` strings.
pub(super) unsafe fn strv_extend_with_size(
    l: *mut *mut *mut c_char,
    n: &mut usize,
    s: *const c_char,
) -> c_int {
    let copy = strdup(s);
    if copy.is_null() {
        return if s.is_null() { 0 } else { -ENOMEM };
    }
    let new: *mut *mut c_char = libc::realloc(
        (*l).cast(),
        // Mostly the size that it has already.
        (*n + 2).next_power_of_two() * size_of::<*mut c_char>(),
    )
    .cast();
    if new.is_null() {
        free(copy);
        return -ENOMEM;
    }
    new.add(*n).write(copy);
    new.add(*n + 1).write(ptr::null_mut());
    *l = new;
    *n += 1;
    0
}

/// A copy as a key of a map.
pub(super) unsafe fn boxed(s: *const c_char) -> Box<CStr> {
    CStr::from_ptr(s).into()
}

/// `None` if there is a NUL byte in it.
pub(super) fn cstring(s: impl Into<Vec<u8>>) -> Option<CString> {
    CString::new(s).ok()
}

/// `bus_label_escape()`: whatever could not be in an object path is `_` and two digits.
pub(super) fn label_escape(s: &[u8]) -> Vec<u8> {
    if s.is_empty() {
        return b"_".to_vec();
    }
    let mut r = Vec::with_capacity(s.len());
    for (i, b) in s.iter().enumerate() {
        if b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()) {
            r.push(*b);
        } else {
            r.extend([b'_', hexchar(b >> 4), hexchar(b & 0xF)]);
        }
    }
    r
}

/// `bus_label_unescape()`: what is no escape sequence is itself.
pub(super) fn label_unescape(s: &[u8]) -> Vec<u8> {
    if s == b"_" {
        return Vec::new();
    }
    let hex = |i: usize| s.get(i).and_then(|c| char::from(*c).to_digit(16));
    let mut r = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'_'
            && let (Some(a), Some(b)) = (hex(i + 1), hex(i + 2))
        {
            r.push((a << 4 | b) as u8);
            i += 3;
        } else {
            r.push(s[i]);
            i += 1;
        }
    }
    // It becomes a C string.
    if let Some(l) = r.iter().position(|b| *b == 0) {
        r.truncate(l);
    }
    r
}

/// `usize::MAX` if the result would be larger: with 32 bits the sizes in a message can cause that, and no message is as long.
pub(super) const fn align_to(n: usize, align: usize) -> usize {
    match n.checked_add(align - 1) {
        Some(n) => n & !(align - 1),
        None => usize::MAX,
    }
}

pub(super) const fn align8(n: usize) -> usize {
    align_to(n, 8)
}

/// Nobody can turn this on from outside of the library, but it costs to put such a message together.
pub(super) fn debug_logging() -> bool {
    sd_basic::log::log_enabled(sd_basic::log::LOG_DEBUG)
}

pub(super) fn errno() -> c_int {
    nix::errno::Errno::last_raw()
}

/// Something with a reference count that is given back at the end of a scope, or a string that is freed.
pub(super) trait Release {
    unsafe fn release(p: *mut Self);
}

impl Release for sd_bus {
    unsafe fn release(p: *mut Self) {
        sd_bus_unref(p);
    }
}

impl Release for sd_bus_message {
    unsafe fn release(p: *mut Self) {
        sd_bus_message_unref(p);
    }
}

impl Release for sd_bus_slot {
    unsafe fn release(p: *mut Self) {
        sd_bus_slot_unref(p);
    }
}

impl Release for sd_bus_creds {
    unsafe fn release(p: *mut Self) {
        sd_bus_creds_unref(p);
    }
}

impl Release for sd_bus_track {
    unsafe fn release(p: *mut Self) {
        sd_bus_track_unref(p);
    }
}

impl Release for c_char {
    unsafe fn release(p: *mut Self) {
        free(p);
    }
}

/// A list of strings.
impl Release for *mut c_char {
    unsafe fn release(p: *mut Self) {
        strv_free(p);
    }
}

impl Release for c_void {
    unsafe fn release(p: *mut Self) {
        free(p);
    }
}

/// `_cleanup_()`: may be NULL.
pub(super) struct Owned<T: Release>(pub *mut T);

impl<T: Release> Owned<T> {
    pub(super) const NULL: Self = Self(ptr::null_mut());

    pub(super) const fn out(&mut self) -> *mut *mut T {
        &raw mut self.0
    }

    /// `TAKE_PTR()`
    pub(super) const fn take(&mut self) -> *mut T {
        std::mem::replace(&mut self.0, ptr::null_mut())
    }
}

impl<T: Release> Drop for Owned<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: whoever put it here gave its reference away.
            unsafe { T::release(self.0) };
        }
    }
}

/// `_cleanup_(sd_bus_error_free) sd_bus_error`
pub(super) struct ErrorBuf(pub sd_bus_error);

impl ErrorBuf {
    pub(super) const fn new() -> Self {
        Self(sd_bus_error::NULL)
    }

    pub(super) const fn out(&mut self) -> *mut sd_bus_error {
        &raw mut self.0
    }
}

impl Drop for ErrorBuf {
    fn drop(&mut self) {
        // SAFETY: an error that belongs to nobody else.
        unsafe { sd_bus_error_free(&raw mut self.0) };
    }
}

/// Closes a descriptor that is none if it is negative.
pub(super) struct Fd(pub c_int);

impl Fd {
    pub(super) const fn take(&mut self) -> c_int {
        std::mem::replace(&mut self.0, -EBADF)
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: it belongs to this.
        unsafe { sd_basic::fd_util::safe_close(self.0) };
    }
}

pub(super) unsafe fn close_many(fds: *const c_int, n: usize) {
    for i in 0..n {
        sd_basic::fd_util::safe_close(*fds.add(i));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is too large must not become a small number, which would be a valid size.
    #[test]
    fn alignment_does_not_wrap_around() {
        for (n, want) in [
            (0, 0),
            (1, 8),
            (8, 8),
            (usize::MAX - 7, usize::MAX - 7),
            (usize::MAX - 6, usize::MAX),
            (usize::MAX, usize::MAX),
        ] {
            assert_eq!(align8(n), want, "{n:#x}");
        }
    }
}
