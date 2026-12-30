//! JSON in the way that LUKS2 has it: numbers of 64 bits are strings, and objects have numbers for names. What is not known stays as it is, and
//! so does the order.
//!
//! The headers of others were written with json-c. Where that and `serde_json` are not of one mind (tests/compare/damage.rs looks):
//!
//! - A name that is in an object twice: both take the last value, and put it where the first one was.
//! - Numbers beyond 64 bits: json-c makes the largest or smallest one of them that it has, and writes that. Here they stay as they are, as do
//!   fractions, by the feature `arbitrary_precision`. What we ask for has to fit, or the header is refused. Only `1e9` becomes `1e+9`.
//! - Bytes that are not UTF-8, in a token for example: json-c does not mind. They get characters here that nobody uses, see [`from_bytes()`].
//! - Comments, single quotes, commas at the end, `NaN`: json-c reads these, but does not write them. They are refused.

use std::borrow::Cow;
use std::fmt;

use serde_json::{Map, Value};

pub type Object = Map<String, Value>;

/// What is wrong with a header, for the log
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    what: String,
    /// libcryptsetup would take it, so it is not damage that may be repaired.
    pub unsupported: bool,
}

pub type Checked<T> = Result<T, Fault>;

impl Fault {
    pub fn unsupported(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            unsupported: true,
        }
    }

    /// With the name of what it is in
    pub fn within(self, place: &str) -> Self {
        Self {
            what: format!("{place}: {}", self.what),
            ..self
        }
    }
}

impl<T: Into<String>> From<T> for Fault {
    fn from(what: T) -> Self {
        Self {
            what: what.into(),
            unsupported: false,
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}

/// json-c refuses what is nested deeper, and we would write what it could not read.
const DEPTH_MAX: usize = 32;

fn depth(v: &Value) -> usize {
    let deepest = match v {
        Value::Array(a) => a.iter().map(depth).max(),
        Value::Object(o) => o.values().map(depth).max(),
        _ => None,
    };
    deepest.map_or(0, |d| d + 1)
}

/// Stands for the byte 0. These are the last characters of Unicode's second area for private use, and only the bytes from 128 on need one.
const BYTES: u32 = 0x0010_FF00;

fn is_byte(c: char) -> bool {
    u32::from(c) >= BYTES + 0x80
}

/// Text with a character for each byte that is not UTF-8
pub fn from_bytes(b: &[u8]) -> Checked<Cow<'_, str>> {
    let s = match str::from_utf8(b) {
        Ok(s) => Cow::Borrowed(s),
        Err(_e) => {
            let mut s = String::with_capacity(b.len() + 16);
            for chunk in b.utf8_chunks() {
                if chunk.valid().contains(is_byte) {
                    return Err(Fault::unsupported("it has characters for private use"));
                }
                s.push_str(chunk.valid());
                let invalid = chunk.invalid().iter();
                s.extend(invalid.filter_map(|b| char::from_u32(BYTES + u32::from(*b))));
            }
            return Ok(Cow::Owned(s));
        }
    };
    if s.contains(is_byte) {
        return Err(Fault::unsupported("it has characters for private use"));
    }
    Ok(s)
}

/// As it was before [`from_bytes()`]
pub fn to_bytes(s: &str) -> Vec<u8> {
    let mut b = Vec::with_capacity(s.len());
    for c in s.chars() {
        if is_byte(c) {
            b.push((u32::from(c) - BYTES) as u8);
        } else {
            b.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    b
}

/// The same characters, written as `\udbff\udf80` to `\udbff\udfff`: they would become bytes as well.
fn has_escaped_bytes(b: &[u8]) -> bool {
    let mut rest = b;
    while let Some(at) = rest.iter().position(|c| *c == b'\\') {
        rest = &rest[at..];
        if let Some((high, low)) = rest.get(..12).map(|e| e.split_at(6))
            && high.eq_ignore_ascii_case(b"\\udbff")
            && low.starts_with(b"\\u")
            && low[2..].to_ascii_lowercase()[..] >= b"df80"[..]
        {
            return true;
        }
        // What is behind it may be a backslash, too.
        rest = rest.get(2..).unwrap_or_default();
    }
    false
}

/// A value at the beginning of a buffer, and where it ends, with white space behind it.
pub fn parse_prefix(b: &[u8]) -> Checked<(Value, usize)> {
    let text = from_bytes(b)?;
    let mut stream = serde_json::Deserializer::from_str(&text).into_iter::<Value>();
    let value = match stream.next() {
        None => return Err("there is nothing".into()),
        Some(Err(e)) => return Err(e.to_string().into()),
        Some(Ok(v)) => v,
    };
    if depth(&value) >= DEPTH_MAX {
        return Err("it is nested too deeply".into());
    }
    let end = match &text {
        Cow::Borrowed(_) => stream.byte_offset(),
        Cow::Owned(s) => to_bytes(&s[..stream.byte_offset()]).len(),
    };
    if has_escaped_bytes(&b[..end]) {
        return Err(Fault::unsupported("it has characters for private use"));
    }
    let space = b[end..].iter().take_while(|b| b" \t\n\r".contains(b));
    Ok((value, end + space.count()))
}

/// The number that is the name of an object. With leading zeros two names would be the same.
pub fn id(name: &str) -> Option<u32> {
    let n = decimal(name).and_then(|n| u32::try_from(n).ok())?;
    (n.to_string() == name).then_some(n)
}

/// A number of 64 bits, only with digits
pub fn decimal(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

pub fn object<'a>(o: &'a Object, name: &str) -> Checked<&'a Object> {
    let found = o.get(name).and_then(Value::as_object);
    found.ok_or_else(|| format!("the object \"{name}\" is missing").into())
}

pub fn array<'a>(o: &'a Object, name: &str) -> Checked<&'a Vec<Value>> {
    let found = o.get(name).and_then(Value::as_array);
    found.ok_or_else(|| format!("the array \"{name}\" is missing").into())
}

