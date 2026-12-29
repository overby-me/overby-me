//! Taking objects apart into Rust structures: `sd_json_dispatch()` and its many field types.
//!
//! A table names the fields of an object, the type each must have, and a function that puts the
//! value into the target. The functions here all have the signature
//! `(name, value, flags, &mut destination)`, and [`dispatch_table!`] picks the destination:
//!
//! ```
//! use sd_varlink::json::{self, DispatchFlags, VariantType};
//!
//! #[derive(Default)]
//! struct Parameters { name: Option<String>, pid: u32, force: bool }
//!
//! static TABLE: &[json::DispatchField<Parameters>] = sd_varlink::dispatch_table! { Parameters;
//!     "name",  VariantType::String,  json::dispatch_string, name,  json::MANDATORY;
//!     "pid",   _,                    json::dispatch_uint32, pid,   json::RELAX;
//!     "force", VariantType::Boolean, json::dispatch_bool,   force, 0;
//!     // Accepted, but not looked at.
//!     "allowInteractiveAuthentication", VariantType::Boolean;
//! };
//!
//! let v = json::parse(r#"{ "name" : "foo", "pid" : 7 }"#, json::ParseFlags::empty()).unwrap();
//! let mut p = Parameters::default();
//! json::dispatch(&v, TABLE, DispatchFlags::empty(), &mut p).unwrap();
//! assert_eq!((p.name.as_deref(), p.pid, p.force), (Some("foo"), 7, false));
//! ```

use super::{Kind, Value, VariantType, has_type, integer, type_to_string, unsigned};
use sd_basic::env_util::env_assignment_is_valid;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_get_boot};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NULL, LOG_WARNING, log_enabled, log_internal};
use sd_basic::parse_util::{parse_mode, safe_atod, safe_atoi64, safe_atou64};
use sd_basic::path_util::{filename_is_valid, path_is_normalized, path_is_valid};
use sd_basic::pidref::{PidRef, pidref_acquire_pidfd_id, pidref_set_pid};
use sd_basic::sd_messages::SD_MESSAGE_INVALID_CONFIGURATION;
use sd_basic::signal_util::signal_from_string;
use sd_basic::string_util::{StringSafeFlags, VersionFlags, string_is_safe, version_is_valid};
use sd_basic::time::DualTimestamp;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::user_util::{ValidUserFlags, uid_is_valid, valid_user_group_name};
use sd_basic::{Errno, Result};

use sd_basic::glyph_util::{Glyph, glyph};
use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

pub use crate::{json_log, json_log_errno, json_log_errno_field};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DispatchFlags: u32 {
        /// Skip what cannot be parsed instead of failing.
        const PERMISSIVE = 1 << 0;
        const MANDATORY = 1 << 1;
        /// Log errors at error level rather than at debug level.
        const LOG = 1 << 2;
        const DEBUG = 1 << 3;
        const WARNING = 1 << 4;
        /// Validate more strictly, with a meaning that depends on the field type.
        const STRICT = 1 << 5;
        /// Validate less strictly, with a meaning that depends on the field type.
        const RELAX = 1 << 6;
        /// Ignore fields the table does not have.
        const ALLOW_EXTENSIONS = 1 << 7;
        /// Allow null in addition to the type of the field.
        const NULLABLE = 1 << 8;
        const REFUSE_NULL = 1 << 9;
    }
}

/// The flags as integers, for tables: these are constants, where `|` of `bitflags` types does
/// not work.
pub const PERMISSIVE: u32 = DispatchFlags::PERMISSIVE.bits();
pub const MANDATORY: u32 = DispatchFlags::MANDATORY.bits();
pub const STRICT: u32 = DispatchFlags::STRICT.bits();
pub const RELAX: u32 = DispatchFlags::RELAX.bits();
pub const NULLABLE: u32 = DispatchFlags::NULLABLE.bits();
pub const REFUSE_NULL: u32 = DispatchFlags::REFUSE_NULL.bits();

pub type DispatchFn<T> = fn(name: &str, v: &Value, flags: DispatchFlags, target: &mut T) -> Result;

pub struct DispatchField<T: ?Sized> {
    pub name: &'static str,
    /// `None` if the function checks the type itself, usually because it accepts several.
    pub field_type: Option<VariantType>,
    /// `None` to only check the type.
    pub callback: Option<DispatchFn<T>>,
    pub flags: DispatchFlags,
}

