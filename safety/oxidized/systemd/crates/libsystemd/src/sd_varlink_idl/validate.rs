//! Whether parameters are as an interface says.

use std::ffi::{CStr, c_char, c_int};

use super::{
    ANY, BOOL, COMMENT, ENUM, ENUM_TYPE, ENUM_VALUE, ERROR, FLOAT, INPUT, INT, IS_ARRAY, IS_MAP,
    METHOD, NAMED_TYPE, NULLABLE, OBJECT, REGULAR, REQUIRES_MORE, REQUIRES_UPGRADE, STRING, STRUCT,
    STRUCT_TYPE, fields_of, is_named, sd_varlink_field, sd_varlink_symbol,
};
use crate::sd_json::{self, CResult, MAGIC_EMPTY_OBJECT, Ptr, has_type, not_reached};
use crate::sd_json::{
    sd_json_variant_by_index, sd_json_variant_by_key, sd_json_variant_elements,
    sd_json_variant_string,
};

const EMEDIUMTYPE: c_int = -libc::EMEDIUMTYPE;

/// The error, and the field it is about, if there is one to tell.
pub(crate) struct Invalid {
    pub(crate) error: c_int,
    pub(crate) field: *const c_char,
}

impl From<c_int> for Invalid {
    fn from(error: c_int) -> Self {
        Self {
            error,
            field: std::ptr::null(),
        }
    }
}

unsafe fn validate_element(field: &sd_varlink_field, v: Ptr) -> CResult {
    if has_type(v, sd_json::NULL) {
        return Err(EMEDIUMTYPE);
    }
    let valid = match field.field_type {
        STRUCT | ENUM | NAMED_TYPE => {
            return validate_symbol(field.symbol, v, REGULAR).map_err(|e| e.error);
        }
        BOOL => has_type(v, sd_json::BOOLEAN),
        // Integers of more than 53 bits often are strings.
        INT => {
            has_type(v, sd_json::INTEGER)
                || has_type(v, sd_json::UNSIGNED)
                || has_type(v, sd_json::STRING)
        }
        FLOAT => has_type(v, sd_json::NUMBER),
        STRING => has_type(v, sd_json::STRING),
        OBJECT => has_type(v, sd_json::OBJECT),
        ANY | COMMENT => true,
        _ => not_reached(),
    };
    if valid { Ok(()) } else { Err(EMEDIUMTYPE) }
}

unsafe fn validate_field(field: &sd_varlink_field, v: Ptr) -> CResult {
    if v.is_null() || has_type(v, sd_json::NULL) {
        return if field.field_flags & NULLABLE != 0 {
            Ok(())
        } else {
            Err(-libc::ENOANO)
        };
    }
    // The first element, and how far it is to the next
    let (container, first, step) = if field.field_flags & IS_ARRAY != 0 {
        (sd_json::ARRAY, 0, 1)
    } else if field.field_flags & IS_MAP != 0 {
        (sd_json::OBJECT, 1, 2)
    } else {
        return validate_element(field, v);
    };
    if !has_type(v, container) {
        return Err(EMEDIUMTYPE);
    }
    (first..sd_json_variant_elements(v))
        .step_by(step)
        .try_for_each(|i| validate_element(field, sd_json_variant_by_index(v, i)))
}

unsafe fn validate_enum(symbol: *const sd_varlink_symbol, v: Ptr) -> Result<(), Invalid> {
    if !has_type(v, sd_json::STRING) {
        return Err(Invalid {
            error: EMEDIUMTYPE,
            field: (*symbol).name,
        });
    }
    let s = sd_json_variant_string(v);
    let is_known = fields_of(symbol)
        .iter()
        .filter(|f| f.field_type != COMMENT)
        .any(|f| {
            if f.field_type != ENUM_VALUE {
                not_reached();
            }
            is_named(f.name, CStr::from_ptr(s))
        });
    if is_known {
        Ok(())
    } else {
        Err(Invalid {
            error: EMEDIUMTYPE,
            field: s,
        })
    }
}

unsafe fn validate_symbol(
    symbol: *const sd_varlink_symbol,
    v: Ptr,
    direction: i64,
) -> Result<(), Invalid> {
    if symbol.is_null() {
        not_reached();
    }
    let v = if v.is_null() { MAGIC_EMPTY_OBJECT } else { v };
    match (*symbol).symbol_type {
        ENUM_TYPE => return validate_enum(symbol, v),
        STRUCT_TYPE | METHOD | ERROR => {}
        _ => not_reached(),
    }
    if !has_type(v, sd_json::OBJECT) {
        return Err(Invalid {
            error: EMEDIUMTYPE,
            field: (*symbol).name,
        });
    }
    let fields = fields_of(symbol);
    for field in fields {
        if field.field_type != COMMENT && field.field_direction == direction {
            validate_field(field, sd_json_variant_by_key(v, field.name)).map_err(|error| {
                Invalid {
                    error,
                    field: field.name,
                }
            })?;
        }
    }
    for i in (0..sd_json_variant_elements(v)).step_by(2) {
        let key = sd_json_variant_string(sd_json_variant_by_index(v, i));
        let is_known = key.read() != 0
            && fields
                .iter()
                .any(|f| f.field_type != COMMENT && is_named(f.name, CStr::from_ptr(key)));
        if !is_known {
            return Err(Invalid {
                error: -libc::EBUSY,
                field: key,
            });
        }
    }
    Ok(())
}

/// `EBADE` if the method needs to be called with a flag that is not there.
pub(crate) unsafe fn validate_method_call(
    method: *const sd_varlink_symbol,
    v: Ptr,
    more: bool,
    upgrade: bool,
) -> Result<(), Invalid> {
    if (*method).symbol_type != METHOD {
        return Err(Invalid::from(-libc::EBADMSG));
    }
    let flags = (*method).symbol_flags;
    if (flags & REQUIRES_MORE != 0 && !more) || (flags & REQUIRES_UPGRADE != 0 && !upgrade) {
        return Err(Invalid::from(-libc::EBADE));
    }
    validate_symbol(method, v, INPUT)
}
