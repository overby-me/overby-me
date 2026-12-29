//! `bus-signature.c` and `bus-type.c`, for signatures that end with a NUL byte.

use std::ffi::{c_char, c_int};

pub(super) use ::sd_bus::bus_type::{
    SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_BOOLEAN, SD_BUS_TYPE_BYTE, SD_BUS_TYPE_DICT_ENTRY,
    SD_BUS_TYPE_DICT_ENTRY_BEGIN, SD_BUS_TYPE_DICT_ENTRY_END, SD_BUS_TYPE_DOUBLE,
    SD_BUS_TYPE_INT16, SD_BUS_TYPE_INT32, SD_BUS_TYPE_INT64, SD_BUS_TYPE_OBJECT_PATH,
    SD_BUS_TYPE_SIGNATURE, SD_BUS_TYPE_STRING, SD_BUS_TYPE_STRUCT, SD_BUS_TYPE_STRUCT_BEGIN,
    SD_BUS_TYPE_STRUCT_END, SD_BUS_TYPE_UINT16, SD_BUS_TYPE_UINT32, SD_BUS_TYPE_UINT64,
    SD_BUS_TYPE_UNIX_FD, SD_BUS_TYPE_VARIANT, bus_type_is_basic, bus_type_is_container,
    bus_type_is_trivial, bus_type_is_valid,
};
use ::sd_bus::{bus_signature, bus_type};

use super::util::{EINVAL, cs, opt_cs};

/// 0 if this is no type.
pub(super) fn alignment_of(type_: u8) -> usize {
    bus_type::bus_type_get_alignment(type_).unwrap_or(0)
}

/// 0 if the type has no fixed size.
pub(super) fn size_of_type(type_: u8) -> usize {
    bus_type::bus_type_get_size(type_).unwrap_or(0)
}

/// Whatever is not ASCII is no type, so nothing is lost if it counts as empty text that is invalid.
fn ascii(s: &[u8]) -> Option<&str> {
    str::from_utf8(s).ok()
}

pub(super) unsafe fn signature_element_length(s: *const c_char, l: &mut usize) -> c_int {
    let s = cs(s);
    // The rest may be anything, only what comes first counts.
    let end = s.iter().position(|c| !c.is_ascii()).unwrap_or(s.len());
    match ascii(&s[..end]).map(bus_signature::signature_element_length) {
        Some(Ok(n)) => {
            *l = n;
            0
        }
        _ => -EINVAL,
    }
}

pub(super) unsafe fn signature_is_single(s: *const c_char, allow_dict_entry: bool) -> bool {
    opt_cs(s)
        .and_then(ascii)
        .is_some_and(|s| bus_signature::signature_is_single(s, allow_dict_entry))
}

pub(super) unsafe fn signature_is_pair(s: *const c_char) -> bool {
    opt_cs(s)
        .and_then(ascii)
        .is_some_and(bus_signature::signature_is_pair)
}

pub(super) unsafe fn signature_is_valid(s: *const c_char, allow_dict_entry: bool) -> bool {
    opt_cs(s)
        .and_then(ascii)
        .is_some_and(|s| bus_signature::signature_is_valid(s, allow_dict_entry))
}