/// Makes a `&'static [DispatchField<T>]`, one line per field: the name, its type or `_`, the
/// function for it, the member of `T` it sets and the flags. See [`json::dispatch`](dispatch).
#[macro_export]
macro_rules! dispatch_table {
    ($target:ty; $($rest:tt)*) => {
        $crate::dispatch_table!(@fields $target; []; $($rest)*)
    };
    (@fields $t:ty; [$($done:tt)*];) => { &[$($done)*] };
    (@fields $t:ty; [$($done:tt)*]; $name:expr, $type:tt $(:: $variant:ident)*, $f:expr, $($member:ident).+, $flags:expr; $($rest:tt)*) => {
        $crate::dispatch_table!(@fields $t; [$($done)* $crate::json::DispatchField::<$t> {
            name: $name,
            field_type: $crate::dispatch_table!(@type $type $(:: $variant)*),
            callback: Some(|n, v, f, t: &mut $t| $f(n, v, f, &mut t.$($member).+)),
            flags: $crate::json::DispatchFlags::from_bits_truncate($flags),
        },]; $($rest)*)
    };
    (@fields $t:ty; [$($done:tt)*]; $name:expr, $type:tt $(:: $variant:ident)*; $($rest:tt)*) => {
        $crate::dispatch_table!(@fields $t; [$($done)* $crate::json::DispatchField::<$t> {
            name: $name,
            field_type: $crate::dispatch_table!(@type $type $(:: $variant)*),
            callback: None,
            flags: $crate::json::DispatchFlags::empty(),
        },]; $($rest)*)
    };
    (@type _) => { None };
    (@type $($type:tt)+) => { Some($($type)+) };
}

/// Why an object could not be taken apart, and the field that is to blame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchError {
    pub errno: Errno,
    pub bad_field: Option<String>,
}

impl From<DispatchError> for Errno {
    fn from(e: DispatchError) -> Errno {
        e.errno
    }
}

fn json_dispatch_level(flags: DispatchFlags) -> i32 {
    if !flags.contains(DispatchFlags::LOG) || flags.contains(DispatchFlags::DEBUG) {
        LOG_DEBUG
    } else if flags.intersects(DispatchFlags::PERMISSIVE | DispatchFlags::WARNING) {
        LOG_WARNING
    } else {
        LOG_ERR
    }
}

/// Behind the macros. With the errno goes whether the message says what it means.
pub fn json_log_internal(
    v: Option<&Value>,
    flags: DispatchFlags,
    error: Option<(Errno, bool)>,
    code: (&'static str, u32, &'static str),
    message: std::fmt::Arguments<'_>,
) {
    let level = json_dispatch_level(flags);
    if !log_enabled(level) {
        return;
    }
    let mut fields: Vec<(&str, &dyn std::fmt::Display)> =
        vec![("MESSAGE_ID", &SD_MESSAGE_INVALID_CONFIGURATION)];
    let (number, appended) = match error {
        Some((e, appended)) => (Some(e as i32), appended.then_some(e)),
        None => (None, None),
    };
    if let (Some(e), None) = (&number, appended) {
        fields.push(("ERRNO", e));
    }
    let Some(at) = v.map(Value::position).filter(|p| p.line > 0) else {
        return log_internal(level, appended, code, &fields, message);
    };
    if let Some(source) = &at.source {
        fields.push(("CONFIG_FILE", source));
    }
    fields.push(("CONFIG_LINE", &at.line));
    fields.push(("CONFIG_COLUMN", &at.column));
    let message = format_args!("{at}: {message}");
    log_internal(level, appended, code, &fields, message);
}

/// `json_log!(value, flags, "format", args...)`: what is wrong with a value, with the place where it was in front. Without a value
/// (`None`) it is a message like others.
#[macro_export]
macro_rules! json_log {
    ($v:expr, $flags:expr, $($arg:tt)+) => {
        $crate::json::json_log_internal(
            ::core::convert::Into::into($v), $flags, None, (file!(), line!(), module_path!()), format_args!($($arg)+))
    };
}

/// `json_log!(value, flags, error, "format", args...)` with an error that is appended, and returned.
#[macro_export]
macro_rules! json_log_errno {
    ($v:expr, $flags:expr, $error:expr, $($arg:tt)+) => {{
        let error = ::sd_basic::log::ToErrno::to_errno(&$error);
        $crate::json::json_log_internal(
            ::core::convert::Into::into($v), $flags, Some((error, true)), (file!(), line!(), module_path!()),
            format_args!($($arg)+));
        error
    }};
}

/// The same for messages that do not say which error it is. It is only in the field `ERRNO=`.
#[macro_export]
macro_rules! json_log_errno_field {
    ($v:expr, $flags:expr, $error:expr, $($arg:tt)+) => {{
        let error = ::sd_basic::log::ToErrno::to_errno(&$error);
        $crate::json::json_log_internal(
            ::core::convert::Into::into($v), $flags, Some((error, false)), (file!(), line!(), module_path!()),
            format_args!($($arg)+));
        error
    }};
}

/// Logs and returns the errno, for the common case of a value a dispatch function refuses.
macro_rules! refuse {
    ($v:expr, $flags:expr, $errno:ident, $($arg:tt)*) => {{
        json_log!($v, $flags, $($arg)*);
        return Err(Errno::$errno);
    }};
}

/// Calls the function of each field the object has, and returns how many there were.
pub fn dispatch<T: ?Sized>(
    v: &Value,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
    target: &mut T,
) -> std::result::Result<usize, DispatchError> {
    dispatch_full(v, table, None, flags, target)
}

