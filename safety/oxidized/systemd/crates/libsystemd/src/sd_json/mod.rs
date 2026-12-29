//! `sd-json.h`
//!
//! The objects are upstream's, down to the layout of the struct: programs hold borrowed pointers into them, compare pointers of
//! constants, and mark parts of them as sensitive. `sd_varlink::json::Value` has no identity and could not do that.
//!
//! C's messages at debug level are left out, here and in `sd_varlink`: nothing in the public interface makes them visible.

#![allow(
    unsafe_op_in_unsafe_fn,
    reason = "every line works with the caller's pointers, for the one reason that the caller vouches for them"
)]

mod build;
mod dispatch;
mod edit;
mod format;
mod parse;

pub use build::*;
pub use dispatch::*;
pub use edit::*;
pub use format::*;
pub use parse::*;

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem::offset_of;
use std::num::FpCategory;
use std::{ptr, slice};

use sd_basic::Errno;
use sd_basic::escape::octescape;
use sd_basic::hexdecoct::{base32hexmem, base64mem, hexmem, unbase64mem, unhexmem};
use sd_basic::id128::Id128;
use sd_basic::memory_util::Erased;
use sd_basic::utf8::utf8_is_valid;

use crate::ffi::{assert_return, neg, put, strdup};
use crate::sd_id128::sd_id128_t;

/// The error is what C returns: negative, and not always an errno, since callbacks can return anything.
pub(crate) type CResult<T = ()> = Result<T, c_int>;

pub(crate) const EINVAL: c_int = -libc::EINVAL;
pub(crate) const ENOMEM: c_int = -libc::ENOMEM;

pub(crate) fn code(r: CResult<c_int>) -> c_int {
    r.unwrap_or_else(|e| e)
}

/// `assert_not_reached()`
pub(crate) fn not_reached() -> ! {
    std::process::abort()
}

pub type sd_json_variant_type_t = i64;

pub(crate) const STRING: sd_json_variant_type_t = 0;
pub(crate) const INTEGER: sd_json_variant_type_t = 1;
pub(crate) const UNSIGNED: sd_json_variant_type_t = 2;
pub(crate) const REAL: sd_json_variant_type_t = 3;
/// No variant has it. It stands for the three above.
pub(crate) const NUMBER: sd_json_variant_type_t = 4;
pub(crate) const BOOLEAN: sd_json_variant_type_t = 5;
pub(crate) const ARRAY: sd_json_variant_type_t = 6;
pub(crate) const OBJECT: sd_json_variant_type_t = 7;
pub(crate) const NULL: sd_json_variant_type_t = 8;
pub(crate) const TYPE_INVALID: sd_json_variant_type_t = -(libc::EINVAL as i64);

/// More would overflow the stack of code that works on variants recursively.
const DEPTH_MAX: u16 = 2 * 1024;

/// Where parsed variants come from.
#[repr(C)]
struct JsonSource {
    n_ref: u32,
    max_line: u32,
    max_column: u32,
    name: [c_char; 0],
}

#[repr(C)]
union Head {
    n_ref: u32,
    /// With [`EMBEDDED`]: the array or object that this is a part of, which is what is reference counted.
    parent: *mut sd_json_variant,
}

#[repr(C)]
union Body {
    boolean: bool,
    real: f64,
    integer: i64,
    unsig: u64,
    /// The elements follow the struct.
    n_elements: usize,
    /// With [`REFERENCE`]
    reference: *mut sd_json_variant,
    /// As long as it has to be, except for elements of arrays and objects.
    string: [c_char; 8],
}

#[repr(C)]
pub struct sd_json_variant {
    head: Head,
    source: *mut JsonSource,
    line: u32,
    column: u32,
    /// How many levels there are below.
    depth: u16,
    type_: i8,
    flags: u8,
    body: Body,
}

const _: () = assert!(
    size_of::<sd_json_variant>() == 40 && offset_of!(sd_json_variant, body) == 32,
    "not upstream's layout"
);

const EMBEDDED: u8 = 1 << 0;
/// A stand-in for another variant, with a source of its own.
const REFERENCE: u8 = 1 << 1;
const SENSITIVE: u8 = 1 << 3;
const RECURSIVE_SENSITIVE: u8 = 1 << 4;
const SORTED: u8 = 1 << 5;
const NORMALIZED: u8 = 1 << 6;

/// Longer strings in arrays and objects are allocated on their own.
const INLINE_STRING_MAX: usize = 7;

/// There are four kinds of them: NULL, one from `malloc()`, one of the constants below, and an odd one, which is the address of
/// a constant C string plus one.
pub(crate) type Ptr = *mut sd_json_variant;

const fn magic(n: usize) -> Ptr {
    ptr::without_provenance_mut(n)
}

pub(crate) const MAGIC_TRUE: Ptr = magic(1);
pub(crate) const MAGIC_FALSE: Ptr = magic(2);
pub(crate) const MAGIC_NULL: Ptr = magic(3);
pub(crate) const MAGIC_ZERO_INTEGER: Ptr = magic(4);
pub(crate) const MAGIC_ZERO_UNSIGNED: Ptr = magic(5);
pub(crate) const MAGIC_ZERO_REAL: Ptr = magic(6);
pub(crate) const MAGIC_EMPTY_STRING: Ptr = magic(7);
pub(crate) const MAGIC_EMPTY_ARRAY: Ptr = magic(8);
pub(crate) const MAGIC_EMPTY_OBJECT: Ptr = magic(9);
const MAGIC_MAX: usize = 10;

