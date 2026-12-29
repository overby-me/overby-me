//! JSON as `sd-json` has it: upstream's parser, formatter, type conversions, normalization and builder. The dispatcher is in
//! `sd_varlink::json`.
//!
//! Two things differ from upstream. A lookup only knows the first of two fields with the same name, the others are in
//! [`Value::fields`]. And a value carries no "sensitive" mark: whoever logs or dumps a value names the fields to censor, see
//! [`dump_censored`].

mod build;
mod format;
mod parse;
mod value;

/// Makes a [`Value`] of something that looks like JSON.
#[doc(inline)]
pub use crate::__json as json;

pub use build::{
    Builder, base32hex, base64, byte_array, devnum, dual_timestamp, hex, id128, is_blank,
    json_dashify, json_underscorify, json_variant_new_pidref, octescape, ratelimit, real, strv,
    uuid,
};
pub use format::{
    FormatFlags, dump, dump_censored, dump_stdout, format, format_censored, parse_json_argument,
};
pub use parse::{ParseError, ParseFlags, parse, parse_continue, parse_file, parse_with_source};
pub use value::{Kind, Map, Number, Position, ToValue, Value, ValueIndex};

use crate::utf8::utf8_is_valid;
use std::cmp::Ordering;

use crate::{Errno, Result};
/// Refuses text that upstream's strings never have but Rust's may: `EINVAL` for NUL bytes, and
/// `EUCLEAN` for code points that are no characters, such as U+FFFE.
pub fn check_string(s: &str) -> Result {
    if s.as_bytes().contains(&0) {
        return Err(Errno::EINVAL);
    }
    if !s.is_ascii() && !utf8_is_valid(s) {
        return Err(Errno::EUCLEAN);
    }
    Ok(())
}

/// [`check_string`] for all strings and keys in a value. Whatever the parser returns passes.
/// Values from elsewhere are checked when they are sent or formatted: that is where upstream's
/// error for making them comes up here.
pub fn check_strings(v: &Value) -> Result {
    match v.kind() {
        Kind::String(s) => check_string(s),
        Kind::Array(a) => a.iter().try_for_each(check_strings),
        Kind::Object(m) => m.iter().try_for_each(|(k, v)| {
            check_string(k)?;
            check_strings(v)
        }),
        _ => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VariantType {
    String,
    Integer,
    Unsigned,
    Real,
    /// Never the type of a value, but matches all three kinds of numbers.
    Number,
    Boolean,
    Array,
    Object,
    Null,
}

impl VariantType {
    pub fn as_str(self) -> &'static str {
        match self {
            VariantType::String => "string",
            VariantType::Integer => "integer",
            VariantType::Unsigned => "unsigned",
            VariantType::Real => "real",
            VariantType::Number => "number",
            VariantType::Boolean => "boolean",
            VariantType::Array => "array",
            VariantType::Object => "object",
            VariantType::Null => "null",
        }
    }
}

/// An integer that is not negative is `Unsigned`, whatever it was made from.
pub fn variant_type(v: &Value) -> VariantType {
    match v.kind() {
        Kind::Null => VariantType::Null,
        Kind::Bool(_) => VariantType::Boolean,
        Kind::Number(n) if n.is_u64() => VariantType::Unsigned,
        Kind::Number(n) if n.is_i64() => VariantType::Integer,
        Kind::Number(_) => VariantType::Real,
        Kind::String(_) => VariantType::String,
        Kind::Array(_) => VariantType::Array,
        Kind::Object(_) => VariantType::Object,
    }
}

pub fn type_to_string(v: &Value) -> &'static str {
    variant_type(v).as_str()
}

/// The value as a signed integer, if that loses nothing. Real numbers without a fraction qualify.
#[expect(
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "converts there and back to see whether something is lost"
)]
pub fn integer(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    let d = real_only(v)?;
    // 2^63 itself does not fit and would saturate to a different number.
    let i = d as i64;
    (i as f64 == d && d < i64::MAX as f64).then_some(i)
}

/// The value as an unsigned integer, if that loses nothing.
#[expect(
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "converts there and back to see whether something is lost"
)]
pub fn unsigned(v: &Value) -> Option<u64> {
    let n = v.as_number()?;
    if let Some(u) = n.as_u64() {
        return Some(u);
    }
    let d = real_only(v)?;
    let u = d as u64;
    (u as f64 == d && d < u64::MAX as f64).then_some(u)
}

