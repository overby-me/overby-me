//! JSON as Python writes it: only ASCII, and a space after each colon and comma.

use std::fmt::Write;

use sd_basic::json::{Kind as JsonKind, Map, ParseFlags, Value, parse as parse_json};

use crate::error::{Error, Kind, Result};
use crate::python::repr_float;

/// `json.loads()`
pub fn loads(text: &str) -> Result<Value> {
    // The parser takes a NUL for the end.
    let parsed = if text.contains('\0') {
        None
    } else {
        Some(parse_json(text, ParseFlags::empty()))
    };
    match parsed {
        Some(Ok(value)) => Ok(value),
        Some(Err(e)) => Err(Error::new(
            Kind::Value,
            "json.decoder.JSONDecodeError",
            format!("Expecting value: line {} column {}", e.line, e.column),
        )),
        None => Err(Error::new(
            Kind::Value,
            "json.decoder.JSONDecodeError",
            "Invalid control character",
        )),
    }
}

/// The fields of an object, of which the last one counts if there are several of the same name.
pub fn object(value: &Value) -> Result<Map> {
    let mut map = Map::new();
    if !matches!(value.kind(), JsonKind::Object(_)) {
        return Err(Error::other("TypeError", "a JSON object was expected"));
    }
    for (name, field) in value.fields() {
        map.insert(name.into(), field.clone());
    }
    Ok(map)
}

fn string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        let _ = match c {
            '"' => out.write_str("\\\""),
            '\\' => out.write_str("\\\\"),
            '\n' => out.write_str("\\n"),
            '\r' => out.write_str("\\r"),
            '\t' => out.write_str("\\t"),
            '\x08' => out.write_str("\\b"),
            '\x0c' => out.write_str("\\f"),
            ' '..='~' => out.write_char(c),
            c => c
                .encode_utf16(&mut [0; 2])
                .iter()
                .try_for_each(|u| write!(out, "\\u{u:04x}")),
        };
    }
    out.push('"');
}

/// With an indentation each element has a line of its own.
fn write(out: &mut String, value: &Value, indent: Option<usize>, depth: usize) {
    let line = |out: &mut String, depth: usize| {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * depth));
        }
    };
    let next = |out: &mut String, first: bool| {
        if !first {
            out.push_str(if indent.is_some() { "," } else { ", " });
        }
        line(out, depth + 1);
    };
    match value.kind() {
        JsonKind::Null => out.push_str("null"),
        JsonKind::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonKind::Number(n) if n.is_f64() => out.push_str(&repr_float(n.as_f64())),
        JsonKind::Number(n) => out.push_str(&n.to_string()),
        JsonKind::String(s) => string(out, s),
        JsonKind::Array(a) if a.is_empty() => out.push_str("[]"),
        JsonKind::Object(o) if o.is_empty() => out.push_str("{}"),
        JsonKind::Array(a) => {
            out.push('[');
            for (i, element) in a.iter().enumerate() {
                next(out, i == 0);
                write(out, element, indent, depth + 1);
            }
            line(out, depth);
            out.push(']');
        }
        JsonKind::Object(o) => {
            out.push('{');
            for (i, (name, field)) in o.iter().enumerate() {
                next(out, i == 0);
                string(out, name);
                out.push_str(": ");
                write(out, field, indent, depth + 1);
            }
            line(out, depth);
            out.push('}');
        }
    }
}

/// `json.dumps()`
pub fn dumps(value: &Value, indent: Option<usize>) -> String {
    let mut out = String::new();
    write(&mut out, value, indent, 0);
    out
}
