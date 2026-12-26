//! Tables for numbers the kernel or libc defines, which may have gaps and unknown values;
//! upstream's `DEFINE_STRING_TABLE_LOOKUP_WITH_FALLBACK()`. For enums see [`crate::string_table`].

use crate::parse_util::safe_atou;
use crate::{Errno, Result};

pub type Table = [(i32, &'static str)];

pub fn table_to_string(table: &Table, i: i32) -> Option<&'static str> {
    table.iter().find(|e| e.0 == i).map(|e| e.1)
}

pub fn table_from_string(table: &Table, s: &str) -> Option<i32> {
    table.iter().find(|e| e.1 == s).map(|e| e.0)
}

/// The number itself if it has no name; `ERANGE` beyond `max`.
pub fn table_to_string_fallback(table: &Table, i: i32, max: i32) -> Result<String> {
    if i < 0 || i > max {
        return Err(Errno::ERANGE);
    }
    Ok(table_to_string(table, i).map_or_else(|| i.to_string(), Into::into))
}

/// Also accepts numbers up to `max`, all else is `EINVAL`.
pub fn table_from_string_fallback(table: &Table, s: &str, max: i32) -> Result<i32> {
    if let Some(i) = table_from_string(table, s) {
        return Ok(i);
    }
    safe_atou(s)
        .ok()
        .and_then(|u| i32::try_from(u).ok())
        .filter(|i| *i <= max)
        .ok_or(Errno::EINVAL)
}
