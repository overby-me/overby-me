//! From the fields of an object to those of a struct.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::{fmt, ptr};

use sd_basic::Errno;
use sd_basic::log::{Cause, LOG_DEBUG, LOG_ERR, LOG_WARNING, log_enabled, log_internal};
use sd_basic::parse_util::{safe_atod, safe_atoi64, safe_atou64};
use sd_basic::sd_messages::SD_MESSAGE_INVALID_CONFIGURATION;
use sd_basic::signal_util::{signal_from_string, signal_valid};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::user_util::uid_is_valid;

use super::{
    ARRAY, BOOLEAN, CResult, EINVAL, INTEGER, MAGIC_EMPTY_OBJECT, NULL, OBJECT, Ptr, REAL, STRING,
    TYPE_INVALID, UNSIGNED, Variant, has_type, replace, sd_json_variant_boolean,
    sd_json_variant_by_index, sd_json_variant_elements, sd_json_variant_integer,
    sd_json_variant_real, sd_json_variant_string, sd_json_variant_type, sd_json_variant_type_t,
    sd_json_variant_type_to_string, sd_json_variant_unsigned, source_of,
};
use crate::ffi::{assert_return, neg, put, strdup, strv};
use crate::sd_id128::{sd_id128_from_string, sd_id128_t};

pub type sd_json_dispatch_flags_t = i64;

const PERMISSIVE: i64 = 1 << 0;
pub(crate) const MANDATORY: i64 = 1 << 1;
const LOG: i64 = 1 << 2;
const DEBUG: i64 = 1 << 3;
const WARNING: i64 = 1 << 4;
const STRICT: i64 = 1 << 5;
const ALLOW_EXTENSIONS: i64 = 1 << 7;
const NULLABLE: i64 = 1 << 8;
const REFUSE_NULL: i64 = 1 << 9;

pub type sd_json_dispatch_callback_t = Option<
    unsafe extern "C" fn(*const c_char, Ptr, sd_json_dispatch_flags_t, *mut c_void) -> c_int,
>;

#[repr(C)]
pub struct sd_json_dispatch_field {
    /// NULL ends the table. The largest pointer matches every key.
    name: *const c_char,
    type_: sd_json_variant_type_t,
    callback: sd_json_dispatch_callback_t,
    offset: usize,
    flags: sd_json_dispatch_flags_t,
}

impl sd_json_dispatch_field {
    pub(crate) const END: Self = Self {
        name: ptr::null(),
        type_: 0,
        callback: None,
        offset: 0,
        flags: 0,
    };

    /// For a variable that `userdata` points to.
    pub(crate) const fn new(
        name: &'static CStr,
        type_: sd_json_variant_type_t,
        callback: sd_json_dispatch_callback_t,
        flags: sd_json_dispatch_flags_t,
    ) -> Self {
        Self {
            name: name.as_ptr(),
            type_,
            callback,
            offset: 0,
            flags,
        }
    }
}

/// Text of the caller for a message.
struct Text(*const c_char);

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_null() {
            return f.write_str("n/a");
        }
        // SAFETY: only made of C strings.
        f.write_str(&unsafe { CStr::from_ptr(self.0) }.to_string_lossy())
    }
}

const fn dispatch_level(flags: sd_json_dispatch_flags_t) -> i32 {
    if flags & LOG == 0 || flags & DEBUG != 0 {
        LOG_DEBUG
    } else if flags & (PERMISSIVE | WARNING) != 0 {
        LOG_WARNING
    } else {
        LOG_ERR
    }
}

unsafe fn json_log(
    variant: Ptr,
    flags: sd_json_dispatch_flags_t,
    cause: Cause,
    message: fmt::Arguments<'_>,
) {
    let level = dispatch_level(flags);
    if !log_enabled(level) {
        return;
    }
    let (source, line, column) = source_of(variant);
    let known = line > 0 && column > 0;
    let source = Text(source);
    let mut fields: Vec<(&str, &dyn fmt::Display)> =
        vec![("MESSAGE_ID", &SD_MESSAGE_INVALID_CONFIGURATION)];
    if known {
        if !source.0.is_null() {
            fields.push(("CONFIG_FILE", &source));
        }
        fields.extend::<[(&str, &dyn fmt::Display); 2]>([
            ("CONFIG_LINE", &line),
            ("CONFIG_COLUMN", &column),
        ]);
    }
    let log = |message| {
        log_internal(
            level,
            cause,
            (file!(), line!(), module_path!()),
            &fields,
            message,
        );
    };
    if !known {
        log(message);
    } else if source.0.is_null() {
        log(format_args!("(string):{line}:{column}: {message}"));
    } else {
        log(format_args!("{source}:{line}:{column}: {message}"));
    }
}