/// [`dispatch`], with a function for the fields that are not in the table.
///
/// Fails with `EINVAL` for a value of the wrong type, `EADDRNOTAVAIL` for an unknown field,
/// `ENOTUNIQ` for one that is there twice, `ENXIO` for a missing one, and whatever the function of a field returned.
pub fn dispatch_full<T: ?Sized>(
    v: &Value,
    table: &[DispatchField<T>],
    bad: Option<DispatchFn<T>>,
    flags: DispatchFlags,
    target: &mut T,
) -> std::result::Result<usize, DispatchError> {
    let fail = |errno, bad_field: Option<&str>| {
        Err(DispatchError {
            errno,
            bad_field: bad_field.map(str::to_owned),
        })
    };

    // One without a place in a text stands for upstream's null pointer.
    let nothing = v.is_null() && v.position().line == 0;
    if !v.is_object() && !nothing {
        json_log!(v, flags, "JSON variant is not an object.");
        if flags.contains(DispatchFlags::PERMISSIVE) {
            return Ok(0);
        }
        return fail(Errno::EINVAL, None);
    }

    let mut found = vec![false; table.len()];
    let mut done = 0;
    for (key, value) in v.fields() {
        let Some(i) = table.iter().position(|p| p.name == key) else {
            if let Some(bad) = bad {
                match bad(key, value, flags, target) {
                    Ok(()) => done += 1,
                    Err(_) if flags.contains(DispatchFlags::PERMISSIVE) => {}
                    Err(e) => return fail(e, Some(key)),
                }
                continue;
            }
            if flags.contains(DispatchFlags::ALLOW_EXTENSIONS) {
                continue;
            }
            json_log!(value, flags, "Unexpected object field '{key}'.");
            if flags.contains(DispatchFlags::PERMISSIVE) {
                continue;
            }
            return fail(Errno::EADDRNOTAVAIL, Some(key));
        };
        let p = &table[i];
        let merged_flags = flags | p.flags;
        let permissive = merged_flags.contains(DispatchFlags::PERMISSIVE);

        if let Some(t) = p.field_type
            && !has_type(value, t)
            && !(merged_flags.contains(DispatchFlags::NULLABLE) && value.is_null())
        {
            json_log!(
                value,
                merged_flags,
                "Object field '{key}' has wrong type {}, expected {}.",
                type_to_string(value),
                t.as_str()
            );
            if permissive {
                continue;
            }
            return fail(Errno::EINVAL, Some(key));
        }

        if merged_flags.contains(DispatchFlags::REFUSE_NULL) && value.is_null() {
            json_log!(value, merged_flags, "Object field '{key}' may not be null.");
            if permissive {
                continue;
            }
            return fail(Errno::EINVAL, Some(key));
        }

        if std::mem::replace(&mut found[i], true) {
            json_log!(value, merged_flags, "Duplicate object field '{key}'.");
            if permissive {
                continue;
            }
            return fail(Errno::ENOTUNIQ, Some(key));
        }

        if let Some(callback) = p.callback
            && let Err(e) = callback(key, value, merged_flags, target)
        {
            if permissive {
                continue;
            }
            return fail(e, Some(key));
        }
        done += 1;
    }

    for (p, _) in table.iter().zip(found).filter(|(_, found)| !found) {
        if p.flags.contains(DispatchFlags::MANDATORY) {
            let merged_flags = flags | p.flags;
            json_log!(v, merged_flags, "Missing object field '{}'.", p.name);
            if merged_flags.contains(DispatchFlags::PERMISSIVE) {
                continue;
            }
            return fail(Errno::ENXIO, Some(p.name));
        }
    }
    Ok(done)
}

/// Null is false.
pub fn dispatch_bool(name: &str, v: &Value, flags: DispatchFlags, b: &mut bool) -> Result {
    match v.kind() {
        Kind::Null => *b = false,
        Kind::Bool(x) => *b = *x,
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not a boolean."),
    }
    Ok(())
}

/// Null is `None`, which upstream has as a negative integer.
pub fn dispatch_tristate(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    b: &mut Option<bool>,
) -> Result {
    match v.kind() {
        Kind::Null => *b = None,
        Kind::Bool(x) => *b = Some(*x),
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not a boolean."),
    }
    Ok(())
}

/// For the functions that have no value for null: null is `None`, anything else is for `f`.
///
/// ```
/// use sd_varlink::json::{self, DispatchFlags, Value};
/// let mut uid = None;
/// json::dispatch_optional(json::dispatch_uint32)("uid", &Value::from(7), DispatchFlags::empty(), &mut uid).unwrap();
/// assert_eq!(uid, Some(7));
/// ```
pub fn dispatch_optional<T: Default>(
    f: fn(&str, &Value, DispatchFlags, &mut T) -> Result,
) -> impl Fn(&str, &Value, DispatchFlags, &mut Option<T>) -> Result {
    move |name, v, flags, target| {
        *target = if v.is_null() {
            None
        } else {
            let mut t = T::default();
            f(name, v, flags, &mut t)?;
            Some(t)
        };
        Ok(())
    }
}

/// Null is -1. Accepts strings too, for JSON implementations without 64 bit integers.
pub fn dispatch_int64(name: &str, v: &Value, flags: DispatchFlags, i: &mut i64) -> Result {
    if v.is_null() {
        *i = -1;
    } else if let Some(x) = v.as_str().and_then(|s| safe_atoi64(s).ok()) {
        *i = x;
    } else if let Some(x) = integer(v) {
        *i = x;
    } else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an integer, nor one formatted as decimal string."
        );
    }
    Ok(())
}

