//! Rust types as message content: what sd_bus_message_append() and sd_bus_message_read() do with
//! format strings and variable arguments.
//!
//! A tuple is a structure. `EncodeArgs` and `DecodeArgs` take a tuple as a list of arguments.

use crate::bus_message::{Basic, Message};
use crate::bus_type::*;
use indexmap::IndexMap;
use sd_basic::{Errno, Result};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::ops::Deref;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

pub trait Encode {
    /// Appends the signature of this type.
    fn signature(out: &mut String);

    fn encode(&self, m: &mut Message) -> Result;

    #[doc(hidden)]
    fn encode_slice(items: &[Self], m: &mut Message) -> Result
    where
        Self: Sized,
    {
        m.with_container(SD_BUS_TYPE_ARRAY, &signature_of::<Self>(), |m| {
            items.iter().try_for_each(|i| i.encode(m))
        })
    }
}

pub trait Decode<'a>: Sized {
    fn signature(out: &mut String);

    /// ENXIO if something else comes next, or nothing at all.
    fn decode(m: &'a Message) -> Result<Self>;

    #[doc(hidden)]
    fn decode_vec(m: &'a Message) -> Result<Vec<Self>> {
        let mut s = String::new();
        Self::signature(&mut s);
        enter(m, SD_BUS_TYPE_ARRAY, &s)?;
        let mut v = Vec::new();
        while !m.at_end(false)? {
            v.push(Self::decode(m)?);
        }
        m.exit_container()?;
        Ok(v)
    }
}

/// The signature of a type that can be written.
pub fn signature_of<T: Encode + ?Sized>() -> String {
    let mut s = String::new();
    T::signature(&mut s);
    s
}

/// The signature of a type that can be read.
pub fn decode_signature_of<'a, T: Decode<'a>>() -> String {
    let mut s = String::new();
    T::signature(&mut s);
    s
}

fn enter(m: &Message, type_: u8, contents: &str) -> Result {
    if m.enter_container(type_, Some(contents))? {
        Ok(())
    } else {
        Err(Errno::ENXIO)
    }
}

macro_rules! basic {
    ($($t:ty, $variant:ident, $code:expr;)*) => {$(
        impl Encode for $t {
            fn signature(out: &mut String) {
                out.push($code as char);
            }

            fn encode(&self, m: &mut Message) -> Result {
                m.append_basic(Basic::$variant(*self))
            }
        }

        impl<'a> Decode<'a> for $t {
            fn signature(out: &mut String) {
                out.push($code as char);
            }

            fn decode(m: &'a Message) -> Result<Self> {
                match m.read_basic($code)? {
                    Some(Basic::$variant(v)) => Ok(v),
                    _ => Err(Errno::ENXIO),
                }
            }
        }
    )*};
}

basic! {
    bool, Boolean, SD_BUS_TYPE_BOOLEAN;
    i16, Int16, SD_BUS_TYPE_INT16;
    u16, Uint16, SD_BUS_TYPE_UINT16;
    i32, Int32, SD_BUS_TYPE_INT32;
    u32, Uint32, SD_BUS_TYPE_UINT32;
    i64, Int64, SD_BUS_TYPE_INT64;
    u64, Uint64, SD_BUS_TYPE_UINT64;
    f64, Double, SD_BUS_TYPE_DOUBLE;
}

impl Encode for u8 {
    fn signature(out: &mut String) {
        out.push('y');
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.append_basic(Basic::Byte(*self))
    }

    fn encode_slice(items: &[Self], m: &mut Message) -> Result {
        m.append_array(SD_BUS_TYPE_BYTE, items)
    }
}

impl<'a> Decode<'a> for u8 {
    fn signature(out: &mut String) {
        out.push('y');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        match m.read_basic(SD_BUS_TYPE_BYTE)? {
            Some(Basic::Byte(v)) => Ok(v),
            _ => Err(Errno::ENXIO),
        }
    }

