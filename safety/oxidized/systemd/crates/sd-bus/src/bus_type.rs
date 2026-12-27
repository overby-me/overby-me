//! The D-Bus type codes (bus-type.c).

pub const SD_BUS_TYPE_BYTE: u8 = b'y';
pub const SD_BUS_TYPE_BOOLEAN: u8 = b'b';
pub const SD_BUS_TYPE_INT16: u8 = b'n';
pub const SD_BUS_TYPE_UINT16: u8 = b'q';
pub const SD_BUS_TYPE_INT32: u8 = b'i';
pub const SD_BUS_TYPE_UINT32: u8 = b'u';
pub const SD_BUS_TYPE_INT64: u8 = b'x';
pub const SD_BUS_TYPE_UINT64: u8 = b't';
pub const SD_BUS_TYPE_DOUBLE: u8 = b'd';
pub const SD_BUS_TYPE_STRING: u8 = b's';
pub const SD_BUS_TYPE_OBJECT_PATH: u8 = b'o';
pub const SD_BUS_TYPE_SIGNATURE: u8 = b'g';
pub const SD_BUS_TYPE_UNIX_FD: u8 = b'h';
pub const SD_BUS_TYPE_ARRAY: u8 = b'a';
pub const SD_BUS_TYPE_VARIANT: u8 = b'v';
/// Not a wire type, only names the container in the API, as does `SD_BUS_TYPE_DICT_ENTRY`.
pub const SD_BUS_TYPE_STRUCT: u8 = b'r';
pub const SD_BUS_TYPE_STRUCT_BEGIN: u8 = b'(';
pub const SD_BUS_TYPE_STRUCT_END: u8 = b')';
pub const SD_BUS_TYPE_DICT_ENTRY: u8 = b'e';
pub const SD_BUS_TYPE_DICT_ENTRY_BEGIN: u8 = b'{';
pub const SD_BUS_TYPE_DICT_ENTRY_END: u8 = b'}';

pub fn bus_type_is_trivial(c: u8) -> bool {
    b"ybnqiuxtd".contains(&c)
}

pub fn bus_type_is_basic(c: u8) -> bool {
    bus_type_is_trivial(c) || b"sogh".contains(&c)
}

pub fn bus_type_is_container(c: u8) -> bool {
    b"avre".contains(&c)
}

pub fn bus_type_is_valid(c: u8) -> bool {
    bus_type_is_basic(c) || bus_type_is_container(c)
}

pub fn bus_type_get_alignment(c: u8) -> Option<usize> {
    Some(match c {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b's' | b'o' | b'a' | b'h' => 4,
        b'x' | b't' | b'd' | b'r' | b'(' | b'e' | b'{' => 8,
        _ => return None,
    })
}

/// The size of a fixed size type.
pub fn bus_type_get_size(c: u8) -> Option<usize> {
    Some(match c {
        b'y' => 1,
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b'h' => 4,
        b'x' | b't' | b'd' => 8,
        _ => return None,
    })
}