/// Null is `u64::MAX`. Accepts strings too, for JSON implementations without 64 bit integers.
pub fn dispatch_uint64(name: &str, v: &Value, flags: DispatchFlags, u: &mut u64) -> Result {
    if v.is_null() {
        *u = u64::MAX;
    } else if let Some(x) = v.as_str().and_then(|s| safe_atou64(s).ok()) {
        *u = x;
    } else if let Some(x) = unsigned(v) {
        *u = x;
    } else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an unsigned integer, nor one formatted as decimal string."
        );
    }
    Ok(())
}

macro_rules! narrow {
    ($($(#[$meta:meta])* $name:ident: $type:ty, $wide:ident: $wide_type:ty, $null:expr;)*) => {$(
        $(#[$meta])*
        pub fn $name(name: &str, v: &Value, flags: DispatchFlags, target: &mut $type) -> Result {
            if v.is_null() {
                *target = $null;
                return Ok(());
            }
            let mut wide: $wide_type = 0;
            $wide(name, v, flags, &mut wide)?;
            match <$type>::try_from(wide) {
                Ok(x) => *target = x,
                Err(_) => refuse!(v, flags, ERANGE, "JSON field '{name}' out of bounds."),
            }
            Ok(())
        }
    )*};
}

narrow! {
    /// Null is `u32::MAX`.
    dispatch_uint32: u32, dispatch_uint64: u64, u32::MAX;
    /// Null is `u16::MAX`.
    dispatch_uint16: u16, dispatch_uint64: u64, u16::MAX;
    /// Null is `u8::MAX`.
    dispatch_uint8: u8, dispatch_uint64: u64, u8::MAX;
    /// Null is -1.
    dispatch_int32: i32, dispatch_int64: i64, -1;
    /// Null is -1.
    dispatch_int16: i16, dispatch_int64: i64, -1;
    /// Null is -1.
    dispatch_int8: i8, dispatch_int64: i64, -1;
}

/// Null is NaN. Accepts strings too, which is how infinities are written.
pub fn dispatch_double(name: &str, v: &Value, flags: DispatchFlags, d: &mut f64) -> Result {
    if v.is_null() {
        *d = f64::NAN;
    } else if let Some(x) = v.as_str().and_then(|s| safe_atod(s).ok()) {
        *d = x;
    } else if let Some(x) = super::as_real(v) {
        *d = x;
    } else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a floating point value, nor one formatted as string."
        );
    }
    Ok(())
}

fn is_safe(s: &str) -> bool {
    string_is_safe(
        s,
        StringSafeFlags::ALLOW_EMPTY | StringSafeFlags::ALLOW_GLOBS,
    )
}

fn string<'a>(name: &str, v: &'a Value, flags: DispatchFlags) -> Result<&'a str> {
    match v.kind() {
        Kind::String(s) => Ok(s),
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not a string."),
    }
}

/// Dispatches a string only if `valid` agrees, `what` being how the log message calls it.
pub fn dispatch_validated(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
    what: &str,
    valid: impl FnOnce(&str) -> bool,
) -> Result {
    if v.is_null() {
        *s = None;
        return Ok(());
    }
    let x = string(name, v, flags)?;
    if !valid(x) {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not {what}.");
    }
    *s = Some(x.to_owned());
    Ok(())
}

/// Null is `None`. `STRICT` refuses quotes, backslashes and control characters.
pub fn dispatch_string(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    if v.is_null() {
        *s = None;
        return Ok(());
    }
    let x = string(name, v, flags)?;
    if flags.contains(DispatchFlags::STRICT) && !is_safe(x) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' contains unsafe characters, refusing."
        );
    }
    *s = Some(x.to_owned());
    Ok(())
}

/// Null is the empty list, and a single string a list of one. `STRICT` is as for strings.
pub fn dispatch_strv(name: &str, v: &Value, flags: DispatchFlags, l: &mut Vec<String>) -> Result {
    let elements = match v.kind() {
        Kind::Null => &[],
        Kind::String(_) => std::slice::from_ref(v),
        Kind::Array(a) => a.as_slice(),
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not an array."),
    };
    let mut n = Vec::with_capacity(elements.len());
    for e in elements {
        let Some(s) = e.as_str() else {
            refuse!(e, flags, EINVAL, "JSON array element is not a string.");
        };
        if flags.contains(DispatchFlags::STRICT) && !is_safe(s) {
            refuse!(
                e,
                flags,
                EINVAL,
                "JSON field '{name}' contains unsafe characters, refusing."
            );
        }
        n.push(s.to_owned());
    }
    *l = n;
    Ok(())
}

pub fn dispatch_variant(
    _name: &str,
    v: &Value,
    _flags: DispatchFlags,
    target: &mut Value,
) -> Result {
    *target = v.clone();
    Ok(())
}