/// Logs, and evaluates to the error.
macro_rules! refuse {
    ($variant:expr, $flags:expr, $error:ident, $($arg:tt)+) => {{
        json_log($variant, $flags, Cause::None, format_args!($($arg)+));
        neg(Errno::$error)
    }};
}

unsafe fn dispatch_userdata(p: &sd_json_dispatch_field, userdata: *mut c_void) -> *mut c_void {
    if userdata.is_null() {
        // The offset is all of the address then.
        return ptr::with_exposed_provenance_mut(p.offset);
    }
    userdata.byte_add(p.offset)
}

/// The entries before the one without a name.
unsafe fn table_entries<'a>(table: *const sd_json_dispatch_field) -> &'a [sd_json_dispatch_field] {
    if table.is_null() {
        return &[];
    }
    let n = (0..)
        .find(|i| (*table.add(*i)).name.is_null())
        .unwrap_or_default();
    std::slice::from_raw_parts(table, n)
}

struct Dispatch<'a> {
    table: &'a [sd_json_dispatch_field],
    found: Vec<bool>,
    bad: sd_json_dispatch_callback_t,
    flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
}

/// The error, and the field that caused it.
type Refused = (c_int, *const c_char);

impl Dispatch<'_> {
    /// A key that is in the table. Whether it was taken.
    unsafe fn known(&mut self, i: usize, key: *const c_char, value: Ptr) -> Result<bool, Refused> {
        let p = &self.table[i];
        let flags = self.flags | p.flags;
        let is_null = has_type(value, NULL);
        let error = if p.type_ != TYPE_INVALID
            && !has_type(value, p.type_)
            && !(flags & NULLABLE != 0 && is_null)
        {
            refuse!(
                value,
                flags,
                EINVAL,
                "Object field '{}' has wrong type {}, expected {}.",
                Text(key),
                Text(sd_json_variant_type_to_string(sd_json_variant_type(value))),
                Text(sd_json_variant_type_to_string(p.type_))
            )
        } else if flags & REFUSE_NULL != 0 && is_null {
            refuse!(
                value,
                flags,
                EINVAL,
                "Object field '{}' may not be null.",
                Text(key)
            )
        } else if std::mem::replace(&mut self.found[i], true) {
            refuse!(
                value,
                flags,
                ENOTUNIQ,
                "Duplicate object field '{}'.",
                Text(key)
            )
        } else {
            let Some(callback) = p.callback else {
                return Ok(true);
            };
            let r = callback(key, value, flags, dispatch_userdata(p, self.userdata));
            if r >= 0 {
                return Ok(true);
            }
            return if flags & PERMISSIVE != 0 {
                Ok(false)
            } else {
                Err((r, key))
            };
        };
        if flags & PERMISSIVE != 0 {
            Ok(false)
        } else {
            Err((error, p.name))
        }
    }

    unsafe fn unknown(&self, key: *const c_char, value: Ptr) -> Result<bool, Refused> {
        let error = if let Some(bad) = self.bad {
            let r = bad(key, value, self.flags, self.userdata);
            if r >= 0 {
                return Ok(true);
            }
            r
        } else if self.flags & ALLOW_EXTENSIONS != 0 {
            return Ok(false);
        } else {
            refuse!(
                value,
                self.flags,
                EADDRNOTAVAIL,
                "Unexpected object field '{}'.",
                Text(key)
            )
        };
        if self.flags & PERMISSIVE != 0 {
            Ok(false)
        } else {
            Err((error, key))
        }
    }

    unsafe fn run(&mut self, v: Ptr) -> Result<c_int, Refused> {
        let mut done = 0;
        for i in (0..sd_json_variant_elements(v)).step_by(2) {
            let key = sd_json_variant_string(sd_json_variant_by_index(v, i));
            let value = sd_json_variant_by_index(v, i + 1);
            let entry = self
                .table
                .iter()
                .position(|p| p.name.addr() == usize::MAX || libc::strcmp(key, p.name) == 0);
            done += c_int::from(match entry {
                Some(entry) => self.known(entry, key, value)?,
                None => self.unknown(key, value)?,
            });
        }
        for (p, found) in self.table.iter().zip(&self.found) {
            if p.flags & MANDATORY != 0 && !found {
                let flags = p.flags | self.flags;
                let error = refuse!(v, flags, ENXIO, "Missing object field '{}'.", Text(p.name));
                if flags & PERMISSIVE == 0 {
                    return Err((error, p.name));
                }
            }
        }
        Ok(done)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_full(
    v: Ptr,
    table: *const sd_json_dispatch_field,
    bad: sd_json_dispatch_callback_t,
    flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
    reterr_bad_field: *mut *const c_char,
) -> c_int {
    let v = if v.is_null() { MAGIC_EMPTY_OBJECT } else { v };
    if !has_type(v, OBJECT) {
        let error = refuse!(v, flags, EINVAL, "JSON variant is not an object.");
        if flags & PERMISSIVE != 0 {
            return 0;
        }
        put(reterr_bad_field, ptr::null());
        return error;
    }
    let table = table_entries(table);
    let mut dispatch = Dispatch {
        table,
        found: vec![false; table.len()],
        bad,
        flags,
        userdata,
    };
    match dispatch.run(v) {
        Ok(done) => done,
        Err((r, field)) => {
            put(reterr_bad_field, field);
            r
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch(
    v: Ptr,
    table: *const sd_json_dispatch_field,
    flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
) -> c_int {
    sd_json_dispatch_full(v, table, None, flags, userdata, ptr::null_mut())
}

/// The callbacks for tables. The value is written as a `$type`, `null` stands for `$null`.
macro_rules! dispatch_function {
    ($($name:ident $type:ty, $null:expr, $value:ident;)*) => {
        $(
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(
                name: *const c_char,
                variant: Ptr,
                flags: sd_json_dispatch_flags_t,
                userdata: *mut c_void,
            ) -> c_int {
                assert_return!(!variant.is_null(), EINVAL);
                assert_return!(!userdata.is_null(), EINVAL);
                let value: CResult<$type> = if has_type(variant, NULL) {
                    Ok($null)
                } else {
                    $value(&Text(name), variant, flags)
                };
                match value {
                    Ok(value) => {
                        userdata.cast::<$type>().write(value);
                        0
                    }
                    Err(e) => e,
                }
            }
        )*
    };
}

dispatch_function! {
    sd_json_dispatch_stdbool bool, false, boolean;
    sd_json_dispatch_intbool c_int, 0, int_boolean;
    sd_json_dispatch_tristate c_int, -1, int_boolean;
    sd_json_dispatch_int64 i64, -1, int64;
    sd_json_dispatch_int32 i32, -1, small_int;
    sd_json_dispatch_int16 i16, -1, small_int;
    sd_json_dispatch_int8 i8, -1, small_int;
    sd_json_dispatch_uint64 u64, u64::MAX, uint64;
    sd_json_dispatch_uint32 u32, u32::MAX, small_uint;
    sd_json_dispatch_uint16 u16, u16::MAX, small_uint;
    sd_json_dispatch_uint8 u8, u8::MAX, small_uint;
    sd_json_dispatch_double f64, f64::NAN, double;
    sd_json_dispatch_uid_gid libc::uid_t, libc::uid_t::MAX, uid_gid;
    sd_json_dispatch_signal c_int, -libc::EINVAL, signal;
    sd_json_dispatch_const_string *const c_char, ptr::null(), string;
}

unsafe fn boolean(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<bool> {
    if !has_type(v, BOOLEAN) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a boolean."
        ));
    }
    Ok(sd_json_variant_boolean(v) != 0)
}

unsafe fn int_boolean(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<c_int> {
    boolean(name, v, flags).map(c_int::from)
}

/// Text that is no number cannot be one because of what is not UTF-8 in it either.
unsafe fn text<'a>(v: Ptr) -> &'a str {
    let s = sd_json_variant_string(v);
    if s.is_null() {
        return "";
    }
    CStr::from_ptr(s).to_str().unwrap_or_default()
}

/// Other implementations of JSON cannot represent all numbers of 64 bits, so they may come as a string.
unsafe fn int64(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<i64> {
    if has_type(v, STRING)
        && let Ok(i) = safe_atoi64(text(v))
    {
        return Ok(i);
    }
    if !has_type(v, INTEGER) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an integer, nor one formatted as decimal string."
        ));
    }
    Ok(sd_json_variant_integer(v))
}

unsafe fn uint64(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<u64> {
    if has_type(v, STRING)
        && let Ok(u) = safe_atou64(text(v))
    {
        return Ok(u);
    }
    if !has_type(v, UNSIGNED) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an unsigned integer, nor one formatted as decimal string."
        ));
    }
    Ok(sd_json_variant_unsigned(v))
}