    fn decode_vec(m: &'a Message) -> Result<Vec<Self>> {
        m.read_bytes()?.map(<[u8]>::to_vec).ok_or(Errno::ENXIO)
    }
}

impl<'a> Decode<'a> for &'a [u8] {
    fn signature(out: &mut String) {
        out.push_str("ay");
    }

    fn decode(m: &'a Message) -> Result<Self> {
        m.read_bytes()?.ok_or(Errno::ENXIO)
    }
}

impl Encode for str {
    fn signature(out: &mut String) {
        out.push('s');
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.append_basic(Basic::String(self))
    }
}

macro_rules! via {
    ($([$($g:tt)*] $t:ty => $target:ty, |$s:ident| $conv:expr;)*) => {$(
        impl<$($g)*> Encode for $t {
            fn signature(out: &mut String) {
                <$target as Encode>::signature(out)
            }

            fn encode(&self, m: &mut Message) -> Result {
                let $s = self;
                <$target as Encode>::encode($conv, m)
            }
        }
    )*};
}

via! {
    [] String => str, |s| s.as_str();
    [T: Encode + ?Sized] &T => T, |s| *s;
    [T: Encode + ?Sized] Box<T> => T, |s| &**s;
    [T: Encode + ToOwned + ?Sized] Cow<'_, T> => T, |s| &**s;
    [] OwnedFd => BorrowedFd<'_>, |s| &s.as_fd();
}

/// As upstream does with NULL, `None` is written as the empty string.
impl<T: AsRef<str>> Encode for Option<T> {
    fn signature(out: &mut String) {
        out.push('s');
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.append_basic(Basic::String(self.as_ref().map_or("", |s| s.as_ref())))
    }
}

impl<'a> Decode<'a> for &'a str {
    fn signature(out: &mut String) {
        out.push('s');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        m.read_basic(SD_BUS_TYPE_STRING)?
            .and_then(|b| b.as_str())
            .ok_or(Errno::ENXIO)
    }
}

impl<'a> Decode<'a> for String {
    fn signature(out: &mut String) {
        out.push('s');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        <&str>::decode(m).map(Into::into)
    }
}

macro_rules! string_newtype {
    ($(#[$meta:meta])* $name:ident, $code:expr) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name<'a>(pub Cow<'a, str>);

        impl<'a> $name<'a> {
            pub fn new(s: impl Into<Cow<'a, str>>) -> Self {
                Self(s.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_owned(self) -> $name<'static> {
                $name(Cow::Owned(self.0.into_owned()))
            }
        }

        impl<'a, T: Into<Cow<'a, str>>> From<T> for $name<'a> {
            fn from(s: T) -> Self {
                Self(s.into())
            }
        }

        impl From<$name<'_>> for String {
            fn from(s: $name<'_>) -> String {
                s.0.into_owned()
            }
        }

        impl Deref for $name<'_> {
            type Target = str;
            fn deref(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(&self.0)
            }
        }

        impl Encode for $name<'_> {
            fn signature(out: &mut String) {
                out.push($code as char);
            }

            fn encode(&self, m: &mut Message) -> Result {
                m.append_basic(Basic::$name(&self.0))
            }
        }

        impl<'a> Decode<'a> for $name<'a> {
            fn signature(out: &mut String) {
                out.push($code as char);
            }

            fn decode(m: &'a Message) -> Result<Self> {
                m.read_basic($code)?
                    .and_then(|b| b.as_str())
                    .map(|s| Self(s.into()))
                    .ok_or(Errno::ENXIO)
            }
        }
    };
}

string_newtype! {
    /// A string that is sent as type `o`. It is validated when it is appended.
    ObjectPath, SD_BUS_TYPE_OBJECT_PATH
}

string_newtype! {
    /// A string that is sent as type `g`. It is validated when it is appended.
    Signature, SD_BUS_TYPE_SIGNATURE
}

/// A file descriptor of one's own. Messages hold duplicates, on both ways.
#[derive(Debug)]
pub struct UnixFd(pub OwnedFd);

