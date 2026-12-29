//! `sd-varlink-idl.h`
//!
//! Interfaces are structs that programs define as constants, with macros of the header, so their layout is part of it. Those that were
//! parsed look the same, but every pointer in them is from `malloc()`.

#![allow(
    unsafe_op_in_unsafe_fn,
    reason = "every line works with the caller's pointers, for the one reason that the caller vouches for them"
)]

mod format;
mod parse;
mod validate;

pub use format::*;
pub use parse::*;
pub(crate) use validate::*;

use std::ffi::{CStr, c_char};
use std::mem::offset_of;
use std::ptr;

const _: () = assert!(
    size_of::<sd_varlink_field>() == 48
        && offset_of!(sd_varlink_symbol, fields) == 24
        && offset_of!(sd_varlink_interface, symbols) == 16,
    "not upstream's layout"
);

// Types of symbols
pub(crate) const ENUM_TYPE: i64 = 0;
pub(crate) const STRUCT_TYPE: i64 = 1;
pub(crate) const METHOD: i64 = 2;
pub(crate) const ERROR: i64 = 3;
/// Not symbols, but comments about the interface, and about the next symbol.
const INTERFACE_COMMENT: i64 = 4;
const SYMBOL_COMMENT: i64 = 5;
const TYPE_INVALID: i64 = -(libc::EINVAL as i64);

// Flags of symbols
pub(crate) const SUPPORTS_MORE: i64 = 1 << 0;
pub(crate) const REQUIRES_MORE: i64 = 1 << 1;
const SUPPORTS_UPGRADE: i64 = 1 << 2;
pub(crate) const REQUIRES_UPGRADE: i64 = 1 << 3;

// Types of fields
const END: i64 = 0;
const STRUCT: i64 = 1;
const ENUM: i64 = 2;
const NAMED_TYPE: i64 = 3;
const BOOL: i64 = 4;
const INT: i64 = 5;
const FLOAT: i64 = 6;
const STRING: i64 = 7;
const OBJECT: i64 = 8;
const ENUM_VALUE: i64 = 9;
/// Not a field, but a comment about the next one.
const COMMENT: i64 = 10;
const ANY: i64 = 11;

// Directions of fields
const REGULAR: i64 = 0;
const INPUT: i64 = 1;
const OUTPUT: i64 = 2;

// Flags of fields
const IS_ARRAY: i64 = 1 << 0;
const IS_MAP: i64 = 1 << 1;
const NULLABLE: i64 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct sd_varlink_field {
    name: *const c_char,
    field_type: i64,
    field_flags: i64,
    /// Of the parameters of methods
    field_direction: i64,
    /// The definition of the type, if it is not an elemental one
    symbol: *const sd_varlink_symbol,
    named_type: *const c_char,
}

impl sd_varlink_field {
    const fn new(name: *const c_char, field_type: i64, field_direction: i64) -> Self {
        Self {
            name,
            field_type,
            field_flags: 0,
            field_direction,
            symbol: ptr::null(),
            named_type: ptr::null(),
        }
    }
}

#[repr(C)]
pub struct sd_varlink_symbol {
    /// NULL for those that only a field has.
    pub(crate) name: *const c_char,
    pub(crate) symbol_type: i64,
    pub(crate) symbol_flags: i64,
    /// Up to one of the type [`END`]
    fields: [sd_varlink_field; 0],
}

#[repr(C)]
pub struct sd_varlink_interface {
    pub(crate) name: *const c_char,
    interface_flags: i64,
    /// Up to NULL
    symbols: [*const sd_varlink_symbol; 0],
}

/// Not through the fields: those have no size.
unsafe fn field_at(symbol: *const sd_varlink_symbol, i: usize) -> *const sd_varlink_field {
    symbol
        .byte_add(offset_of!(sd_varlink_symbol, fields))
        .cast::<sd_varlink_field>()
        .add(i)
}

unsafe fn symbol_at(
    interface: *const sd_varlink_interface,
    i: usize,
) -> *const *const sd_varlink_symbol {
    interface
        .byte_add(offset_of!(sd_varlink_interface, symbols))
        .cast::<*const sd_varlink_symbol>()
        .add(i)
}

unsafe fn fields_of<'a>(symbol: *const sd_varlink_symbol) -> &'a [sd_varlink_field] {
    let n = (0..)
        .find(|i| (*field_at(symbol, *i)).field_type == END)
        .unwrap_or_default();
    std::slice::from_raw_parts(field_at(symbol, 0), n)
}

pub(crate) unsafe fn symbols_of<'a>(
    interface: *const sd_varlink_interface,
) -> &'a [*const sd_varlink_symbol] {
    let n = (0..)
        .find(|i| symbol_at(interface, *i).read().is_null())
        .unwrap_or_default();
    std::slice::from_raw_parts(symbol_at(interface, 0), n)
}

unsafe fn is_named(name: *const c_char, wanted: &CStr) -> bool {
    !name.is_null() && CStr::from_ptr(name) == wanted
}

unsafe fn find_symbol(
    interface: *const sd_varlink_interface,
    name: *const c_char,
) -> Option<*const sd_varlink_symbol> {
    if name.is_null() || name.read() == 0 {
        return None;
    }
    let name = CStr::from_ptr(name);
    symbols_of(interface)
        .iter()
        .copied()
        .find(|s| is_named((**s).name, name))
}