unsafe fn small_int<T: TryFrom<i64>>(
    name: &Text,
    v: Ptr,
    flags: sd_json_dispatch_flags_t,
) -> CResult<T> {
    T::try_from(int64(name, v, flags)?)
        .map_err(|_e| refuse!(v, flags, ERANGE, "JSON field '{name}' out of bounds."))
}

unsafe fn small_uint<T: TryFrom<u64>>(
    name: &Text,
    v: Ptr,
    flags: sd_json_dispatch_flags_t,
) -> CResult<T> {
    T::try_from(uint64(name, v, flags)?)
        .map_err(|_e| refuse!(v, flags, ERANGE, "JSON field '{name}' out of bounds."))
}

unsafe fn double(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<f64> {
    if has_type(v, STRING)
        && let Ok(d) = safe_atod(text(v))
    {
        return Ok(d);
    }
    if !has_type(v, REAL) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a floating point value, nor one formatted as string."
        ));
    }
    Ok(sd_json_variant_real(v))
}

unsafe fn uid_gid(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<libc::uid_t> {
    let id = small_uint(name, v, flags)?;
    if !uid_is_valid(id) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid UID/GID."
        ));
    }
    Ok(id)
}

unsafe fn signal(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<c_int> {
    let signo = if has_type(v, STRING) {
        signal_from_string(text(v)).ok()
    } else {
        Some(small_int(name, v, flags)?).filter(|s| signal_valid(*s))
    };
    signo.ok_or_else(|| {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid signal."
        )
    })
}