impl Encode for UnixFd {
    fn signature(out: &mut String) {
        out.push('h');
    }

    fn encode(&self, m: &mut Message) -> Result {
        self.0.as_fd().encode(m)
    }
}

impl Encode for BorrowedFd<'_> {
    fn signature(out: &mut String) {
        out.push('h');
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.append_basic(Basic::UnixFd(self.as_fd()))
    }
}

/// Valid as long as the message is.
impl<'a> Decode<'a> for BorrowedFd<'a> {
    fn signature(out: &mut String) {
        out.push('h');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        match m.read_basic(SD_BUS_TYPE_UNIX_FD)? {
            Some(Basic::UnixFd(fd)) => Ok(fd),
            _ => Err(Errno::ENXIO),
        }
    }
}

impl<'a> Decode<'a> for UnixFd {
    fn signature(out: &mut String) {
        out.push('h');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        BorrowedFd::decode(m)?
            .try_clone_to_owned()
            .map(UnixFd)
            .map_err(|e| sd_basic::errno::errno_of(&e))
    }
}

// Containers

impl<T: Encode> Encode for [T] {
    fn signature(out: &mut String) {
        out.push('a');
        T::signature(out);
    }

    fn encode(&self, m: &mut Message) -> Result {
        T::encode_slice(self, m)
    }
}

impl<T: Encode, const N: usize> Encode for [T; N] {
    fn signature(out: &mut String) {
        <[T]>::signature(out);
    }

    fn encode(&self, m: &mut Message) -> Result {
        self.as_slice().encode(m)
    }
}

impl<T: Encode> Encode for Vec<T> {
    fn signature(out: &mut String) {
        <[T]>::signature(out);
    }

    fn encode(&self, m: &mut Message) -> Result {
        self.as_slice().encode(m)
    }
}

impl<'a, T: Decode<'a>> Decode<'a> for Vec<T> {
    fn signature(out: &mut String) {
        out.push('a');
        T::signature(out);
    }

    fn decode(m: &'a Message) -> Result<Self> {
        T::decode_vec(m)
    }
}

/// A key and its value, only possible as the element of an array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictEntry<K, V>(pub K, pub V);

fn encode_entry<K: Encode + ?Sized, V: Encode + ?Sized>(k: &K, v: &V, m: &mut Message) -> Result {
    let mut s = signature_of::<K>();
    V::signature(&mut s);
    m.with_container(SD_BUS_TYPE_DICT_ENTRY, &s, |m| {
        k.encode(m)?;
        v.encode(m)
    })
}

impl<K: Encode, V: Encode> Encode for DictEntry<K, V> {
    fn signature(out: &mut String) {
        out.push('{');
        K::signature(out);
        V::signature(out);
        out.push('}');
    }

    fn encode(&self, m: &mut Message) -> Result {
        encode_entry(&self.0, &self.1, m)
    }
}

impl<'a, K: Decode<'a>, V: Decode<'a>> Decode<'a> for DictEntry<K, V> {
    fn signature(out: &mut String) {
        out.push('{');
        K::signature(out);
        V::signature(out);
        out.push('}');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        let mut s = decode_signature_of::<K>();
        V::signature(&mut s);
        enter(m, SD_BUS_TYPE_DICT_ENTRY, &s)?;
        let r = Self(K::decode(m)?, V::decode(m)?);
        m.exit_container()?;
        Ok(r)
    }
}