fn is_const_string(v: Ptr) -> bool {
    v.addr() >= MAGIC_MAX && v.addr() & 1 != 0
}

fn is_regular(v: Ptr) -> bool {
    v.addr() >= MAGIC_MAX && v.addr() & 1 == 0
}

fn is_magic_zero(v: Ptr) -> bool {
    v == MAGIC_ZERO_INTEGER || v == MAGIC_ZERO_UNSIGNED || v == MAGIC_ZERO_REAL
}

/// Of a regular one.
unsafe fn has(v: Ptr, flag: u8) -> bool {
    (*v).flags & flag != 0
}

/// A reference that is given back at the end of the scope. May be NULL.
#[repr(transparent)]
pub(crate) struct Variant(Ptr);

impl Variant {
    pub(crate) const NULL: Self = Self(ptr::null_mut());

    pub(crate) unsafe fn new_ref(v: Ptr) -> Self {
        Self(sd_json_variant_ref(v))
    }

    pub(crate) const fn as_ptr(&self) -> Ptr {
        self.0
    }

    pub(crate) const fn is_null(&self) -> bool {
        self.0.is_null()
    }

    /// For a function that returns a variant there.
    pub(crate) const fn as_mut_ptr(&mut self) -> *mut Ptr {
        &raw mut self.0
    }

    pub(crate) const fn take(&mut self) -> Ptr {
        std::mem::replace(&mut self.0, ptr::null_mut())
    }

    pub(crate) fn into_raw(mut self) -> Ptr {
        self.take()
    }

    pub(crate) fn string(s: &CStr) -> CResult<Self> {
        // SAFETY: a C string.
        unsafe { new_stringn(s.as_ptr(), usize::MAX) }
    }
}

impl Drop for Variant {
    fn drop(&mut self) {
        // SAFETY: this is the holder of a reference, or NULL.
        unsafe { sd_json_variant_unref(self.0) };
    }
}

/// `*v` becomes `new`, which it may be a part of.
unsafe fn replace(v: *mut Ptr, new: Variant) {
    let old = v.replace(new.into_raw());
    sd_json_variant_unref(old);
}

/// `GREEDY_REALLOC()`: room for `need` elements at `*p`, if not more. Nothing changes without memory.
pub(crate) unsafe fn greedy_realloc<T>(p: *mut *mut T, need: usize) -> CResult {
    let size = size_of::<T>();
    if !(*p).is_null() && libc::malloc_usable_size((*p).cast()) / size >= need {
        return Ok(());
    }
    let bytes = need
        .checked_mul(2)
        .and_then(|n| n.checked_mul(size))
        .ok_or(ENOMEM)?;
    let new = libc::realloc((*p).cast(), bytes.max(64));
    if new.is_null() {
        return Err(ENOMEM);
    }
    p.write(new.cast());
    Ok(())
}

unsafe fn json_source_new(name: *const c_char) -> CResult<Source> {
    let n = libc::strlen(name) + 1;
    let s: *mut JsonSource = libc::malloc(offset_of!(JsonSource, name) + n).cast();
    if s.is_null() {
        return Err(ENOMEM);
    }
    (*s).n_ref = 1;
    (*s).max_line = 0;
    (*s).max_column = 0;
    ptr::copy_nonoverlapping(name, source_name(s), n);
    Ok(Source(s))
}

unsafe fn source_name(s: *mut JsonSource) -> *mut c_char {
    s.byte_add(offset_of!(JsonSource, name)).cast()
}

unsafe fn source_ref(s: *mut JsonSource) -> *mut JsonSource {
    if !s.is_null() {
        (*s).n_ref += 1;
    }
    s
}

unsafe fn source_unref(s: *mut JsonSource) {
    if s.is_null() {
        return;
    }
    (*s).n_ref -= 1;
    if (*s).n_ref == 0 {
        libc::free(s.cast());
    }
}

/// Holds a reference to a source, or NULL.
struct Source(*mut JsonSource);

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: this is the holder of a reference, or NULL.
        unsafe { source_unref(self.0) };
    }
}

unsafe fn dereference(mut v: Ptr) -> Ptr {
    while is_regular(v) && has(v, REFERENCE) {
        v = (*v).body.reference;
    }
    v
}

unsafe fn depth(v: Ptr) -> u16 {
    let v = dereference(v);
    if is_regular(v) { (*v).depth } else { 0 }
}

/// The variant that a reference stands for, or a constant, if there is one for that value.
unsafe fn formalize(v: Ptr) -> Ptr {
    if v.is_null() {
        return v;
    }
    let v = dereference(v);
    let (is_simple, constant) = match sd_json_variant_type(v) {
        BOOLEAN if sd_json_variant_boolean(v) != 0 => (true, MAGIC_TRUE),
        BOOLEAN => (true, MAGIC_FALSE),
        NULL => (true, MAGIC_NULL),
        INTEGER => (sd_json_variant_integer(v) == 0, MAGIC_ZERO_INTEGER),
        UNSIGNED => (sd_json_variant_unsigned(v) == 0, MAGIC_ZERO_UNSIGNED),
        REAL => (is_zero(sd_json_variant_real(v)), MAGIC_ZERO_REAL),
        STRING => {
            let s = sd_json_variant_string(v);
            (s.is_null() || s.read() == 0, MAGIC_EMPTY_STRING)
        }
        ARRAY => (sd_json_variant_elements(v) == 0, MAGIC_EMPTY_ARRAY),
        OBJECT => (sd_json_variant_elements(v) == 0, MAGIC_EMPTY_OBJECT),
        _ => (false, v),
    };
    if is_simple { constant } else { v }
}

