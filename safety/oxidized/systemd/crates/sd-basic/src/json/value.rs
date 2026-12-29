use std::borrow::Cow;
use std::fmt;
use std::ops::{Index, IndexMut};
use std::sync::Arc;

use super::format::{FormatFlags, format_unchecked};
use super::{ParseError, ParseFlags, parse};

/// The fields of an object, in their order.
pub type Map<K = String, V = Value> = indexmap::IndexMap<K, V>;

/// Where a value stands in the text it was parsed from. Has no part in comparisons.
#[derive(Clone, Debug, Default)]
pub struct Position {
    /// What the text is, usually a path.
    pub source: Option<Arc<str>>,
    /// Counts from one, zero if there was no text.
    pub line: u32,
    pub column: u32,
}

/// As it is in front of messages. Empty if it is not known.
impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 || self.column == 0 {
            return Ok(());
        }
        let source = self.source.as_deref().unwrap_or("(string)");
        write!(f, "{source}:{}:{}", self.line, self.column)
    }
}

/// A JSON value.
#[derive(Clone, Default)]
pub struct Value {
    kind: Kind,
    position: Position,
    /// Fields of an object that have the name of an earlier one, which a map has no room for.
    repeated: Option<Box<[Repeated]>>,
}

#[derive(Clone)]
pub(super) struct Repeated {
    /// How many fields of the map come before it.
    pub before: usize,
    pub name: String,
    pub value: Value,
}