/// For fields that exist, but not in this object.
pub fn dispatch_unsupported<T>(name: &str, v: &Value, flags: DispatchFlags, _: &mut T) -> Result {
    refuse!(
        v,
        flags,
        EINVAL,
        "JSON field '{name}' is not allowed in this object."
    );
}

/// An object as the value of a field, taken apart by a table of its own.
pub fn dispatch_nested<T>(
    v: &Value,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
    target: &mut T,
) -> Result {
    dispatch(v, table, flags, target)?;
    Ok(())
}

/// Null is an invalid UID (`u32::MAX`).
pub fn dispatch_uid_gid(name: &str, v: &Value, flags: DispatchFlags, uid: &mut u32) -> Result {
    let mut k = 0;
    dispatch_uint32(name, v, flags, &mut k)?;
    if !v.is_null() && !uid_is_valid(k) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid UID/GID."
        );
    }
    *uid = k;
    Ok(())
}

/// Accepts the plain and the UUID notation.
pub fn dispatch_id128(name: &str, v: &Value, flags: DispatchFlags, id: &mut Id128) -> Result {
    if v.is_null() {
        *id = Id128::NULL;
        return Ok(());
    }
    let s = string(name, v, flags)?;
    *id = sd_id128_from_string(s).map_err(|e| {
        json_log_errno_field!(v, flags, e, "JSON field '{name}' is not a valid UID.")
    })?;
    Ok(())
}

/// A signal by name, with or without the "SIG", or by number. Null is -1.
pub fn dispatch_signal(name: &str, v: &Value, flags: DispatchFlags, signo: &mut i32) -> Result {
    if v.is_null() {
        *signo = -1;
        return Ok(());
    }
    let k = if let Kind::String(s) = v.kind() {
        signal_from_string(s).ok()
    } else {
        let mut k = 0;
        dispatch_int32(name, v, flags, &mut k)?;
        (1..=libc::SIGRTMAX()).contains(&k).then_some(k)
    };
    match k {
        Some(k) => *signo = k,
        None => refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid signal."
        ),
    }
    Ok(())
}

/// Dispatches an enum by its name. Varlink spells `-` as `_`, so that is tried as well. Null is
/// `None`.
///
/// Meant to be wrapped: `|n, v, f, t| dispatch_enum(n, v, f, t, Mode::from_string)`.
pub fn dispatch_enum<E>(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<E>,
    from_string: impl Fn(&str) -> Option<E>,
) -> Result {
    if v.is_null() {
        *target = None;
        return Ok(());
    }
    let s = string(name, v, flags)?;
    let e = from_string(s).or_else(|| from_string(&super::json_dashify(s)));
    if e.is_none() {
        refuse!(
            v,
            flags,
            EINVAL,
            "Value of JSON field '{name}' not recognized: {s}"
        );
    }
    *target = e;
    Ok(())
}

fn dispatch_bytes(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Vec<u8>,
    what: &str,
    decode: fn(&str) -> Result<Vec<u8>>,
) -> Result {
    if v.is_null() {
        target.clear();
        return Ok(());
    }
    let s = string(name, v, flags)?;
    *target = decode(s).map_err(|e| {
        json_log_errno_field!(v, flags, e, "JSON field '{name}' is not valid {what} data.")
    })?;
    Ok(())
}

pub fn dispatch_unbase64(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Vec<u8>,
) -> Result {
    dispatch_bytes(name, v, flags, target, "Base64", |s| unbase64mem(s))
}

pub fn dispatch_unhex(name: &str, v: &Value, flags: DispatchFlags, target: &mut Vec<u8>) -> Result {
    dispatch_bytes(name, v, flags, target, "hex", |s| unhexmem(s))
}

/// The bytes of an array, whose elements `what` describes.
fn byte_array(name: &str, v: &Value, flags: DispatchFlags, what: &str) -> Result<Vec<u8>> {
    let Some(elements) = v.as_array() else {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not an array.");
    };
    let mut bytes = Vec::with_capacity(elements.len());
    for (k, e) in elements.iter().enumerate() {
        if unsigned(e).is_none() && !(what == "an integer" && integer(e).is_some()) {
            refuse!(
                v,
                flags,
                EINVAL,
                "Element {k} of JSON field '{name}' is not {what}."
            );
        }
        let Some(b) = unsigned(e).and_then(|b| u8::try_from(b).ok()) else {
            let ellipsis = glyph(Glyph::Ellipsis);
            refuse!(
                v,
                flags,
                EINVAL,
                "Element {k} of JSON field '{name}' is out of range 0{ellipsis}255."
            );
        };
        bytes.push(b);
    }
    Ok(bytes)
}

/// An array of integers up to 255.
pub fn dispatch_byte_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Vec<u8>,
) -> Result {
    *target = if v.is_null() {
        Vec::new()
    } else {
        byte_array(name, v, flags, "an unsigned integer")?
    };
    Ok(())
}