/// Like [`formalize`], but one that knows where it comes from stays.
unsafe fn conservative_formalize(v: Ptr) -> Ptr {
    if !is_regular(v) || !(*v).source.is_null() || (*v).line > 0 || (*v).column > 0 {
        return v;
    }
    formalize(v)
}

fn is_zero(d: f64) -> bool {
    d.classify() == FpCategory::Zero
}

fn real_equal(a: f64, b: f64) -> bool {
    is_zero(a - b)
}

const TWO_63: f64 = unsigned_to_real(1 << 63);

/// The conversions of C on x86-64. What is out of range becomes a number that is not equal to the original, while `as` would give the
/// largest integer, which as a real is.
const fn real_to_integer(d: f64) -> i64 {
    if d >= -TWO_63 && d < TWO_63 {
        d as i64
    } else {
        i64::MIN
    }
}

const fn real_to_unsigned(d: f64) -> u64 {
    if d >= TWO_63 {
        real_to_integer(d - TWO_63).cast_unsigned() ^ (1 << 63)
    } else {
        real_to_integer(d).cast_unsigned()
    }
}

#[expect(clippy::cast_precision_loss, reason = "that is what the callers check")]
const fn integer_to_real(i: i64) -> f64 {
    i as f64
}

#[expect(clippy::cast_precision_loss, reason = "likewise")]
const fn unsigned_to_real(u: u64) -> f64 {
    u as f64
}

/// With room for so many bytes in the body, and all zero.
unsafe fn variant_new(type_: sd_json_variant_type_t, space: usize) -> CResult<Variant> {
    let size = offset_of!(sd_json_variant, body)
        .checked_add(space)
        .ok_or(ENOMEM)?
        .max(size_of::<sd_json_variant>());
    let v: Ptr = libc::calloc(1, size).cast();
    if v.is_null() {
        return Err(ENOMEM);
    }
    (*v).head.n_ref = 1;
    (*v).type_ = type_ as i8;
    Ok(Variant(v))
}

/// An array or object that has no elements yet, with room for `n`.
unsafe fn compound_new(type_: sd_json_variant_type_t, n: usize) -> CResult<Variant> {
    let size = n
        .checked_add(1)
        .and_then(|n| n.checked_mul(size_of::<sd_json_variant>()))
        .ok_or(ENOMEM)?;
    let v: Ptr = libc::malloc(size).cast();
    if v.is_null() {
        return Err(ENOMEM);
    }
    v.write_bytes(0, 1);
    (*v).head.n_ref = 1;
    (*v).type_ = type_ as i8;
    Ok(Variant(v))
}

/// The next element of `parent`, all zero. It does not count yet.
unsafe fn next_element(parent: Ptr) -> Ptr {
    let w = parent.add(1 + (*parent).body.n_elements);
    w.write_bytes(0, 1);
    (*w).head.parent = parent;
    (*w).flags = EMBEDDED;
    w
}

/// The value of `b` for an element.
unsafe fn variant_set(a: Ptr, b: Ptr) {
    let b = dereference(b);
    if b.is_null() {
        (*a).type_ = NULL as i8;
        return;
    }
    let type_ = sd_json_variant_type(b);
    (*a).type_ = type_ as i8;
    match type_ {
        INTEGER => (*a).body.integer = sd_json_variant_integer(b),
        UNSIGNED => (*a).body.unsig = sd_json_variant_unsigned(b),
        REAL => (*a).body.real = sd_json_variant_real(b),
        BOOLEAN => (*a).body.boolean = sd_json_variant_boolean(b) != 0,
        NULL => {}
        STRING | ARRAY | OBJECT => {
            if type_ == STRING {
                let s = sd_json_variant_string(b);
                let n = libc::strnlen(s, INLINE_STRING_MAX + 1);
                if n <= INLINE_STRING_MAX {
                    ptr::copy_nonoverlapping(s, string_of(a), n + 1);
                    return;
                }
            }
            (*a).flags |= REFERENCE;
            (*a).body.reference = sd_json_variant_ref(conservative_formalize(b));
        }
        _ => not_reached(),
    }
}

unsafe fn string_of(v: Ptr) -> *mut c_char {
    // Not through the field: it has 8 bytes, the allocation may have more.
    v.byte_add(offset_of!(sd_json_variant, body)).cast()
}

unsafe fn copy_source(v: Ptr, from: Ptr) {
    if !is_regular(from) {
        return;
    }
    (*v).line = (*from).line;
    (*v).column = (*from).column;
    (*v).source = source_ref((*from).source);
}

/// There has to be room for it.
unsafe fn put_element(parent: Ptr, element: Ptr) -> CResult {
    let d = depth(element);
    if d >= DEPTH_MAX {
        return Err(-libc::ELNRNG);
    }
    (*parent).depth = (*parent).depth.max(d + 1);
    let w = next_element(parent);
    (*parent).body.n_elements += 1;
    variant_set(w, element);
    copy_source(w, element);
    Ok(())
}

unsafe fn set_flag(v: Ptr, flag: u8, on: bool) {
    if on {
        (*v).flags |= flag;
    } else {
        (*v).flags &= !flag;
    }
}

/// `ret` is a place for the result.
unsafe fn put_new(ret: *mut Ptr, v: CResult<Variant>) -> c_int {
    code(v.map(|v| {
        ret.write(v.into_raw());
        0
    }))
}

/// Bytes of the caller, or nothing.
unsafe fn bytes<'a>(p: *const c_void, n: usize) -> &'a [u8] {
    if n == 0 {
        &[]
    } else {
        slice::from_raw_parts(p.cast(), n)
    }
}