macro_rules! map {
    (encode $($g:ident)?, $t:ty) => {
        impl<K: Encode, V: Encode, $($g)?> Encode for $t {
            fn signature(out: &mut String) {
                <[DictEntry<K, V>]>::signature(out);
            }

            fn encode(&self, m: &mut Message) -> Result {
                m.with_container(SD_BUS_TYPE_ARRAY, &signature_of::<DictEntry<K, V>>(), |m| {
                    self.iter().try_for_each(|(k, v)| encode_entry(k, v, m))
                })
            }
        }
    };
    (decode {$($bound:tt)*}, $collect:ty) => {
        impl<'a, K: Decode<'a> + $($bound)*, V: Decode<'a>> Decode<'a> for $collect {
            fn signature(out: &mut String) {
                <Vec<DictEntry<K, V>>>::signature(out);
            }

            fn decode(m: &'a Message) -> Result<Self> {
                Ok(DictEntry::decode_vec(m)?
                    .into_iter()
                    .map(|DictEntry(k, v)| (k, v))
                    .collect())
            }
        }
    };
}

map!(encode, BTreeMap<K, V>);
map!(encode H, IndexMap<K, V, H>);
map!(decode {Ord}, BTreeMap<K, V>);
map!(decode {Eq + Hash}, IndexMap<K, V>);
// Read only: what is sent has to have the same order every time.
map!(decode {Eq + Hash}, HashMap<K, V>);

/// A dictionary that is a list of pairs, for keeping their order.
pub struct BorrowedPairs<'a, K, V>(pub &'a [(K, V)]);

impl<K: Encode, V: Encode> Encode for BorrowedPairs<'_, K, V> {
    fn signature(out: &mut String) {
        <[DictEntry<K, V>]>::signature(out);
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.with_container(SD_BUS_TYPE_ARRAY, &signature_of::<DictEntry<K, V>>(), |m| {
            self.0.iter().try_for_each(|(k, v)| encode_entry(k, v, m))
        })
    }
}

/// A variant whose content type is known at compile time, see `Value` for the other kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variant<T>(pub T);

impl<T: Encode> Encode for Variant<T> {
    fn signature(out: &mut String) {
        out.push('v');
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.with_container(SD_BUS_TYPE_VARIANT, &signature_of::<T>(), |m| {
            self.0.encode(m)
        })
    }
}

impl<'a, T: Decode<'a>> Decode<'a> for Variant<T> {
    fn signature(out: &mut String) {
        out.push('v');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        enter(m, SD_BUS_TYPE_VARIANT, &decode_signature_of::<T>())?;
        let v = T::decode(m)?;
        m.exit_container()?;
        Ok(Self(v))
    }
}

/// Anything. As a type of its own it is a variant.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Byte(u8),
    Boolean(bool),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    String(String),
    ObjectPath(String),
    Signature(String),
    UnixFd(std::rc::Rc<OwnedFdEq>),
    /// The signature of the elements, and the elements.
    Array(String, Vec<Value>),
    Struct(Vec<Value>),
    DictEntry(Box<(Value, Value)>),
    Variant(Box<Value>),
}

/// Compares by number, which is all `Value` needs.
#[derive(Debug)]
pub struct OwnedFdEq(pub OwnedFd);

impl PartialEq for OwnedFdEq {
    fn eq(&self, other: &Self) -> bool {
        use std::os::fd::AsRawFd;
        self.0.as_raw_fd() == other.0.as_raw_fd()
    }
}