/// With `STRICT` nothing that could do harm on a terminal or in a shell.
unsafe fn check_safe(
    name: &Text,
    v: Ptr,
    flags: sd_json_dispatch_flags_t,
) -> CResult<*const c_char> {
    let allowed = StringSafeFlags::ALLOW_EMPTY | StringSafeFlags::ALLOW_GLOBS;
    if flags & STRICT != 0 && !string_is_safe(text(v), allowed) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' contains unsafe characters, refusing."
        ));
    }
    Ok(sd_json_variant_string(v))
}

unsafe fn string(name: &Text, v: Ptr, flags: sd_json_dispatch_flags_t) -> CResult<*const c_char> {
    if !has_type(v, STRING) {
        return Err(refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a string."
        ));
    }
    check_safe(name, v, flags)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_string(
    name: *const c_char,
    variant: Ptr,
    flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!variant.is_null(), EINVAL);
    assert_return!(!userdata.is_null(), EINVAL);
    let place = userdata.cast::<*mut c_char>();
    if has_type(variant, NULL) {
        libc::free(place.replace(ptr::null_mut()).cast());
        return 0;
    }
    let s = match string(&Text(name), variant, flags) {
        Ok(s) => s,
        Err(e) => return e,
    };
    // The same text stays where it is.
    if !(*place).is_null() && libc::strcmp(*place, s) == 0 {
        return 0;
    }
    match strdup(CStr::from_ptr(s).to_bytes()) {
        Ok(new) => {
            libc::free(place.replace(new).cast());
            0
        }
        Err(e) => {
            json_log(
                variant,
                flags,
                Cause::Described(e),
                format_args!("Failed to allocate string"),
            );
            neg(e)
        }
    }
}