pub(crate) unsafe fn new_integer(i: i64) -> CResult<Variant> {
    if i == 0 {
        return Ok(Variant(MAGIC_ZERO_INTEGER));
    }
    variant_new(INTEGER, size_of::<i64>()).inspect(|v| (*v.0).body.integer = i)
}

unsafe fn new_unsigned(u: u64) -> CResult<Variant> {
    if u == 0 {
        return Ok(Variant(MAGIC_ZERO_UNSIGNED));
    }
    variant_new(UNSIGNED, size_of::<u64>()).inspect(|v| (*v.0).body.unsig = u)
}

unsafe fn new_real(d: f64) -> CResult<Variant> {
    match d.classify() {
        // JSON has no such numbers.
        FpCategory::Nan | FpCategory::Infinite => Ok(Variant(MAGIC_NULL)),
        FpCategory::Zero => Ok(Variant(MAGIC_ZERO_REAL)),
        _ => variant_new(REAL, size_of::<f64>()).inspect(|v| (*v.0).body.real = d),
    }
}

const fn new_boolean(b: bool) -> Variant {
    Variant(if b { MAGIC_TRUE } else { MAGIC_FALSE })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_integer(ret: *mut Ptr, i: i64) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_integer(i))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_unsigned(ret: *mut Ptr, u: u64) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_unsigned(u))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_real(ret: *mut Ptr, d: f64) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_real(d))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_boolean(ret: *mut Ptr, b: c_int) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, Ok(new_boolean(b != 0)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_null(ret: *mut Ptr) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    ret.write(MAGIC_NULL);
    0
}

type Encoder = fn(&[u8]) -> String;

const BASE64: Encoder = |p| base64mem(p);
const BASE32HEX: Encoder = |p| base32hexmem(p, false);
const HEX: Encoder = |p| hexmem(p);
const OCTESCAPE: Encoder = |p| octescape(p);

unsafe fn new_text(s: &str) -> CResult<Variant> {
    new_stringn(s.as_ptr().cast(), s.len())
}