fn address<T: FromStr + From<[u8; N]>, const N: usize>(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    what: &str,
) -> Result<T> {
    if let Some(s) = v.as_str() {
        return s.parse().map_err(|_e| {
            json_log_errno_field!(
                v,
                flags,
                Errno::EINVAL,
                "JSON field '{name}' is not a valid {what} address string: {s}"
            )
        });
    }
    match <[u8; N]>::try_from(byte_array(name, v, flags, "an unsigned integer")?) {
        Ok(bytes) => Ok(bytes.into()),
        Err(_) => refuse!(
            v,
            flags,
            EINVAL,
            "Expected JSON field '{name}' to be an array of {N} bytes."
        ),
    }
}

/// Accepts "192.168.1.1" and an array of bytes. Null is 0.0.0.0.
pub fn dispatch_in_addr(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Ipv4Addr,
) -> Result {
    *target = if v.is_null() {
        Ipv4Addr::UNSPECIFIED
    } else {
        address(name, v, flags, "IPv4")?
    };
    Ok(())
}

/// Accepts "fe80::1" and an array of bytes. Null is "::".
pub fn dispatch_in6_addr(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Ipv6Addr,
) -> Result {
    *target = if v.is_null() {
        Ipv6Addr::UNSPECIFIED
    } else {
        address(name, v, flags, "IPv6")?
    };
    Ok(())
}

/// An address of either family, as a string or an array of 4 or 16 bytes. Null is `None`.
pub fn dispatch_in_addr_data(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<IpAddr>,
) -> Result {
    if v.is_null() {
        *target = None;
        return Ok(());
    }
    if let Some(s) = v.as_str() {
        let what = "a valid IPv4 or IPv6 address string";
        *target = Some(s.parse().map_err(|_e| {
            json_log_errno_field!(
                v,
                flags,
                Errno::EINVAL,
                "JSON field '{name}' is not {what}: {s}"
            )
        })?);
        return Ok(());
    }
    if v.as_array().is_some_and(|a| !matches!(a.len(), 4 | 16)) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is array of unexpected size."
        );
    }
    let bytes = byte_array(name, v, flags, "an integer")?;
    let v4 = <[u8; 4]>::try_from(&bytes[..]).ok().map(IpAddr::from);
    *target = v4.or_else(|| <[u8; 16]>::try_from(bytes).ok().map(IpAddr::from));
    Ok(())
}

/// Null is `AF_UNSPEC`, which only `RELAX` allows.
pub fn dispatch_address_family(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    family: &mut i32,
) -> Result {
    if super::is_negative(v) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' for an address family cannot be negative."
        );
    }
    let mut k = libc::AF_UNSPEC;
    if !v.is_null() {
        dispatch_int32(name, v, flags, &mut k)?;
    }
    if !matches!(k, libc::AF_INET | libc::AF_INET6)
        && !(flags.contains(DispatchFlags::RELAX) && k == libc::AF_UNSPEC)
    {
        refuse!(
            v,
            flags,
            ERANGE,
            "JSON field '{name}' out of range for an address family."
        );
    }
    *family = k;
    Ok(())
}

/// The inverse of [`super::dual_timestamp`].
pub fn dispatch_dual_timestamp(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    ts: &mut DualTimestamp,
) -> Result {
    static TABLE: &[DispatchField<DualTimestamp>] = crate::dispatch_table! { DualTimestamp;
        "realtime",  _, dispatch_uint64, realtime,  0;
        "monotonic", _, dispatch_uint64, monotonic, 0;
    };
    if v.is_null() {
        *ts = DualTimestamp::NULL;
        return Ok(());
    }
    if !v.is_object() {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not an object.");
    }
    dispatch_nested(v, TABLE, flags, ts)
}

/// An absolute path. `STRICT` wants it normalized, i.e. without ".." and duplicate slashes.
pub fn dispatch_path(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    path: &mut Option<String>,
) -> Result {
    let strict = flags.contains(DispatchFlags::STRICT);
    dispatch_validated(name, v, flags, path, "a normalized file system path", |p| {
        if strict {
            path_is_normalized(p)
        } else {
            path_is_valid(p)
        }
    })?;
    if path.as_ref().is_some_and(|p| !p.starts_with('/')) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an absolute file system path."
        );
    }
    Ok(())
}

/// An array of absolute paths, each as for [`dispatch_path`].
pub fn dispatch_strv_path(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    l: &mut Vec<String>,
) -> Result {
    let elements = match v.kind() {
        Kind::Null => &[],
        Kind::Array(a) => a.as_slice(),
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not an array."),
    };
    let mut n = Vec::with_capacity(elements.len());
    for e in elements {
        let mut path = None;
        dispatch_path(name, e, flags, &mut path)?;
        n.extend(path);
    }
    *l = n;
    Ok(())
}

pub fn dispatch_filename(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    filename: &mut Option<String>,
) -> Result {
    dispatch_validated(
        name,
        v,
        flags,
        filename,
        "a valid file name",
        filename_is_valid,
    )
}

/// `RELAX` allows names that are only bad ideas.
pub fn dispatch_user_group_name(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    user: &mut Option<String>,
) -> Result {
    let allow = if flags.contains(DispatchFlags::RELAX) {
        ValidUserFlags::RELAX
    } else {
        ValidUserFlags::empty()
    };
    dispatch_validated(name, v, flags, user, "a valid user/group name", |s| {
        valid_user_group_name(s, allow)
    })
}