unsafe fn strv_free(l: *mut *mut c_char) {
    if l.is_null() {
        return;
    }
    let mut i = l;
    while !(*i).is_null() {
        libc::free((*i).cast());
        i = i.add(1);
    }
    libc::free(l.cast());
}

/// The strings of an array, or the one that is there instead of an array.
unsafe fn strings<'a>(
    name: &Text,
    v: Ptr,
    flags: sd_json_dispatch_flags_t,
) -> CResult<Vec<&'a CStr>> {
    if has_type(v, STRING) {
        return Ok(vec![CStr::from_ptr(check_safe(name, v, flags)?)]);
    }
    (0..sd_json_variant_elements(v))
        .map(|i| {
            let e = sd_json_variant_by_index(v, i);
            if !has_type(e, STRING) {
                return Err(refuse!(
                    e,
                    flags,
                    EINVAL,
                    "JSON array element is not a string."
                ));
            }
            check_safe(name, e, flags).map(|s| CStr::from_ptr(s))
        })
        .collect()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_strv(
    name: *const c_char,
    variant: Ptr,
    flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!variant.is_null(), EINVAL);
    assert_return!(!userdata.is_null(), EINVAL);
    let place = userdata.cast::<*mut *mut c_char>();
    if has_type(variant, NULL) {
        strv_free(place.replace(ptr::null_mut()));
        return 0;
    }
    if !has_type(variant, STRING) && !has_type(variant, ARRAY) {
        // Upstream mixes up two arguments here, so the flags are the errno: without any this is no error.
        json_log(
            variant,
            i64::from(libc::EINVAL),
            Cause::None,
            format_args!("JSON field '{}' is not an array.", Text(name)),
        );
        return -((flags as c_int).wrapping_abs() & !(1 << 30));
    }
    let l = match strings(&Text(name), variant, flags) {
        Ok(l) => l,
        Err(e) => return e,
    };
    let new = if l.is_empty() && !has_type(variant, STRING) {
        // An empty array gives no list at all.
        ptr::null_mut()
    } else {
        let l: Vec<&[u8]> = l.into_iter().map(CStr::to_bytes).collect();
        match strv(&l) {
            Ok(new) => new,
            Err(e) => {
                sd_basic::log_oom!();
                return neg(e);
            }
        }
    };
    strv_free(place.replace(new));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_variant(
    _name: *const c_char,
    variant: Ptr,
    _flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!variant.is_null(), EINVAL);
    assert_return!(!userdata.is_null(), EINVAL);
    replace(userdata.cast(), Variant::new_ref(variant));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_variant_noref(
    _name: *const c_char,
    variant: Ptr,
    _flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!variant.is_null(), EINVAL);
    assert_return!(!userdata.is_null(), EINVAL);
    userdata.cast::<Ptr>().write(variant);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_id128(
    name: *const c_char,
    variant: Ptr,
    flags: sd_json_dispatch_flags_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!variant.is_null(), EINVAL);
    assert_return!(!userdata.is_null(), EINVAL);
    if has_type(variant, NULL) {
        userdata.cast::<sd_id128_t>().write_bytes(0, 1);
        return 0;
    }
    let name = Text(name);
    if !has_type(variant, STRING) {
        return refuse!(
            variant,
            flags,
            EINVAL,
            "JSON field '{name}' is not a string."
        );
    }
    let r = sd_id128_from_string(sd_json_variant_string(variant), userdata.cast());
    if r < 0 {
        json_log(
            variant,
            flags,
            Cause::Field(Errno::from_raw(-r)),
            format_args!("JSON field '{name}' is not a valid UID."),
        );
        return r;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_dispatch_unsupported(
    name: *const c_char,
    variant: Ptr,
    flags: sd_json_dispatch_flags_t,
    _userdata: *mut c_void,
) -> c_int {
    refuse!(
        variant,
        flags,
        EINVAL,
        "JSON field '{}' is not allowed in this object.",
        Text(name)
    )
}