/// What a [`Value`] is.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(Map),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum N {
    Unsigned(u64),
    /// Always below zero
    Negative(i64),
    /// Always finite
    Real(f64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Number(N);

impl Number {
    /// `None` if it is not finite.
    pub fn from_f64(d: f64) -> Option<Self> {
        d.is_finite().then_some(Self(N::Real(d)))
    }

    pub fn is_u64(&self) -> bool {
        matches!(self.0, N::Unsigned(_))
    }

    pub fn is_i64(&self) -> bool {
        self.as_i64().is_some()
    }

    pub fn is_f64(&self) -> bool {
        matches!(self.0, N::Real(_))
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self.0 {
            N::Unsigned(u) => Some(u),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self.0 {
            N::Unsigned(u) => i64::try_from(u).ok(),
            N::Negative(i) => Some(i),
            N::Real(_) => None,
        }
    }

    #[expect(clippy::cast_precision_loss, reason = "the closest one is meant")]
    pub fn as_f64(&self) -> f64 {
        match self.0 {
            N::Unsigned(u) => u as f64,
            N::Negative(i) => i as f64,
            N::Real(d) => d,
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            N::Unsigned(u) => u.fmt(f),
            N::Negative(i) => i.fmt(f),
            N::Real(d) => d.fmt(f),
        }
    }
}

impl From<u64> for Number {
    fn from(u: u64) -> Self {
        Self(N::Unsigned(u))
    }
}

impl From<i64> for Number {
    fn from(i: i64) -> Self {
        Self(u64::try_from(i).map_or(N::Negative(i), N::Unsigned))
    }
}

impl Value {
    pub const NULL: Self = Self {
        kind: Kind::Null,
        position: Position {
            source: None,
            line: 0,
            column: 0,
        },
        repeated: None,
    };

    pub fn kind(&self) -> &Kind {
        &self.kind
    }

    pub fn kind_mut(&mut self) -> &mut Kind {
        &mut self.kind
    }

    pub fn into_kind(self) -> Kind {
        self.kind
    }

    pub fn position(&self) -> &Position {
        &self.position
    }

    pub(super) fn at(mut self, position: Position) -> Self {
        self.position = position;
        self
    }

    pub(super) fn with_repeated(mut self, repeated: Vec<Repeated>) -> Self {
        if !repeated.is_empty() {
            self.repeated = Some(repeated.into());
        }
        self
    }

    /// Whether an object has two fields with the same name.
    pub fn has_repeated_fields(&self) -> bool {
        self.repeated.is_some()
    }

    /// The fields of an object as they were in the text: unlike the map this has all of those with the same name.
    pub fn fields(&self) -> impl Iterator<Item = (&str, &Value)> {
        let mut map = self
            .as_object()
            .into_iter()
            .flatten()
            .enumerate()
            .peekable();
        let mut repeated = self.repeated.iter().flatten().peekable();
        std::iter::from_fn(move || {
            let next = map.peek().map_or(usize::MAX, |(i, _)| *i);
            match repeated.next_if(|r| r.before <= next) {
                Some(r) => Some((r.name.as_str(), &r.value)),
                None => map.next().map(|(_, (name, value))| (name.as_str(), value)),
            }
        })
    }

    /// For a value that has become a different one than the text had.
    pub fn forget_position(&mut self) {
        self.position = Position::default();
        self.repeated = None;
    }

    pub fn is_null(&self) -> bool {
        matches!(self.kind, Kind::Null)
    }

    pub fn is_boolean(&self) -> bool {
        matches!(self.kind, Kind::Bool(_))
    }

    pub fn is_number(&self) -> bool {
        matches!(self.kind, Kind::Number(_))
    }

    pub fn is_string(&self) -> bool {
        matches!(self.kind, Kind::String(_))
    }

    pub fn is_array(&self) -> bool {
        matches!(self.kind, Kind::Array(_))
    }

    pub fn is_object(&self) -> bool {
        matches!(self.kind, Kind::Object(_))
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.kind {
            Kind::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<&Number> {
        match &self.kind {
            Kind::Number(n) => Some(n),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_number()?.as_u64()
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.as_number()?.as_i64()
    }

    pub fn as_f64(&self) -> Option<f64> {
        self.as_number().map(Number::as_f64)
    }

    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            Kind::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match &self.kind {
            Kind::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Value>> {
        match &mut self.kind {
            Kind::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&Map> {
        match &self.kind {
            Kind::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut Map> {
        match &mut self.kind {
            Kind::Object(m) => Some(m),
            _ => None,
        }
    }

    /// The field of an object with a name, or the element of an array with a number.
    pub fn get(&self, index: impl ValueIndex) -> Option<&Value> {
        index.of(self)
    }

    pub fn get_mut(&mut self, index: impl ValueIndex) -> Option<&mut Value> {
        index.of_mut(self)
    }

    /// Leaves null in its place.
    pub fn take(&mut self) -> Value {
        std::mem::take(self)
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)
    }
}

/// In one line without spaces, with `{:#}` in several.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flags = if f.alternate() {
            FormatFlags::PRETTY
        } else {
            FormatFlags::empty()
        };
        f.write_str(&format_unchecked(self, flags, &[]))
    }
}

impl std::str::FromStr for Value {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, ParseError> {
        parse(s, ParseFlags::empty())
    }
}

/// For [`Value::get`] and `[]`.
pub trait ValueIndex {
    fn of<'a>(&self, v: &'a Value) -> Option<&'a Value>;
    fn of_mut<'a>(&self, v: &'a mut Value) -> Option<&'a mut Value>;
}

impl ValueIndex for usize {
    fn of<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.as_array()?.get(*self)
    }

    fn of_mut<'a>(&self, v: &'a mut Value) -> Option<&'a mut Value> {
        v.as_array_mut()?.get_mut(*self)
    }
}

impl ValueIndex for str {
    fn of<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.as_object()?.get(self)
    }

    fn of_mut<'a>(&self, v: &'a mut Value) -> Option<&'a mut Value> {
        v.as_object_mut()?.get_mut(self)
    }
}

impl ValueIndex for String {
    fn of<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        self.as_str().of(v)
    }

    fn of_mut<'a>(&self, v: &'a mut Value) -> Option<&'a mut Value> {
        self.as_str().of_mut(v)
    }
}

impl<T: ValueIndex + ?Sized> ValueIndex for &T {
    fn of<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        (**self).of(v)
    }

    fn of_mut<'a>(&self, v: &'a mut Value) -> Option<&'a mut Value> {
        (**self).of_mut(v)
    }
}

/// Null for what is not there.
impl<I: ValueIndex> Index<I> for Value {
    type Output = Value;

    fn index(&self, index: I) -> &Value {
        static NULL: Value = Value::NULL;
        index.of(self).unwrap_or(&NULL)
    }
}