impl Value {
    pub fn value_signature(&self) -> String {
        match self {
            Self::Byte(_) => "y".into(),
            Self::Boolean(_) => "b".into(),
            Self::Int16(_) => "n".into(),
            Self::Uint16(_) => "q".into(),
            Self::Int32(_) => "i".into(),
            Self::Uint32(_) => "u".into(),
            Self::Int64(_) => "x".into(),
            Self::Uint64(_) => "t".into(),
            Self::Double(_) => "d".into(),
            Self::String(_) => "s".into(),
            Self::ObjectPath(_) => "o".into(),
            Self::Signature(_) => "g".into(),
            Self::UnixFd(_) => "h".into(),
            Self::Array(s, _) => format!("a{s}"),
            Self::Struct(v) => {
                format!(
                    "({})",
                    v.iter().map(Self::value_signature).collect::<String>()
                )
            }
            Self::DictEntry(e) => {
                format!("{{{}{}}}", e.0.value_signature(), e.1.value_signature())
            }
            Self::Variant(_) => "v".into(),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s),
            _ => None,
        }
    }

    /// Writes the value itself, not a variant with it.
    pub fn append_value(&self, m: &mut Message) -> Result {
        let sig = self.value_signature();
        match self {
            Self::Byte(x) => m.append(x),
            Self::Boolean(x) => m.append(x),
            Self::Int16(x) => m.append(x),
            Self::Uint16(x) => m.append(x),
            Self::Int32(x) => m.append(x),
            Self::Uint32(x) => m.append(x),
            Self::Int64(x) => m.append(x),
            Self::Uint64(x) => m.append(x),
            Self::Double(x) => m.append(x),
            Self::String(s) => m.append_basic(Basic::String(s)),
            Self::ObjectPath(s) => m.append_basic(Basic::ObjectPath(s)),
            Self::Signature(s) => m.append_basic(Basic::Signature(s)),
            Self::UnixFd(fd) => m.append(&fd.0.as_fd()),
            Self::Array(s, v) => m.with_container(SD_BUS_TYPE_ARRAY, s, |m| {
                v.iter().try_for_each(|v| v.append_value(m))
            }),
            Self::Struct(v) => m.with_container(SD_BUS_TYPE_STRUCT, &sig[1..sig.len() - 1], |m| {
                v.iter().try_for_each(|v| v.append_value(m))
            }),
            Self::DictEntry(e) => {
                m.with_container(SD_BUS_TYPE_DICT_ENTRY, &sig[1..sig.len() - 1], |m| {
                    e.0.append_value(m)?;
                    e.1.append_value(m)
                })
            }
            Self::Variant(v) => v.encode(m),
        }
    }

    /// Reads whatever comes next, `None` at the end of the container.
    pub fn read_value(m: &Message) -> Result<Option<Self>> {
        let Some((t, contents)) = m.peek_type()? else {
            return Ok(None);
        };
        let Some(contents) = contents else {
            return Ok(Some(match m.read_basic(t)?.ok_or(Errno::ENXIO)? {
                Basic::Byte(x) => Self::Byte(x),
                Basic::Boolean(x) => Self::Boolean(x),
                Basic::Int16(x) => Self::Int16(x),
                Basic::Uint16(x) => Self::Uint16(x),
                Basic::Int32(x) => Self::Int32(x),
                Basic::Uint32(x) => Self::Uint32(x),
                Basic::Int64(x) => Self::Int64(x),
                Basic::Uint64(x) => Self::Uint64(x),
                Basic::Double(x) => Self::Double(x),
                Basic::String(s) => Self::String(s.into()),
                Basic::ObjectPath(s) => Self::ObjectPath(s.into()),
                Basic::Signature(s) => Self::Signature(s.into()),
                Basic::UnixFd(fd) => Self::UnixFd(std::rc::Rc::new(OwnedFdEq(
                    fd.try_clone_to_owned()
                        .map_err(|e| sd_basic::errno::errno_of(&e))?,
                ))),
            }));
        };

        enter(m, t, &contents)?;
        let mut v = Vec::new();
        while let Some(x) = Self::read_value(m)? {
            v.push(x);
        }
        m.exit_container()?;

        Ok(Some(match t {
            SD_BUS_TYPE_ARRAY => Self::Array(contents, v),
            SD_BUS_TYPE_STRUCT => Self::Struct(v),
            SD_BUS_TYPE_VARIANT => Self::Variant(Box::new(v.pop().ok_or(Errno::ENXIO)?)),
            _ => {
                let (b, a) = (v.pop(), v.pop());
                Self::DictEntry(Box::new(a.zip(b).ok_or(Errno::ENXIO)?))
            }
        }))
    }
}

impl Encode for Value {
    fn signature(out: &mut String) {
        out.push('v');
    }