/// One that is not empty
pub fn string<'a>(o: &'a Object, name: &str) -> Checked<&'a str> {
    let found = o
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    found.ok_or_else(|| format!("the string \"{name}\" is missing").into())
}

pub fn integer(o: &Object, name: &str) -> Checked<i64> {
    let found = o.get(name).filter(|v| v.is_i64() || v.is_u64());
    let found = found.ok_or_else(|| format!("the number \"{name}\" is missing"))?;
    Ok(found.as_i64().unwrap_or(i64::MAX))
}

pub fn integer_u32(o: &Object, name: &str) -> Checked<u32> {
    u32::try_from(integer(o, name)?).map_err(|_e| format!("\"{name}\" is out of range").into())
}

pub fn string_u64(o: &Object, name: &str) -> Checked<u64> {
    decimal(string(o, name)?).ok_or_else(|| format!("\"{name}\" is no number").into())
}

/// An array of strings, and `None` if there is none.
pub fn strings<'a>(o: &'a Object, name: &str) -> Checked<Option<Vec<&'a str>>> {
    if !o.contains_key(name) {
        return Ok(None);
    }
    let strings = array(o, name)?.iter().map(Value::as_str).collect();
    let strings: Option<Vec<_>> = strings;
    let strings = strings.ok_or_else(|| format!("\"{name}\" has more than strings in it"))?;
    Ok(Some(strings))
}

/// Whether the number is in an array of names.
pub fn has(list: Option<&Value>, id: u32) -> bool {
    let list = list.and_then(Value::as_array);
    list.is_some_and(|l| l.iter().any(|v| v.as_str() == Some(&id.to_string())))
}

/// Puts a number into an array of names, or takes it out.
pub fn set(list: Option<&mut Value>, id: u32, there: bool) -> Option<()> {
    let present = has(list.as_deref(), id);
    let list = list?.as_array_mut()?;
    let name = id.to_string();
    if there && !present {
        list.push(Value::String(name));
    } else if !there {
        list.retain(|v| v.as_str() != Some(&name));
    }
    Some(())
}

#[cfg(test)]
#[path = "tests/json.rs"]
mod tests;