/// Neither instances nor templates with `STRICT`, both with `RELAX`, and only instances without
/// either.
pub fn dispatch_unit_name(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    unit: &mut Option<String>,
) -> Result {
    let allow = if flags.contains(DispatchFlags::STRICT) {
        UnitNameFlags::PLAIN
    } else if flags.contains(DispatchFlags::RELAX) {
        UnitNameFlags::ANY
    } else {
        UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE
    };
    dispatch_validated(name, v, flags, unit, "a valid unit name", |s| {
        unit_name_is_valid(s, allow)
    })
}

/// `STRICT` refuses underscores and pluses.
pub fn dispatch_version(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    version: &mut Option<String>,
) -> Result {
    let allow = if flags.contains(DispatchFlags::STRICT) {
        VersionFlags::empty()
    } else {
        VersionFlags::ALLOW_UNDERSCORE | VersionFlags::ALLOW_PLUS
    };
    dispatch_validated(name, v, flags, version, "a valid version string", |s| {
        version_is_valid(s, allow)
    })
}

/// Null is 0, which only `RELAX` allows as a number.
pub fn dispatch_ifindex(name: &str, v: &Value, flags: DispatchFlags, ifindex: &mut i32) -> Result {
    if v.is_null() {
        *ifindex = 0;
        return Ok(());
    }
    let mut t = 0;
    dispatch_int32(name, v, flags, &mut t)?;
    if t < i32::from(!flags.contains(DispatchFlags::RELAX)) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is out of bounds for an interface index."
        );
    }
    *ifindex = t;
    Ok(())
}

/// Null is `LOG_INFO`. `RELAX` turns it and all negative levels into [`LOG_NULL`], `STRICT`
/// refuses it.
pub fn dispatch_log_level(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    log_level: &mut i32,
) -> Result {
    let relax = flags.contains(DispatchFlags::RELAX);
    if v.is_null() {
        if flags.contains(DispatchFlags::STRICT) {
            refuse!(v, flags, EINVAL, "JSON field '{name}' may not be null.");
        }
        *log_level = if relax { LOG_NULL } else { libc::LOG_INFO };
        return Ok(());
    }
    let mut t = 0;
    dispatch_int32(name, v, flags, &mut t)?;
    if relax && t < 0 {
        t = LOG_NULL;
    } else if !(libc::LOG_EMERG..=libc::LOG_DEBUG).contains(&t) {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid log level."
        );
    }
    *log_level = t;
    Ok(())
}

/// The inverse of [`super::devnum`]. Null is 0.
pub fn dispatch_devnum(name: &str, v: &Value, flags: DispatchFlags, devnum: &mut u64) -> Result {
    if v.is_null() {
        *devnum = 0;
        return Ok(());
    }
    #[derive(Default)]
    struct Data {
        major: u32,
        minor: u32,
    }
    static TABLE: &[DispatchField<Data>] = crate::dispatch_table! { Data;
        "major", _, dispatch_uint32, major, MANDATORY;
        "minor", _, dispatch_uint32, minor, MANDATORY;
    };
    let mut data = Data::default();
    dispatch_nested(v, TABLE, flags, &mut data)?;
    if data.major >= 1 << 12 || data.minor >= 1 << 20 {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid device number."
        );
    }
    *devnum = libc::makedev(data.major, data.minor);
    Ok(())
}

/// Environment variable assignments, of which the last one for a name wins.
pub fn dispatch_strv_environment(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    l: &mut Vec<String>,
) -> Result {
    const ENVIRONMENT_ASSIGNMENTS_MAX: usize = 1024;

    let elements = match v.kind() {
        Kind::Null => &[],
        Kind::Array(a) => a.as_slice(),
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not an array."),
    };
    if elements.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        refuse!(
            v,
            flags,
            E2BIG,
            "Too many environment variable assignments."
        );
    }
    let mut n: Vec<String> = Vec::with_capacity(elements.len());
    for e in elements {
        let Some(e) = e.as_str() else {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' is not an array of strings."
            );
        };
        if !env_assignment_is_valid(e) {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' contains invalid environment variable assignment."
            );
        }
        let prefix = &e[..=e.find('=').unwrap_or_default()];
        match n.iter_mut().find(|old| old.starts_with(prefix)) {
            Some(old) => *old = e.to_owned(),
            None => n.push(e.to_owned()),
        }
    }
    *l = n;
    Ok(())
}

/// An access mode, octal if it is a string. Null is `u32::MAX`. `STRICT` allows no set-user-ID,
/// set-group-ID and sticky bits.
pub fn dispatch_access_mode(name: &str, v: &Value, flags: DispatchFlags, mode: &mut u32) -> Result {
    let limit = if flags.contains(DispatchFlags::STRICT) {
        0o777
    } else {
        0o7777
    };
    let m = match v.kind() {
        Kind::Null => {
            *mode = u32::MAX;
            return Ok(());
        }
        Kind::String(s) => match parse_mode(s) {
            Ok(m) => u64::from(m),
            Err(e) => {
                let e = json_log_errno_field!(
                    v,
                    flags,
                    e,
                    "JSON field '{name}' is not a valid access mode string."
                );
                return Err(e);
            }
        },
        _ => match unsigned(v) {
            Some(u) => u,
            None => refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' is neither a number nor a string."
            ),
        },
    };
    if m > limit {
        refuse!(
            v,
            flags,
            ERANGE,
            "JSON field '{name}' outside of valid range 0{}0{limit:o}.",
            glyph(Glyph::Ellipsis)
        );
    }
    *mode = m as u32;
    Ok(())
}