    fn encode(&self, m: &mut Message) -> Result {
        m.with_container(SD_BUS_TYPE_VARIANT, &self.value_signature(), |m| {
            self.append_value(m)
        })
    }
}

impl<'a> Decode<'a> for Value {
    fn signature(out: &mut String) {
        out.push('v');
    }

    fn decode(m: &'a Message) -> Result<Self> {
        match m.peek_type()? {
            Some((SD_BUS_TYPE_VARIANT, _)) => match Self::read_value(m)? {
                Some(Self::Variant(v)) => Ok(*v),
                _ => Err(Errno::ENXIO),
            },
            _ => Err(Errno::ENXIO),
        }
    }
}

macro_rules! value_from {
    ($($t:ty => $v:ident),* $(,)?) => {$(
        impl From<$t> for Value {
            fn from(x: $t) -> Self {
                Self::$v(x.into())
            }
        }
    )*};
}

value_from! {
    u8 => Byte, bool => Boolean, i16 => Int16, u16 => Uint16, i32 => Int32, u32 => Uint32,
    i64 => Int64, u64 => Uint64, f64 => Double, String => String, &str => String,
    ObjectPath<'_> => ObjectPath, Signature<'_> => Signature,
}

/// A tuple as the arguments of a call.
pub trait EncodeArgs {
    fn encode_args(&self, m: &mut Message) -> Result;
}

/// The arguments of a call as a tuple.
pub trait DecodeArgs<'a>: Sized {
    fn decode_args(m: &'a Message) -> Result<Self>;
}

impl EncodeArgs for () {
    fn encode_args(&self, _: &mut Message) -> Result {
        Ok(())
    }
}

impl<'a> DecodeArgs<'a> for () {
    fn decode_args(_: &'a Message) -> Result<Self> {
        Ok(())
    }
}

macro_rules! tuple {
    ($($t:ident)+) => {
        impl<$($t: Encode),+> Encode for ($($t,)+) {
            fn signature(out: &mut String) {
                out.push('(');
                $($t::signature(out);)+
                out.push(')');
            }

            fn encode(&self, m: &mut Message) -> Result {
                let mut s = String::new();
                $($t::signature(&mut s);)+
                m.with_container(SD_BUS_TYPE_STRUCT, &s, |m| self.encode_args(m))
            }
        }

        impl<$($t: Encode),+> EncodeArgs for ($($t,)+) {
            #[allow(non_snake_case)]
            fn encode_args(&self, m: &mut Message) -> Result {
                let ($($t,)+) = self;
                $($t.encode(m)?;)+
                Ok(())
            }
        }

        impl<'a, $($t: Decode<'a>),+> Decode<'a> for ($($t,)+) {
            fn signature(out: &mut String) {
                out.push('(');
                $($t::signature(out);)+
                out.push(')');
            }

            fn decode(m: &'a Message) -> Result<Self> {
                let mut s = String::new();
                $($t::signature(&mut s);)+
                enter(m, SD_BUS_TYPE_STRUCT, &s)?;
                let r = Self::decode_args(m)?;
                m.exit_container()?;
                Ok(r)
            }
        }

        impl<'a, $($t: Decode<'a>),+> DecodeArgs<'a> for ($($t,)+) {
            fn decode_args(m: &'a Message) -> Result<Self> {
                Ok(($($t::decode(m)?,)+))
            }
        }
    };
}

tuple! { A }
tuple! { A B }
tuple! { A B C }
tuple! { A B C D }
tuple! { A B C D E }
tuple! { A B C D E F }
tuple! { A B C D E F G }
tuple! { A B C D E F G H }
tuple! { A B C D E F G H I }
tuple! { A B C D E F G H I J }
tuple! { A B C D E F G H I J K }
tuple! { A B C D E F G H I J K L }
tuple! { A B C D E F G H I J K L M }
tuple! { A B C D E F G H I J K L M N }
tuple! { A B C D E F G H I J K L M N O }
tuple! { A B C D E F G H I J K L M N O P }