/// Adds the field if it is not there. Only for objects, and null, which becomes one.
impl IndexMut<&str> for Value {
    #[expect(clippy::expect_used, reason = "as with an index of a slice")]
    fn index_mut(&mut self, index: &str) -> &mut Value {
        if self.is_null() {
            *self = Map::new().into();
        }
        let m = self.as_object_mut().expect("only objects have fields");
        m.entry(index.to_owned()).or_default()
    }
}

/// Only for arrays.
impl IndexMut<usize> for Value {
    #[expect(clippy::expect_used, reason = "as with an index of a slice")]
    fn index_mut(&mut self, index: usize) -> &mut Value {
        &mut self.as_array_mut().expect("only arrays have elements")[index]
    }
}

impl From<Kind> for Value {
    fn from(kind: Kind) -> Self {
        Self {
            kind,
            position: Position::default(),
            repeated: None,
        }
    }
}

impl From<()> for Value {
    fn from((): ()) -> Self {
        Self::NULL
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Kind::Bool(b).into()
    }
}

impl From<Number> for Value {
    fn from(n: Number) -> Self {
        Kind::Number(n).into()
    }
}

/// Null if it is not finite.
impl From<f64> for Value {
    fn from(d: f64) -> Self {
        Number::from_f64(d).map_or(Self::NULL, Self::from)
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Kind::String(s).into()
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}

impl From<&String> for Value {
    fn from(s: &String) -> Self {
        s.clone().into()
    }
}

impl From<Cow<'_, str>> for Value {
    fn from(s: Cow<'_, str>) -> Self {
        s.into_owned().into()
    }
}

impl From<Map> for Value {
    fn from(m: Map) -> Self {
        Kind::Object(m).into()
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(l: Vec<T>) -> Self {
        l.into_iter().collect()
    }
}

impl<T: Into<Value>, const N: usize> From<[T; N]> for Value {
    fn from(l: [T; N]) -> Self {
        l.into_iter().collect()
    }
}

impl<T: Into<Value> + Clone> From<&[T]> for Value {
    fn from(l: &[T]) -> Self {
        l.iter().cloned().collect()
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(o: Option<T>) -> Self {
        o.map_or(Self::NULL, Into::into)
    }
}

impl<T: Into<Value>> FromIterator<T> for Value {
    fn from_iter<I: IntoIterator<Item = T>>(l: I) -> Self {
        Kind::Array(l.into_iter().map(Into::into).collect()).into()
    }
}

impl<K: Into<String>, V: Into<Value>> FromIterator<(K, V)> for Value {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(l: I) -> Self {
        let m: Map = l.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        m.into()
    }
}

impl PartialEq<str> for Value {
    fn eq(&self, s: &str) -> bool {
        self.as_str() == Some(s)
    }
}

impl PartialEq<&str> for Value {
    fn eq(&self, s: &&str) -> bool {
        self == *s
    }
}

impl PartialEq<String> for Value {
    fn eq(&self, s: &String) -> bool {
        self == s.as_str()
    }
}

impl PartialEq<bool> for Value {
    fn eq(&self, b: &bool) -> bool {
        self.as_bool() == Some(*b)
    }
}

impl PartialEq<f64> for Value {
    fn eq(&self, d: &f64) -> bool {
        self.as_f64() == Some(*d)
    }
}

macro_rules! integers {
    ($($t:ty => $wide:ty),*) => {$(
        impl From<$t> for Value {
            fn from(n: $t) -> Self {
                Number::from(n as $wide).into()
            }
        }

        impl PartialEq<$t> for Value {
            fn eq(&self, n: &$t) -> bool {
                self.as_number() == Some(&Number::from(*n as $wide))
            }
        }

        impl ToValue for $t {
            fn to_value(&self) -> Value {
                (*self).into()
            }
        }
    )*};
}

integers! {
    u8 => u64, u16 => u64, u32 => u64, u64 => u64, usize => u64,
    i8 => i64, i16 => i64, i32 => i64, i64 => i64, isize => i64
}

/// What may stand for a value in [`json!`], which borrows it.
pub trait ToValue {
    fn to_value(&self) -> Value;
}

impl<T: ToValue + ?Sized> ToValue for &T {
    fn to_value(&self) -> Value {
        (**self).to_value()
    }
}

impl ToValue for Value {
    fn to_value(&self) -> Value {
        self.clone()
    }
}

impl ToValue for Map {
    fn to_value(&self) -> Value {
        self.clone().into()
    }
}

impl ToValue for bool {
    fn to_value(&self) -> Value {
        (*self).into()
    }
}

impl ToValue for f64 {
    fn to_value(&self) -> Value {
        (*self).into()
    }
}

impl ToValue for str {
    fn to_value(&self) -> Value {
        self.into()
    }
}

impl ToValue for String {
    fn to_value(&self) -> Value {
        self.into()
    }
}

impl ToValue for Cow<'_, str> {
    fn to_value(&self) -> Value {
        (**self).into()
    }
}

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(&self) -> Value {
        self.as_ref().map_or(Value::NULL, T::to_value)
    }
}