/// Null is 0, which is not valid as a number.
pub fn dispatch_job_id(name: &str, v: &Value, flags: DispatchFlags, id: &mut u32) -> Result {
    if v.is_null() {
        *id = 0;
        return Ok(());
    }
    let mut k = 0;
    dispatch_uint32(name, v, flags, &mut k)?;
    if k == 0 {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a valid job ID."
        );
    }
    *id = k;
    Ok(())
}

/// A process as a PID or an object with `pid`, `pidfdId` and `bootId`. Null is unset.
///
/// `STRICT` fails with `ESRCH` unless the process exists and the rest matches it. Otherwise what
/// does not match is only logged, and a process of another boot is marked as remote.
/// `RELAX` allows zero for all fields, and makes the reference automatic: the PID is to be
/// derived, typically from the peer of the connection. The two can be combined.
pub fn dispatch_pidref(name: &str, v: &Value, flags: DispatchFlags, p: &mut PidRef) -> Result {
    #[derive(Default)]
    struct Data {
        pid: u64,
        fd_id: u64,
        boot_id: Id128,
    }
    static TABLE: &[DispatchField<Data>] = crate::dispatch_table! { Data;
        "pid",     _,                   dispatch_uint64, pid,     MANDATORY;
        "pidfdId", _,                   dispatch_uint64, fd_id,   0;
        "bootId",  VariantType::String, dispatch_id128,  boot_id, 0;
    };

    if v.is_null() {
        *p = PidRef::NULL;
        return Ok(());
    }

    let mut data = Data::default();
    if let Some(i) = integer(v) {
        // A negative number becomes one that is out of range below.
        data.pid = i as u64;
    } else if let Kind::String(s) = v.kind() {
        data.pid = safe_atou64(s).map_err(|e| {
            json_log_errno_field!(v, flags, e, "JSON field '{name}' is not a numeric PID.")
        })?;
    } else if v.is_object() {
        dispatch_nested(v, TABLE, flags, &mut data)?;
    } else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is neither a numeric PID nor a PID object."
        );
    }

    if flags.contains(DispatchFlags::RELAX)
        && data.pid == 0
        && data.fd_id == 0
        && data.boot_id.is_null()
    {
        *p = PidRef::AUTOMATIC;
        return Ok(());
    }
    let Some(pid) = libc::pid_t::try_from(data.pid).ok().filter(|p| *p > 0) else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' does not contain a valid PID."
        );
    };

    let strict = flags.contains(DispatchFlags::STRICT);
    // What is fatal with STRICT is worth no more than a debug message without.
    let quiet = if strict {
        flags
    } else {
        flags | DispatchFlags::DEBUG
    };

    if !data.boot_id.is_null() {
        match sd_id128_get_boot() {
            Err(e) => {
                let what = "Unable to get local boot ID to validate JSON field";
                json_log_errno!(v, quiet, e, "{what} '{name}'");
                if strict {
                    return Err(e);
                }
            }
            Ok(boot_id) if boot_id == data.boot_id => {}
            Ok(_) => {
                let tail = if strict { "" } else { ", proceeding" };
                json_log!(
                    v,
                    quiet,
                    "JSON field '{name}' refers to non-local PID{tail}."
                );
                if strict {
                    return Err(Errno::ESRCH);
                }
                *p = PidRef {
                    pid,
                    fd: None,
                    remote: true,
                    fd_id: Cell::new(data.fd_id),
                };
                return Ok(());
            }
        }
    }

    let np = match pidref_set_pid(pid) {
        Ok(np) => np,
        Err(e) => {
            json_log_errno!(
                v,
                quiet,
                e,
                "Unable to get fd for PID in JSON field '{name}'"
            );
            if strict {
                return Err(e);
            }
            PidRef::from_pid(pid)
        }
    };
    if data.fd_id > 0 {
        if np.fd.is_some() {
            if let Err(e) = pidref_acquire_pidfd_id(&np)
                && !errno_is_not_supported(e)
            {
                let what = "Unable to get pidfd ID to validate JSON field";
                return Err(json_log_errno!(v, flags, e, "{what} '{name}'"));
            }
            if np.fd_id.get() != data.fd_id {
                json_log!(
                    v,
                    quiet,
                    "JSON field '{name}' references PID with non-matching inode number."
                );
                if strict {
                    return Err(Errno::ESRCH);
                }
            }
        } else {
            json_log!(
                v,
                flags | DispatchFlags::DEBUG,
                "Not validating PID inode number on JSON field '{name}', because operating without pidfd."
            );
            np.fd_id.set(data.fd_id);
        }
    }
    *p = np;
    Ok(())
}