/// The value as a floating point number, if that loses nothing.
#[expect(
    clippy::cast_precision_loss,
    reason = "converts there and back to see whether something is lost"
)]
pub fn as_real(v: &Value) -> Option<f64> {
    let n = v.as_number()?;
    if let Some(u) = n.as_u64() {
        return (u as f64 as u64 == u).then_some(u as f64);
    }
    if let Some(i) = n.as_i64() {
        return (i as f64 as i64 == i).then_some(i as f64);
    }
    Some(n.as_f64())
}

fn real_only(v: &Value) -> Option<f64> {
    match v.kind() {
        Kind::Number(n) if n.is_f64() => Some(n.as_f64()),
        _ => None,
    }
}

pub fn is_integer(v: &Value) -> bool {
    integer(v).is_some()
}

pub fn is_unsigned(v: &Value) -> bool {
    unsigned(v).is_some()
}

pub fn is_real(v: &Value) -> bool {
    as_real(v).is_some()
}

pub fn is_negative(v: &Value) -> bool {
    match v.kind() {
        Kind::Number(n) => {
            n.as_i64().is_some_and(|i| i < 0) || real_only(v).is_some_and(|d| d < 0.0)
        }
        _ => false,
    }
}

/// Whether the value has a type, or can be converted to it without loss.
pub fn has_type(v: &Value, t: VariantType) -> bool {
    match t {
        VariantType::Integer => is_integer(v),
        VariantType::Unsigned => is_unsigned(v),
        VariantType::Real => is_real(v),
        VariantType::Number => v.is_number(),
        _ => variant_type(v) == t,
    }
}

/// Like `==`, except that numbers are compared by value, so that 7 equals 7.0.
#[expect(
    clippy::float_cmp,
    reason = "exactly the same number is meant, like fp_equal() in C"
)]
pub fn equal(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::Number(_), Kind::Number(_)) => {
            if let (Some(a), Some(b)) = (integer(a), integer(b)) {
                a == b
            } else if let (Some(a), Some(b)) = (unsigned(a), unsigned(b)) {
                a == b
            } else if let (Some(a), Some(b)) = (as_real(a), as_real(b)) {
                a == b
            } else {
                false
            }
        }
        (Kind::Array(a), Kind::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Kind::Object(a), Kind::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| equal(v, w)))
        }
        _ => a == b,
    }
}

/// A total order, for sorting output. Objects are compared by the first key that makes a
/// difference.
pub fn json_variant_compare(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    let (a, b) = match (a, b) {
        (None, None) => return Ordering::Equal,
        (None, Some(_)) => return Ordering::Less,
        (Some(_), None) => return Ordering::Greater,
        (Some(a), Some(b)) => (a, b),
    };
    if equal(a, b) {
        return Ordering::Equal;
    }
    match (a.kind(), b.kind()) {
        (Kind::Null, _) => return Ordering::Less,
        (_, Kind::Null) => return Ordering::Greater,
        (Kind::String(a), Kind::String(b)) => return a.as_bytes().cmp(b.as_bytes()),
        (Kind::Bool(a), Kind::Bool(b)) => return a.cmp(b),
        (Kind::Array(a), Kind::Array(b)) => {
            return a
                .iter()
                .zip(b)
                .map(|(a, b)| json_variant_compare(Some(a), Some(b)))
                .find(|o| o.is_ne())
                .unwrap_or_else(|| a.len().cmp(&b.len()));
        }
        (Kind::Object(a), Kind::Object(b)) => {
            let mut lowest: Option<(&String, Ordering)> = None;
            let mut consider = |k, o: Ordering| {
                if o.is_ne() && lowest.is_none_or(|(l, _)| k < l) {
                    lowest = Some((k, o));
                }
            };
            for (k, v) in a {
                consider(k, json_variant_compare(Some(v), b.get(k)));
            }
            for (k, v) in b {
                consider(k, json_variant_compare(Some(v), a.get(k)).reverse());
            }
            return lowest.map_or(Ordering::Equal, |(_, o)| o);
        }
        _ => {}
    }

    if let (Some(a), Some(b)) = (integer(a), integer(b)) {
        return a.cmp(&b);
    }
    if let (Some(a), Some(b)) = (unsigned(a), unsigned(b)) {
        return a.cmp(&b);
    }
    if a.is_number() && b.is_number() && is_negative(a) != is_negative(b) {
        return is_negative(b).cmp(&is_negative(a));
    }
    if let (Some(a), Some(b)) = (as_real(a), as_real(b)) {
        return a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    }
    variant_type(a).cmp(&variant_type(b))
}