impl<T: ToValue> ToValue for [T] {
    fn to_value(&self) -> Value {
        self.iter().map(T::to_value).collect()
    }
}

impl<T: ToValue, const N: usize> ToValue for [T; N] {
    fn to_value(&self) -> Value {
        self[..].to_value()
    }
}

impl<T: ToValue> ToValue for Vec<T> {
    fn to_value(&self) -> Value {
        self[..].to_value()
    }
}

/// Makes a [`Value`] of something that looks like JSON, with expressions for the values. Keys that are not literals go into
/// parentheses.
///
/// ```
/// use sd_basic::json::json;
/// let (key, l) = ("b", ["x"]);
/// let v = json!({ "a": null, (key): [1, { "l": l }, l.len() == 1] });
/// assert_eq!(v.to_string(), r#"{"a":null,"b":[1,{"l":["x"]},true]}"#);
/// ```
#[doc(hidden)]
#[macro_export]
macro_rules! __json {
    (@array [$($done:expr,)*]) => { ::std::vec![$($done,)*] };
    (@array [$($done:expr,)*] null $(, $($rest:tt)*)?) => {
        $crate::__json!(@array [$($done,)* $crate::__json!(null),] $($($rest)*)?)
    };
    (@array [$($done:expr,)*] [$($a:tt)*] $(, $($rest:tt)*)?) => {
        $crate::__json!(@array [$($done,)* $crate::__json!([$($a)*]),] $($($rest)*)?)
    };
    (@array [$($done:expr,)*] {$($o:tt)*} $(, $($rest:tt)*)?) => {
        $crate::__json!(@array [$($done,)* $crate::__json!({$($o)*}),] $($($rest)*)?)
    };
    (@array [$($done:expr,)*] $e:expr $(, $($rest:tt)*)?) => {
        $crate::__json!(@array [$($done,)* $crate::__json!($e),] $($($rest)*)?)
    };

    (@object $m:ident) => {};
    (@object $m:ident $key:tt : null $(, $($rest:tt)*)?) => {
        $m.insert($key.into(), $crate::__json!(null));
        $crate::__json!(@object $m $($($rest)*)?);
    };
    (@object $m:ident $key:tt : [$($a:tt)*] $(, $($rest:tt)*)?) => {
        $m.insert($key.into(), $crate::__json!([$($a)*]));
        $crate::__json!(@object $m $($($rest)*)?);
    };
    (@object $m:ident $key:tt : {$($o:tt)*} $(, $($rest:tt)*)?) => {
        $m.insert($key.into(), $crate::__json!({$($o)*}));
        $crate::__json!(@object $m $($($rest)*)?);
    };
    (@object $m:ident $key:tt : $e:expr $(, $($rest:tt)*)?) => {
        $m.insert($key.into(), $crate::__json!($e));
        $crate::__json!(@object $m $($($rest)*)?);
    };

    (null) => { $crate::json::Value::NULL };
    ([$($a:tt)*]) => {
        $crate::json::Value::from($crate::json::Kind::Array($crate::__json!(@array [] $($a)*)))
    };
    ({}) => { $crate::json::Value::from($crate::json::Map::new()) };
    ({$($o:tt)*}) => {{
        let mut m = $crate::json::Map::new();
        $crate::__json!(@object m $($o)*);
        $crate::json::Value::from(m)
    }};
    ($e:expr) => { $crate::json::ToValue::to_value(&$e) };
}