/// `usize::MAX` is up to the NUL byte.
unsafe fn new_stringn(s: *const c_char, n: usize) -> CResult<Variant> {
    if s.is_null() {
        assert_return!(n == 0 || n == usize::MAX, Err(EINVAL));
        return Ok(Variant(MAGIC_NULL));
    }
    let s = if n == usize::MAX {
        CStr::from_ptr(s).to_bytes()
    } else if !libc::memchr(s.cast(), 0, n).is_null() {
        return Err(EINVAL);
    } else {
        bytes(s.cast(), n)
    };
    if s.is_empty() {
        return Ok(Variant(MAGIC_EMPTY_STRING));
    }
    if !utf8_is_valid(s) {
        return Err(-libc::EUCLEAN);
    }
    let v = variant_new(STRING, s.len() + 1)?;
    ptr::copy_nonoverlapping(s.as_ptr().cast(), string_of(v.0), s.len());
    Ok(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_stringn(
    ret: *mut Ptr,
    s: *const c_char,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_stringn(s, n))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_string(ret: *mut Ptr, s: *const c_char) -> c_int {
    sd_json_variant_new_stringn(ret, s, usize::MAX)
}

unsafe fn new_encoded(p: *const c_void, n: usize, encode: Encoder) -> CResult<Variant> {
    assert_return!(n == 0 || !p.is_null(), Err(EINVAL));
    new_text(&encode(bytes(p, n)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_base64(
    ret: *mut Ptr,
    p: *const c_void,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_encoded(p, n, BASE64))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_base32hex(
    ret: *mut Ptr,
    p: *const c_void,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_encoded(p, n, BASE32HEX))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_hex(
    ret: *mut Ptr,
    p: *const c_void,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_encoded(p, n, HEX))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_octescape(
    ret: *mut Ptr,
    p: *const c_void,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_encoded(p, n, OCTESCAPE))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_id128(ret: *mut Ptr, id: sd_id128_t) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_text(&Id128::from(id).to_string()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_uuid(ret: *mut Ptr, id: sd_id128_t) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_text(&Id128::from(id).to_uuid_string()))
}

unsafe fn new_array(array: *const Ptr, n: usize) -> CResult<Variant> {
    if n == 0 {
        return Ok(Variant(MAGIC_EMPTY_ARRAY));
    }
    assert_return!(!array.is_null(), Err(EINVAL));
    let v = compound_new(ARRAY, n)?;
    let mut normalized = true;
    for i in 0..n {
        let element = array.add(i).read();
        put_element(v.0, element)?;
        normalized &= is_normalized(element);
    }
    set_flag(v.0, NORMALIZED, normalized);
    Ok(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_array(
    ret: *mut Ptr,
    array: *mut Ptr,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_array(array, n))
}

unsafe fn new_array_bytes(p: *const c_void, n: usize) -> CResult<Variant> {
    if n == 0 {
        return Ok(Variant(MAGIC_EMPTY_ARRAY));
    }
    assert_return!(!p.is_null(), Err(EINVAL));
    let v = compound_new(ARRAY, n)?;
    for b in bytes(p, n) {
        let w = next_element(v.0);
        (*w).type_ = UNSIGNED as i8;
        (*w).body.unsig = u64::from(*b);
        (*v.0).body.n_elements += 1;
    }
    (*v.0).depth = 1;
    set_flag(v.0, NORMALIZED, true);
    Ok(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_array_bytes(
    ret: *mut Ptr,
    p: *const c_void,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_array_bytes(p, n))
}

/// How many strings are before the NULL.
unsafe fn strv_length(l: *const *mut c_char) -> usize {
    if l.is_null() {
        return 0;
    }
    (0..)
        .find(|i| l.add(*i).read().is_null())
        .unwrap_or_default()
}

pub(crate) unsafe fn new_array_strv(l: *const *mut c_char) -> CResult<Variant> {
    let n = strv_length(l);
    if n == 0 {
        return Ok(Variant(MAGIC_EMPTY_ARRAY));
    }
    let v = compound_new(ARRAY, n)?;
    (*v.0).depth = 1;
    for i in 0..n {
        let s = CStr::from_ptr(l.add(i).read());
        let w = next_element(v.0);
        (*w).type_ = STRING as i8;
        if s.count_bytes() > INLINE_STRING_MAX {
            (*w).body.reference = Variant::string(s)?.into_raw();
            (*w).flags |= REFERENCE;
        } else {
            if !utf8_is_valid(s.to_bytes()) {
                return Err(-libc::EUCLEAN);
            }
            ptr::copy_nonoverlapping(s.as_ptr(), string_of(w), s.count_bytes() + 1);
        }
        (*v.0).body.n_elements += 1;
    }
    set_flag(v.0, NORMALIZED, true);
    Ok(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_array_strv(
    ret: *mut Ptr,
    l: *mut *mut c_char,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_array_strv(l))
}

unsafe fn new_object(array: *const Ptr, n: usize) -> CResult<Variant> {
    if n == 0 {
        return Ok(Variant(MAGIC_EMPTY_OBJECT));
    }
    assert_return!(!array.is_null(), Err(EINVAL));
    assert_return!(n.is_multiple_of(2), Err(EINVAL));

    let v = compound_new(OBJECT, n)?;
    let mut previous: *const c_char = ptr::null();
    let (mut sorted, mut normalized) = (true, true);
    for i in 0..n {
        let element = array.add(i).read();
        if i % 2 == 0 {
            if sd_json_variant_is_string(element) == 0 {
                return Err(EINVAL);
            }
            let key = sd_json_variant_string(element);
            sorted &= previous.is_null() || libc::strcmp(key, previous) > 0;
            previous = key;
        } else {
            normalized &= is_normalized(element);
        }
        put_element(v.0, element)?;
    }
    set_flag(v.0, SORTED, sorted);
    set_flag(v.0, NORMALIZED, sorted && normalized);
    Ok(v)
}

/// Of keys and their values.
pub(crate) unsafe fn object(pairs: &[(&CStr, Ptr)]) -> CResult<Variant> {
    let keys = pairs
        .iter()
        .map(|(key, _)| Variant::string(key))
        .collect::<CResult<Vec<_>>>()?;
    let elements: Vec<Ptr> = keys
        .iter()
        .zip(pairs)
        .flat_map(|(key, (_, value))| [key.as_ptr(), *value])
        .collect();
    new_object(elements.as_ptr(), elements.len())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_new_object(
    ret: *mut Ptr,
    array: *mut Ptr,
    n: usize,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, new_object(array, n))
}

/// What of it may be a secret.
unsafe fn variant_size(v: Ptr) -> usize {
    let body = offset_of!(sd_json_variant, body);
    if has(v, REFERENCE) {
        return body + size_of::<Ptr>();
    }
    body + match i64::from((*v).type_) {
        STRING => libc::strlen(string_of(v)) + 1,
        INTEGER | UNSIGNED | REAL | ARRAY | OBJECT => 8,
        BOOLEAN => 1,
        NULL => 0,
        _ => not_reached(),
    }
}

/// Everything but the memory of `v` itself.
unsafe fn free_inner(v: Ptr, force_sensitive: bool) {
    source_unref((*v).source);
    let sensitive = force_sensitive || has(v, SENSITIVE);
    if has(v, REFERENCE) {
        if sensitive {
            sd_json_variant_sensitive((*v).body.reference);
        }
        sd_json_variant_unref((*v).body.reference);
        return;
    }
    if matches!(i64::from((*v).type_), ARRAY | OBJECT) {
        for i in 0..(*v).body.n_elements {
            free_inner(v.add(1 + i), sensitive);
        }
    }
    if sensitive {
        libc::explicit_bzero(v.cast(), variant_size(v));
    }
}

/// The one that is reference counted: `v`, or what it is a part of.
unsafe fn owner(mut v: Ptr) -> Ptr {
    while has(v, EMBEDDED) {
        v = (*v).head.parent;
    }
    assert!((*v).head.n_ref > 0, "a reference to a freed object");
    v
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_ref(v: Ptr) -> Ptr {
    if is_regular(v) {
        (*owner(v)).head.n_ref += 1;
    }
    v
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_unref(v: Ptr) -> Ptr {
    if is_regular(v) {
        let v = owner(v);
        (*v).head.n_ref -= 1;
        if (*v).head.n_ref == 0 {
            free_inner(v, false);
            libc::free(v.cast());
        }
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_unref_many(array: *mut Ptr, n: usize) {
    for i in 0..n {
        sd_json_variant_unref(array.add(i).read());
    }
    libc::free(array.cast());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_string(v: Ptr) -> *const c_char {
    let v = dereference(v);
    if v == MAGIC_EMPTY_STRING {
        c"".as_ptr()
    } else if is_const_string(v) {
        v.cast::<c_char>().sub(1)
    } else if is_regular(v) && i64::from((*v).type_) == STRING {
        string_of(v)
    } else {
        ptr::null()
    }
}

/// One that is regular and of that type, or that stands for such a one.
unsafe fn regular_of_type(v: Ptr, type_: sd_json_variant_type_t) -> Option<Ptr> {
    let v = dereference(v);
    (is_regular(v) && i64::from((*v).type_) == type_).then_some(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_boolean(v: Ptr) -> c_int {
    (v == MAGIC_TRUE || regular_of_type(v, BOOLEAN).is_some_and(|v| (*v).body.boolean)).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_integer(v: Ptr) -> i64 {
    let v = dereference(v);
    if !is_regular(v) {
        return 0;
    }
    match i64::from((*v).type_) {
        INTEGER => (*v).body.integer,
        UNSIGNED => i64::try_from((*v).body.unsig).unwrap_or(0),
        REAL => {
            let converted = real_to_integer((*v).body.real);
            if real_equal(integer_to_real(converted), (*v).body.real) {
                converted
            } else {
                0
            }
        }
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_unsigned(v: Ptr) -> u64 {
    let v = dereference(v);
    if !is_regular(v) {
        return 0;
    }
    match i64::from((*v).type_) {
        INTEGER => u64::try_from((*v).body.integer).unwrap_or(0),
        UNSIGNED => (*v).body.unsig,
        REAL => {
            let converted = real_to_unsigned((*v).body.real);
            if real_equal(unsigned_to_real(converted), (*v).body.real) {
                converted
            } else {
                0
            }
        }
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_real(v: Ptr) -> f64 {
    let v = dereference(v);
    if !is_regular(v) {
        return 0.0;
    }
    match i64::from((*v).type_) {
        REAL => (*v).body.real,
        INTEGER => {
            let converted = integer_to_real((*v).body.integer);
            if real_to_integer(converted) == (*v).body.integer {
                converted
            } else {
                0.0
            }
        }
        UNSIGNED => {
            let converted = unsigned_to_real((*v).body.unsig);
            if real_to_unsigned(converted) == (*v).body.unsig {
                converted
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_negative(v: Ptr) -> c_int {
    let v = dereference(v);
    (is_regular(v)
        && match i64::from((*v).type_) {
            REAL => (*v).body.real < 0.0,
            INTEGER => (*v).body.integer < 0,
            _ => false,
        })
    .into()
}

/// NULL, `null`, or without elements, and nothing else.
pub(crate) unsafe fn is_blank(v: Ptr, type_: sd_json_variant_type_t) -> bool {
    v.is_null() || has_type(v, NULL) || (has_type(v, type_) && sd_json_variant_elements(v) == 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_blank_object(v: Ptr) -> c_int {
    is_blank(v, OBJECT).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_blank_array(v: Ptr) -> c_int {
    is_blank(v, ARRAY).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_type(v: Ptr) -> sd_json_variant_type_t {
    match v {
        _ if v.is_null() => TYPE_INVALID,
        _ if is_const_string(v) => STRING,
        MAGIC_TRUE | MAGIC_FALSE => BOOLEAN,
        MAGIC_NULL => NULL,
        MAGIC_ZERO_INTEGER => INTEGER,
        MAGIC_ZERO_UNSIGNED => UNSIGNED,
        MAGIC_ZERO_REAL => REAL,
        MAGIC_EMPTY_STRING => STRING,
        MAGIC_EMPTY_ARRAY => ARRAY,
        MAGIC_EMPTY_OBJECT => OBJECT,
        _ => (*v).type_.into(),
    }
}

/// Numbers have each type that can hold them without a loss.
pub(crate) unsafe fn has_type(v: Ptr, type_: sd_json_variant_type_t) -> bool {
    let v = dereference(v);
    if v.is_null() {
        return false;
    }
    let real_type = sd_json_variant_type(v);
    if real_type == type_ {
        return true;
    }
    if is_magic_zero(v) && matches!(type_, INTEGER | UNSIGNED | REAL | NUMBER) {
        return true;
    }
    if !is_regular(v) {
        return false;
    }
    let body = &(*v).body;
    match (real_type, type_) {
        (INTEGER | UNSIGNED | REAL, NUMBER) => true,
        (INTEGER, UNSIGNED) => body.integer >= 0,
        (UNSIGNED, INTEGER) => i64::try_from(body.unsig).is_ok(),
        (INTEGER, REAL) => real_to_integer(integer_to_real(body.integer)) == body.integer,
        (UNSIGNED, REAL) => real_to_unsigned(unsigned_to_real(body.unsig)) == body.unsig,
        (REAL, INTEGER) => real_equal(integer_to_real(real_to_integer(body.real)), body.real),
        (REAL, UNSIGNED) => real_equal(unsigned_to_real(real_to_unsigned(body.real)), body.real),
        _ => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_has_type(v: Ptr, type_: sd_json_variant_type_t) -> c_int {
    has_type(v, type_).into()
}

macro_rules! is_type {
    ($($name:ident $type:ident;)*) => {
        $(
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(v: Ptr) -> c_int {
                has_type(v, $type).into()
            }
        )*
    };
}

is_type! {
    sd_json_variant_is_string STRING;
    sd_json_variant_is_integer INTEGER;
    sd_json_variant_is_unsigned UNSIGNED;
    sd_json_variant_is_real REAL;
    sd_json_variant_is_number NUMBER;
    sd_json_variant_is_boolean BOOLEAN;
    sd_json_variant_is_array ARRAY;
    sd_json_variant_is_object OBJECT;
    sd_json_variant_is_null NULL;
}

/// An array or object that is not one of the constants.
unsafe fn regular_compound(v: Ptr) -> Option<Ptr> {
    regular_of_type(v, ARRAY).or_else(|| regular_of_type(v, OBJECT))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_elements(v: Ptr) -> usize {
    regular_compound(v).map_or(0, |v| (*v).body.n_elements)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_by_index(v: Ptr, index: usize) -> Ptr {
    match regular_compound(v) {
        Some(v) if index < (*v).body.n_elements => conservative_formalize(v.add(1 + index)),
        _ => ptr::null_mut(),
    }
}

/// Which of the pairs has that key.
unsafe fn find_key(v: Ptr, key: *const c_char) -> Option<usize> {
    let compare = |i: usize| libc::strcmp(key, sd_json_variant_string(v.add(1 + 2 * i)));
    let n = (*v).body.n_elements / 2;
    if !has(v, SORTED) {
        return (0..n).find(|i| compare(*i) == 0);
    }
    let (mut a, mut b) = (0, n);
    while b > a {
        let i = usize::midpoint(a, b);
        match compare(i) {
            0 => return Some(i),
            ..0 => b = i,
            _ => a = i + 1,
        }
    }
    None
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_by_key_full(
    v: Ptr,
    key: *const c_char,
    ret_key: *mut Ptr,
) -> Ptr {
    let object = regular_of_type(v, OBJECT).filter(|_| !key.is_null());
    let (k, value) = object
        .and_then(|v| find_key(v, key).map(|i| v.add(1 + 2 * i)))
        .map_or((ptr::null_mut(), ptr::null_mut()), |k| {
            (conservative_formalize(k), conservative_formalize(k.add(1)))
        });
    put(ret_key, k);
    value
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_by_key(v: Ptr, key: *const c_char) -> Ptr {
    sd_json_variant_by_key_full(v, key, ptr::null_mut())
}

unsafe fn objects_equal(a: Ptr, b: Ptr, n: usize) -> bool {
    // C marks the keys of `b` themselves, which crashes if one is a constant.
    let mut seen = vec![false; n / 2];
    (0..n / 2).all(|i| {
        let (key, value) = (
            sd_json_variant_by_index(a, 2 * i),
            sd_json_variant_by_index(a, 2 * i + 1),
        );
        (0..n / 2)
            .find(|j| {
                !seen[*j]
                    && equal(key, sd_json_variant_by_index(b, 2 * j))
                    && equal(value, sd_json_variant_by_index(b, 2 * j + 1))
            })
            .inspect(|j| seen[*j] = true)
            .is_some()
    })
}

unsafe fn equal(a: Ptr, b: Ptr) -> bool {
    let (a, b) = (formalize(a), formalize(b));
    if a == b {
        return true;
    }
    let type_ = sd_json_variant_type(a);
    if !has_type(b, type_) {
        return false;
    }
    match type_ {
        STRING => libc::strcmp(sd_json_variant_string(a), sd_json_variant_string(b)) == 0,
        INTEGER => sd_json_variant_integer(a) == sd_json_variant_integer(b),
        UNSIGNED => sd_json_variant_unsigned(a) == sd_json_variant_unsigned(b),
        REAL => real_equal(sd_json_variant_real(a), sd_json_variant_real(b)),
        BOOLEAN => sd_json_variant_boolean(a) == sd_json_variant_boolean(b),
        NULL => true,
        ARRAY | OBJECT => {
            let n = sd_json_variant_elements(a);
            if n != sd_json_variant_elements(b) {
                return false;
            }
            if type_ == OBJECT {
                return objects_equal(a, b, n);
            }
            (0..n).all(|i| {
                equal(
                    sd_json_variant_by_index(a, i),
                    sd_json_variant_by_index(b, i),
                )
            })
        }
        _ => not_reached(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_equal(a: Ptr, b: Ptr) -> c_int {
    equal(a, b).into()
}

/// The constants are never sensitive.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_sensitive(v: Ptr) {
    let v = formalize(v);
    if is_regular(v) {
        (*v).flags |= SENSITIVE;
    }
}

pub(crate) unsafe fn is_sensitive(v: Ptr) -> bool {
    let v = formalize(v);
    is_regular(v) && has(v, SENSITIVE)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_sensitive(v: Ptr) -> c_int {
    is_sensitive(v).into()
}

pub(crate) unsafe fn is_sensitive_recursive(v: Ptr) -> bool {
    if is_sensitive(v) {
        return true;
    }
    if !is_regular(v) {
        return false;
    }
    if has(v, RECURSIVE_SENSITIVE) {
        return true;
    }
    let found = matches!(i64::from((*v).type_), ARRAY | OBJECT)
        && if has(v, REFERENCE) {
            is_sensitive_recursive((*v).body.reference)
        } else {
            (0..(*v).body.n_elements)
                .any(|i| is_sensitive_recursive(sd_json_variant_by_index(v, i)))
        };
    // Only remembered if there is one: others can become sensitive later on.
    if found {
        (*v).flags |= RECURSIVE_SENSITIVE;
    }
    found
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_sensitive_recursive(v: Ptr) -> c_int {
    is_sensitive_recursive(v).into()
}

unsafe fn propagate_sensitive(from: Ptr, to: Ptr) {
    if is_sensitive(from) {
        sd_json_variant_sensitive(to);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_get_source(
    v: Ptr,
    ret_source: *mut *const c_char,
    ret_line: *mut c_uint,
    ret_column: *mut c_uint,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    let (source, line, column) = source_of(v);
    put(ret_source, source);
    put(ret_line, line);
    put(ret_column, column);
    0
}

unsafe fn source_of(v: Ptr) -> (*const c_char, c_uint, c_uint) {
    if !is_regular(v) {
        return (ptr::null(), 0, 0);
    }
    let name = if (*v).source.is_null() {
        ptr::null()
    } else {
        source_name((*v).source).cast_const()
    };
    (name, (*v).line, (*v).column)
}

pub(crate) unsafe fn is_normalized(v: Ptr) -> bool {
    // Reals cannot be compared sensibly.
    if has_type(v, REAL) && !has_type(v, INTEGER) && !has_type(v, UNSIGNED) {
        return false;
    }
    if sd_json_variant_elements(v) == 0 {
        return true;
    }
    has(v, NORMALIZED)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_normalized(v: Ptr) -> c_int {
    is_normalized(v).into()
}

/// Whether the keys are, if it is an object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_is_sorted(v: Ptr) -> c_int {
    (!has_type(v, OBJECT) || sd_json_variant_elements(v) <= 1 || has(v, SORTED)).into()
}

/// Frees the strings of an unfinished list, after erasing them if that is asked for.
struct PartialStrv {
    l: *mut *mut c_char,
    n: usize,
    erase: bool,
}

impl Drop for PartialStrv {
    fn drop(&mut self) {
        // SAFETY: the first `n` elements are strings from malloc(), and so is the array.
        unsafe {
            for i in 0..self.n {
                let s = self.l.add(i).read();
                if self.erase {
                    libc::explicit_bzero(s.cast(), libc::strlen(s));
                }
                libc::free(s.cast());
            }
            libc::free(self.l.cast());
        }
    }
}

unsafe fn variant_strv(v: Ptr) -> CResult<*mut *mut c_char> {
    if !v.is_null() && !has_type(v, NULL) && !has_type(v, ARRAY) {
        return Err(EINVAL);
    }
    let n = sd_json_variant_elements(v);
    let l: *mut *mut c_char = libc::calloc(n + 1, size_of::<*mut c_char>()).cast();
    if l.is_null() {
        return Err(ENOMEM);
    }
    let mut list = PartialStrv {
        l,
        n: 0,
        erase: is_sensitive(v),
    };
    for i in 0..n {
        let e = sd_json_variant_by_index(v, i);
        list.erase |= is_sensitive(e);
        if !has_type(e, STRING) {
            return Err(EINVAL);
        }
        let s = strdup(CStr::from_ptr(sd_json_variant_string(e)).to_bytes()).map_err(neg)?;
        list.l.add(i).write(s);
        list.n += 1;
    }
    Ok(std::mem::ManuallyDrop::new(list).l)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_strv(v: Ptr, ret: *mut *mut *mut c_char) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    code(variant_strv(v).map(|l| {
        ret.write(l);
        0
    }))
}

unsafe fn decode(
    v: Ptr,
    ret: *mut *mut c_void,
    ret_size: *mut usize,
    decoder: fn(&[u8]) -> Result<Vec<u8>, Errno>,
) -> CResult<c_int> {
    if !has_type(v, STRING) {
        return Err(EINVAL);
    }
    let s = CStr::from_ptr(sd_json_variant_string(v)).to_bytes();
    let mut data = decoder(s).map_err(neg)?;
    if !ret.is_null() {
        // There is a NUL byte after the data, for those that expect a string.
        let p = libc::malloc(data.len() + 1).cast::<u8>();
        if p.is_null() {
            return Err(ENOMEM);
        }
        ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        p.add(data.len()).write(0);
        ret.write(p.cast());
    }
    put(ret_size, data.len());
    if is_sensitive(v) {
        drop(Erased::from(std::mem::take(&mut data)));
    }
    Ok(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_unbase64(
    v: Ptr,
    ret: *mut *mut c_void,
    ret_size: *mut usize,
) -> c_int {
    code(decode(v, ret, ret_size, |s| unbase64mem(s)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_unhex(
    v: Ptr,
    ret: *mut *mut c_void,
    ret_size: *mut usize,
) -> c_int {
    code(decode(v, ret, ret_size, |s| unhexmem(s)))
}

const TYPE_NAMES: [&CStr; 9] = [
    c"string",
    c"integer",
    c"unsigned",
    c"real",
    c"number",
    c"boolean",
    c"array",
    c"object",
    c"null",
];

#[unsafe(no_mangle)]
pub extern "C" fn sd_json_variant_type_to_string(i: sd_json_variant_type_t) -> *const c_char {
    usize::try_from(i)
        .ok()
        .and_then(|i| TYPE_NAMES.get(i))
        .map_or(ptr::null(), |s| s.as_ptr())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_type_from_string(
    s: *const c_char,
) -> sd_json_variant_type_t {
    if s.is_null() {
        return TYPE_INVALID;
    }
    let s = CStr::from_ptr(s);
    TYPE_NAMES
        .iter()
        .position(|name| *name == s)
        .map_or(TYPE_INVALID, |i| i as sd_json_variant_type_t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is out of range must not compare equal to the number it came from.
    #[test]
    fn conversions_out_of_range() {
        for (d, i, u) in [
            (TWO_63, i64::MIN, 1 << 63),
            (2.0 * TWO_63, i64::MIN, 0),
            (-1.0, -1, u64::MAX),
            (-2.0 * TWO_63, i64::MIN, 1 << 63),
            (1e300, i64::MIN, 0),
            (3.7, 3, 3),
        ] {
            assert_eq!(real_to_integer(d), i, "{d}");
            assert_eq!(real_to_unsigned(d), u, "{d}");
        }
    }
}
