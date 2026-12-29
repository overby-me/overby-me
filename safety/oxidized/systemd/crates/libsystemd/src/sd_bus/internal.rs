//! `bus-internal.c`

use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr;

use ::sd_bus::bus_internal as names;
use sd_basic::hexdecoct::hexchar;
use sd_basic::log_debug;

use super::convenience::sd_bus_reply_method_errno;
use super::error::{bus_error_message, sd_bus_error_is_set};
use super::message::bus_message_cookie;
use super::types::*;
use super::util::*;

/// What is not UTF-8 is no valid name of anything.
unsafe fn valid(p: *const c_char, is_valid: impl Fn(&str) -> bool) -> bool {
    opt_cs(p)
        .and_then(|p| str::from_utf8(p).ok())
        .is_some_and(is_valid)
}

pub(super) unsafe fn object_path_is_valid(p: *const c_char) -> bool {
    valid(p, names::object_path_is_valid)
}

pub(super) unsafe fn interface_name_is_valid(p: *const c_char) -> bool {
    valid(p, names::interface_name_is_valid)
}

pub(super) unsafe fn service_name_is_valid(p: *const c_char) -> bool {
    valid(p, names::service_name_is_valid)
}

pub(super) unsafe fn member_name_is_valid(p: *const c_char) -> bool {
    valid(p, names::member_name_is_valid)
}

macro_rules! public_checks {
    ($($public:ident $private:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $public(p: *const c_char) -> c_int {
            assert_return!(!p.is_null(), -EINVAL);
            $private(p).into()
        }
    )*};
}

public_checks! {
    sd_bus_interface_name_is_valid interface_name_is_valid;
    sd_bus_service_name_is_valid service_name_is_valid;
    sd_bus_member_name_is_valid member_name_is_valid;
    sd_bus_object_path_is_valid object_path_is_valid;
}

/// What follows the prefix `b` in the path `a`, without the slash, or NULL.
pub(super) unsafe fn object_path_startswith(a: *const c_char, b: *const c_char) -> *const c_char {
    if !object_path_is_valid(a) || !object_path_is_valid(b) {
        return ptr::null();
    }
    if is(b, c"/") {
        return a.add(1);
    }
    let p = startswith(a, b);
    if p.is_null() || *p == 0 {
        p
    } else if *p == b'/' as c_char {
        p.add(1)
    } else {
        ptr::null()
    }
}

/// `OBJECT_PATH_FOREACH_PREFIX()`: the parents of a path, the nearest first and `/` last.
pub(super) unsafe fn object_path_prefixes(path: *const c_char) -> impl Iterator<Item = Box<CStr>> {
    names::object_path_prefixes(text(path))
        .filter_map(cstring)
        .map(CString::into_boxed_c_str)
        .collect::<Vec<_>>()
        .into_iter()
}

/// Either is a prefix of the other that ends with the separator, or they are equal.
unsafe fn complex_pattern_check(c: u8, a: *const c_char, b: *const c_char) -> bool {
    let (Some(a), Some(b)) = (opt_cs(a), opt_cs(b)) else {
        return a.is_null() && b.is_null();
    };
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    a == b || long.starts_with(short) && short.last() == Some(&c)
}

pub(super) unsafe fn path_complex_pattern(pattern: *const c_char, value: *const c_char) -> bool {
    complex_pattern_check(b'/', pattern, value)
}

/// `a` is a prefix of `b` that ends where a label ends.
unsafe fn simple_pattern_check(c: u8, a: *const c_char, b: *const c_char) -> bool {
    let (Some(a), Some(b)) = (opt_cs(a), opt_cs(b)) else {
        return a.is_null() && b.is_null();
    };
    a == b || b.starts_with(a) && (b[a.len()] == c || a.last() == Some(&c))
}

pub(super) unsafe fn namespace_simple_pattern(
    pattern: *const c_char,
    value: *const c_char,
) -> bool {
    simple_pattern_check(b'.', pattern, value)
}

pub(super) unsafe fn path_simple_pattern(pattern: *const c_char, value: *const c_char) -> bool {
    simple_pattern_check(b'/', pattern, value)
}

pub(super) fn bus_message_type_from_string(s: &[u8]) -> Option<u8> {
    Some(match s {
        b"signal" => SD_BUS_MESSAGE_SIGNAL,
        b"method_call" => SD_BUS_MESSAGE_METHOD_CALL,
        b"error" => SD_BUS_MESSAGE_METHOD_ERROR,
        b"method_return" => SD_BUS_MESSAGE_METHOD_RETURN,
        _ => return None,
    })
}

pub(super) const fn bus_message_type_to_string(u: u8) -> Option<&'static CStr> {
    Some(match u {
        SD_BUS_MESSAGE_SIGNAL => c"signal",
        SD_BUS_MESSAGE_METHOD_CALL => c"method_call",
        SD_BUS_MESSAGE_METHOD_ERROR => c"error",
        SD_BUS_MESSAGE_METHOD_RETURN => c"method_return",
        _ => return None,
    })
}

pub(super) fn message_type_str(u: u8) -> &'static str {
    bus_message_type_to_string(u)
        .and_then(|s| s.to_str().ok())
        .unwrap_or("(null)")
}

pub(super) fn bus_address_escape(v: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(v.len());
    for b in v {
        if b.is_ascii_alphanumeric() || b"_-/.".contains(b) {
            r.push(*b);
        } else {
            r.extend([b'%', hexchar(b >> 4), hexchar(b & 0xF)]);
        }
    }
    r
}

/// The part of a message about a message that all have in common.
pub(super) unsafe fn describe(m: *mut sd_bus_message) -> String {
    format!(
        "type={} sender={} destination={} path={} interface={} member={}",
        message_type_str((*(*m).header).type_),
        Na((*m).sender),
        Na((*m).destination),
        Na((*m).path),
        Na((*m).interface),
        Na((*m).member),
    )
}

pub(super) unsafe fn describe_rest(m: *mut sd_bus_message) -> String {
    format!(
        "cookie={} reply_cookie={} signature={} error-name={} error-message={}",
        bus_message_cookie(m),
        (*m).reply_cookie,
        Na((*m).root_container.signature),
        Na((*m).error.name),
        Na((*m).error.message),
    )
}

pub(super) unsafe fn bus_maybe_reply_error(
    m: *mut sd_bus_message,
    r: c_int,
    e: *const sd_bus_error,
) -> c_int {
    if sd_bus_error_is_set(e) == 0 && r >= 0 {
        return r;
    }
    if (*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_CALL {
        sd_bus_reply_method_errno(m, r, e);
    }
    if debug_logging() {
        log_debug!(
            "Failed to process message {} {}: {}",
            describe(m),
            describe_rest(m),
            bus_error_message(e, r)
        );
    }
    1
}