pub fn is_sorted(v: &Value) -> bool {
    match v.kind() {
        Kind::Object(m) => m.keys().is_sorted(),
        _ => true,
    }
}

/// Whether all objects in the value are sorted, and it has no numbers that are not integers:
/// those cannot be compared reliably, so nothing that contains one is ever normalized.
pub fn is_normalized(v: &Value) -> bool {
    match v.kind() {
        Kind::Number(_) => is_integer(v) || is_unsigned(v),
        Kind::Array(a) => a.iter().all(is_normalized),
        Kind::Object(m) => is_sorted(v) && m.values().all(is_normalized),
        _ => true,
    }
}

/// Sorts the keys of an object, but not of the objects in it.
pub fn sort(v: &mut Value) -> Result {
    if is_sorted(v) {
        return Ok(());
    }
    let m = v.as_object_mut().ok_or(Errno::EMEDIUMTYPE)?;
    m.sort_keys();
    v.forget_position();
    Ok(())
}

/// Sorts all objects anywhere in the value, which gives it a canonical form to sign or compare.
/// `ENOTUNIQ` if there is none, see [`is_normalized`].
pub fn normalize(v: &mut Value) -> Result {
    fn sort_all(v: &mut Value) {
        v.forget_position();
        match v.kind_mut() {
            Kind::Array(a) => a.iter_mut().for_each(sort_all),
            Kind::Object(m) => {
                m.sort_keys();
                m.values_mut().for_each(sort_all);
            }
            _ => {}
        }
    }
    if is_normalized(v) {
        return Ok(());
    }
    if !v.is_object() && !v.is_array() {
        return Err(Errno::EMEDIUMTYPE);
    }
    sort_all(v);
    if !is_normalized(v) {
        return Err(Errno::ENOTUNIQ);
    }
    Ok(())
}

/// Sets a field, making an object of a null value. The field moves to the end of the object, whether it was
/// there before or not: signed records and their text form depend on this order.
pub fn set_field(v: &mut Value, field: &str, value: Value) -> Result {
    if v.is_null() {
        *v = Map::new().into();
    }
    v.forget_position();
    let m = v.as_object_mut().ok_or(Errno::EINVAL)?;
    m.shift_remove(field);
    m.insert(field.to_owned(), value);
    Ok(())
}

/// Drops fields from an object and returns how many there were.
pub fn filter(v: &mut Value, to_remove: &[&str]) -> Result<usize> {
    if v.is_null() {
        return Ok(0);
    }
    let m = v.as_object_mut().ok_or(Errno::EINVAL)?;
    let before = m.len();
    m.retain(|k, _| !to_remove.contains(&k.as_str()));
    let removed = before - m.len();
    if removed > 0 {
        v.forget_position();
    }
    Ok(removed)
}

/// Adds the fields of `other` to the end of `v`, in place of fields of the same name.
pub fn merge_object(v: &mut Value, other: &Value) -> Result {
    if v.is_null() {
        *v = Map::new().into();
    }
    let m = v.as_object_mut().ok_or(Errno::EINVAL)?;
    match other.kind() {
        Kind::Null => {}
        Kind::Object(o) => {
            m.retain(|k, _| !o.contains_key(k));
            m.extend(o.iter().map(|(k, v)| (k.clone(), v.clone())));
            v.forget_position();
        }
        _ => return Err(Errno::EINVAL),
    }
    Ok(())
}

/// Appends to an array, making one of a null value.
pub fn append_array(v: &mut Value, element: Value) -> Result {
    if v.is_null() {
        *v = Kind::Array(Vec::new()).into();
    }
    v.as_array_mut().ok_or(Errno::EINVAL)?.push(element);
    v.forget_position();
    Ok(())
}

/// Like [`append_array`], unless the array has the element already.
pub fn append_array_nodup(v: &mut Value, element: Value) -> Result {
    if v.as_array()
        .is_some_and(|a| a.iter().any(|e| equal(e, &element)))
    {
        return Ok(());
    }
    append_array(v, element)
}

/// An array of strings, or a single string in place of an array of one.
pub fn variant_strv(v: &Value) -> Result<Vec<String>> {
    match v.kind() {
        Kind::Null => Ok(Vec::new()),
        Kind::String(s) => Ok(vec![s.clone()]),
        Kind::Array(a) => a
            .iter()
            .map(|e| e.as_str().map(str::to_owned).ok_or(Errno::EINVAL))
            .collect(),
        _ => Err(Errno::EINVAL),
    }
}
