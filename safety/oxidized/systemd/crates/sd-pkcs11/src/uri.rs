//! `uri.c`, `url.c`: the URIs of RFC 7512, which name modules, slots, tokens and objects by what is known about them.

use std::ffi::c_uchar;
use std::fmt;

use bitflags::bitflags;
use sd_basic::env_util::secure_getenv_bytes;
use sd_basic::memory_util::Erased;

use crate::capi::{
    CK_INFO, CK_OBJECT_CLASS, CK_SLOT_ID, CK_SLOT_INFO, CK_TOKEN_INFO, CK_ULONG, CK_VERSION,
    CKA_CLASS, CKA_ID, CKA_LABEL, CKO_CERTIFICATE, CKO_DATA, CKO_PRIVATE_KEY, CKO_PUBLIC_KEY,
    CKO_SECRET_KEY,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UriError {
    Unexpected,
    BadScheme,
    BadEncoding,
    BadSyntax,
    BadVersion,
}

impl std::error::Error for UriError {}

impl fmt::Display for UriError {
    /// `p11_kit_uri_message()`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unexpected => "Unexpected or internal system error",
            Self::BadScheme => "URI scheme must be 'pkcs11:'",
            Self::BadEncoding => "URI encoding invalid or corrupted",
            Self::BadSyntax => "URI syntax is invalid",
            Self::BadVersion => "URI version component is invalid",
        })
    }
}

bitflags! {
    /// What a URI may name. Anything else in it is not understood, and it matches nothing.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct For: u32 {
        const OBJECT = 1 << 1;
        const TOKEN = 1 << 2;
        const MODULE = 1 << 3;
        const MODULE_WITH_VERSION = 1 << 4 | 1 << 3;
        const SLOT = 1 << 5;
        const ANY = 0xffff;
    }
}

/// A property of an object, by the constants `CKA_*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attribute {
    pub kind: CK_ULONG,
    pub value: Vec<u8>,
}

impl Attribute {
    pub fn new(kind: CK_ULONG, value: &[u8]) -> Self {
        Self {
            kind,
            value: value.to_vec(),
        }
    }

    pub fn ulong(kind: CK_ULONG, value: CK_ULONG) -> Self {
        Self::new(kind, &value.to_ne_bytes())
    }

    /// `None` if it has another size.
    pub fn as_ulong(&self) -> Option<CK_ULONG> {
        self.value
            .as_slice()
            .try_into()
            .ok()
            .map(CK_ULONG::from_ne_bytes)
    }
}

/// A text of fixed size, padded with blanks. One that starts with a NUL is not given.
type Text<const N: usize> = [c_uchar; N];

const ANY_VERSION: CK_VERSION = CK_VERSION {
    major: u8::MAX,
    minor: u8::MAX,
};

/// The fields are only visible for the C interface in `examples/p11_kit_interface.rs`.
#[derive(Clone, Debug)]
pub struct Uri {
    #[doc(hidden)]
    pub unrecognized: bool,
    #[doc(hidden)]
    pub library_description: Text<32>,
    #[doc(hidden)]
    pub library_manufacturer: Text<32>,
    #[doc(hidden)]
    pub library_version: CK_VERSION,
    #[doc(hidden)]
    pub slot_description: Text<64>,
    #[doc(hidden)]
    pub slot_manufacturer: Text<32>,
    #[doc(hidden)]
    pub slot_id: Option<CK_SLOT_ID>,
    #[doc(hidden)]
    pub label: Text<32>,
    #[doc(hidden)]
    pub manufacturer: Text<32>,
    #[doc(hidden)]
    pub model: Text<16>,
    #[doc(hidden)]
    pub serial: Text<16>,
    #[doc(hidden)]
    pub attributes: Vec<Attribute>,
    #[doc(hidden)]
    pub pin_source: Option<Vec<u8>>,
    #[doc(hidden)]
    pub pin_value: Option<Erased>,
    #[doc(hidden)]
    pub module_name: Option<Vec<u8>>,
    #[doc(hidden)]
    pub module_path: Option<Vec<u8>>,
    /// Sorted by name
    #[doc(hidden)]
    pub vendor: Vec<(String, Vec<u8>)>,
}

impl Default for Uri {
    /// One that matches everything.
    fn default() -> Self {
        Self {
            unrecognized: false,
            library_description: [0; 32],
            library_manufacturer: [0; 32],
            library_version: ANY_VERSION,
            slot_description: [0; 64],
            slot_manufacturer: [0; 32],
            slot_id: None,
            label: [0; 32],
            manufacturer: [0; 32],
            model: [0; 16],
            serial: [0; 16],
            attributes: Vec::new(),
            pin_source: None,
            pin_value: None,
            module_name: None,
            module_path: None,
            vendor: Vec::new(),
        }
    }
}

impl From<&CK_INFO> for Uri {
    fn from(i: &CK_INFO) -> Self {
        Self {
            library_description: i.libraryDescription,
            library_manufacturer: i.manufacturerID,
            library_version: i.libraryVersion,
            ..Self::default()
        }
    }
}

impl From<&CK_SLOT_INFO> for Uri {
    fn from(i: &CK_SLOT_INFO) -> Self {
        Self {
            slot_description: i.slotDescription,
            slot_manufacturer: i.manufacturerID,
            ..Self::default()
        }
    }
}

impl From<&CK_TOKEN_INFO> for Uri {
    fn from(i: &CK_TOKEN_INFO) -> Self {
        Self {
            label: i.label,
            manufacturer: i.manufacturerID,
            model: i.model,
            serial: i.serialNumber,
            ..Self::default()
        }
    }
}

const SCHEME: &[u8] = b"pkcs11";

fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\n' | b'\r' | 0x0b)
}

/// `p11_url_decode()`, without the part that skips blanks.
pub(crate) fn percent_decode(value: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some((&b, after)) = rest.split_first() {
        if b != b'%' {
            out.push(b);
            rest = after;
            continue;
        }
        let (digits, after) = after.split_first_chunk::<2>()?;
        let nibble = |d: u8| char::from(d).to_digit(16);
        out.push(u8::try_from(nibble(digits[0])? << 4 | nibble(digits[1])?).ok()?);
        rest = after;
    }
    Some(out)
}

fn percent_encode(out: &mut String, value: &[u8], everything: bool) {
    // For programs that compare them as text
    let lowercase = secure_getenv_bytes("P11_KIT_URI_LOWERCASE").is_some_and(|v| !v.is_empty());
    let digits = if lowercase {
        b"0123456789abcdef"
    } else {
        b"0123456789ABCDEF"
    };
    for b in value {
        if !everything && (b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
            out.push(char::from(*b));
        } else {
            out.push('%');
            out.push(char::from(digits[usize::from(b >> 4)]));
            out.push(char::from(digits[usize::from(b & 0xf)]));
        }
    }
}

/// C keeps these values as strings.
fn until_nul(mut v: Vec<u8>) -> Vec<u8> {
    if let Some(n) = v.iter().position(|b| *b == 0) {
        v.truncate(n);
    }
    v
}

fn decode(value: &[u8]) -> Result<Vec<u8>, UriError> {
    percent_decode(value).ok_or(UriError::BadEncoding)
}

fn decode_string(value: &[u8]) -> Result<Vec<u8>, UriError> {
    decode(value).map(until_nul)
}

/// `atoin()`: only digits, `None` if it does not fit into a `long` of C.
fn parse_number(s: &[u8]) -> Option<i64> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(s).ok()?.parse().ok()
}

fn parse_version(s: &[u8]) -> Result<CK_VERSION, UriError> {
    // 255 is what stands for any version.
    let number = |s: &[u8]| {
        parse_number(s)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|n| *n != u8::MAX)
            .ok_or(UriError::BadVersion)
    };
    let mut parts = s.splitn(2, |b| *b == b'.');
    let major = number(parts.next().unwrap_or_default())?;
    let minor = parts.next().map_or(Ok(0), number)?;
    Ok(CK_VERSION { major, minor })
}

fn class_from_name(name: &[u8]) -> Option<CK_OBJECT_CLASS> {
    Some(match name {
        b"cert" => CKO_CERTIFICATE,
        b"public" => CKO_PUBLIC_KEY,
        b"private" => CKO_PRIVATE_KEY,
        b"secretkey" | b"secret-key" => CKO_SECRET_KEY,
        b"data" => CKO_DATA,
        _ => return None,
    })
}

fn class_name(class: CK_OBJECT_CLASS) -> Option<&'static str> {
    Some(match class {
        CKO_DATA => "data",
        CKO_SECRET_KEY => "secret-key",
        CKO_CERTIFICATE => "cert",
        CKO_PUBLIC_KEY => "public",
        CKO_PRIVATE_KEY => "private",
        _ => return None,
    })
}

/// `NAME=VALUE`, where only the value may be empty.
fn split_assignment(s: &[u8]) -> Result<(&[u8], &[u8]), UriError> {
    let at = s
        .iter()
        .position(|b| *b == b'=')
        .filter(|at| *at > 0)
        .ok_or(UriError::BadSyntax)?;
    Ok((&s[..at], &s[at + 1..]))
}

impl Uri {
    /// `false` for a name that is not one of these.
    fn set_text(&mut self, what: For, name: &[u8], value: &[u8]) -> Result<bool, UriError> {
        let field: &mut [u8] = match name {
            b"model" if what.contains(For::TOKEN) => &mut self.model,
            b"manufacturer" if what.contains(For::TOKEN) => &mut self.manufacturer,
            b"serial" if what.contains(For::TOKEN) => &mut self.serial,
            b"token" if what.contains(For::TOKEN) => &mut self.label,
            b"slot-description" if what.contains(For::SLOT) => &mut self.slot_description,
            b"slot-manufacturer" if what.contains(For::SLOT) => &mut self.slot_manufacturer,
            b"library-description" if what.contains(For::MODULE) => &mut self.library_description,
            b"library-manufacturer" if what.contains(For::MODULE) => &mut self.library_manufacturer,
            _ => return Ok(false),
        };
        let value = decode(value)?;
        if let Some(start) = field.get_mut(..value.len()) {
            start.copy_from_slice(&value);
            field[value.len()..].fill(b' ');
        } else {
            // Nothing can have a text that is this long.
            self.unrecognized = true;
        }
        Ok(true)
    }

    fn set_path_attribute(
        &mut self,
        what: For,
        name: &[u8],
        value: &[u8],
    ) -> Result<bool, UriError> {
        match name {
            b"id" if what.contains(For::OBJECT) => self.set_attribute(CKA_ID, &decode(value)?),
            b"object" if what.contains(For::OBJECT) => {
                self.set_attribute(CKA_LABEL, &decode(value)?);
            }
            b"objecttype" | b"object-type" | b"type" if what.contains(For::OBJECT) => {
                match class_from_name(value) {
                    Some(class) => self.set_attribute(CKA_CLASS, &class.to_ne_bytes()),
                    None => self.unrecognized = true,
                }
            }
            b"slot-id" if what.contains(For::SLOT) => {
                let id = parse_number(value).ok_or(UriError::BadSyntax)?;
                self.slot_id = Some(CK_SLOT_ID::try_from(id).map_err(|_e| UriError::BadSyntax)?);
            }
            b"library-version" if what.contains(For::MODULE_WITH_VERSION) => {
                self.library_version = parse_version(value)?;
            }
            _ if self.set_text(what, name, value)? => {}
            // These two were part of the path once.
            _ => return self.set_pin(name, value),
        }
        Ok(true)
    }

    fn set_pin(&mut self, name: &[u8], value: &[u8]) -> Result<bool, UriError> {
        match name {
            b"pinfile" | b"pin-source" => self.pin_source = Some(decode_string(value)?),
            b"pin-value" => self.pin_value = Some(Erased::from(decode_string(value)?)),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_query_attribute(&mut self, name: &[u8], value: &[u8]) -> Result<(), UriError> {
        match name {
            b"module-name" => self.module_name = Some(decode_string(value)?),
            b"module-path" => self.module_path = Some(decode_string(value)?),
            _ if self.set_pin(name, value)? => {}
            _ => {
                let allowed =
                    |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(b);
                let name = std::str::from_utf8(name)
                    .ok()
                    .filter(|n| n.as_bytes().iter().all(allowed))
                    .ok_or(UriError::Unexpected)?;
                let at = self.vendor.partition_point(|(n, _)| n.as_str() <= name);
                let value = decode_string(value)?;
                self.vendor.insert(at, (name.to_owned(), value));
            }
        }
        Ok(())
    }

    /// `p11_kit_uri_parse()`
    pub fn parse(s: &str, what: For) -> Result<Self, UriError> {
        // C's string would end there.
        let s = s.split('\0').next().unwrap_or_default();
        let s: Vec<u8> = s.bytes().filter(|b| !is_whitespace(*b)).collect();
        let colon = s
            .iter()
            .position(|b| *b == b':')
            .ok_or(UriError::BadScheme)?;
        if !s[..colon].eq_ignore_ascii_case(SCHEME) {
            return Err(UriError::BadScheme);
        }

        let mut uri = Self::default();
        let mut rest = &s[colon + 1..];
        loop {
            let end = rest
                .iter()
                .position(|b| matches!(b, b';' | b'?'))
                .unwrap_or(rest.len());
            if end == 0 {
                break;
            }
            let (name, value) = split_assignment(&rest[..end])?;
            if !uri.set_path_attribute(what, name, value)? {
                uri.unrecognized = true;
            }
            rest = &rest[end..];
            if rest.first() != Some(&b';') {
                break;
            }
            rest = &rest[1..];
        }
        // What stands here is the sign that starts the query, or a semicolon that follows another one, for which C does the same.
        while !rest.is_empty() {
            rest = &rest[1..];
            let end = rest.iter().position(|b| *b == b'&');
            if end.is_none() && rest.is_empty() {
                break;
            }
            let end = end.unwrap_or(rest.len());
            let (name, value) = split_assignment(&rest[..end])?;
            uri.set_query_attribute(name, value)?;
            rest = &rest[end..];
        }
        Ok(uri)
    }

    /// `p11_kit_uri_match_token_info()`
    pub fn matches_token(&self, info: &CK_TOKEN_INFO) -> bool {
        fn matches<const N: usize>(ours: &Text<N>, theirs: &Text<N>) -> bool {
            ours[0] == 0 || ours == theirs
        }
        !self.unrecognized
            && matches(&self.label, &info.label)
            && matches(&self.manufacturer, &info.manufacturerID)
            && matches(&self.model, &info.model)
            && matches(&self.serial, &info.serialNumber)
    }

    pub fn attributes(&self) -> &[Attribute] {
        &self.attributes
    }

    pub fn attribute(&self, kind: CK_ULONG) -> Option<&Attribute> {
        self.attributes.iter().find(|a| a.kind == kind)
    }

    pub fn set_attribute(&mut self, kind: CK_ULONG, value: &[u8]) {
        match self.attributes.iter_mut().find(|a| a.kind == kind) {
            Some(a) => a.value = value.to_vec(),
            None => self.attributes.push(Attribute::new(kind, value)),
        }
    }

    pub fn has_class(&self) -> bool {
        self.attribute(CKA_CLASS).is_some()
    }

    /// Names an object of this class from now on.
    pub fn set_class(&mut self, class: CK_OBJECT_CLASS) {
        self.set_attribute(CKA_CLASS, &class.to_ne_bytes());
    }

    /// `p11_kit_uri_format()`
    pub fn format(&self, what: For) -> String {
        let mut w = Writer::new();
        if what.contains(For::MODULE) {
            w.text("library-description", &self.library_description);
            w.text("library-manufacturer", &self.library_manufacturer);
        }
        if what.contains(For::MODULE_WITH_VERSION) && self.library_version != ANY_VERSION {
            let CK_VERSION { major, minor } = self.library_version;
            w.plain("library-version", &format!("{major}.{minor}"));
        }
        if what.contains(For::SLOT) {
            w.text("slot-description", &self.slot_description);
            w.text("slot-manufacturer", &self.slot_manufacturer);
            if let Some(id) = self.slot_id {
                w.plain("slot-id", &id.to_string());
            }
        }
        if what.contains(For::TOKEN) {
            w.text("model", &self.model);
            w.text("manufacturer", &self.manufacturer);
            w.text("serial", &self.serial);
            w.text("token", &self.label);
        }
        if what.contains(For::OBJECT) {
            if let Some(id) = self.attribute(CKA_ID) {
                w.encoded("id", &id.value, true);
            }
            if let Some(label) = self.attribute(CKA_LABEL) {
                w.encoded("object", &label.value, false);
            }
            let class = self.attribute(CKA_CLASS).and_then(Attribute::as_ulong);
            if let Some(class) = class.and_then(class_name) {
                w.plain("type", class);
            }
        }

        (w.separator, w.next) = (Some('?'), '&');
        let strings = [
            ("pin-source", self.pin_source.as_deref()),
            ("pin-value", self.pin_value.as_deref()),
            ("module-name", self.module_name.as_deref()),
            ("module-path", self.module_path.as_deref()),
        ];
        let vendor = self.vendor.iter().map(|(n, v)| (n.as_str(), v.as_slice()));
        for (name, value) in strings
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .chain(vendor)
        {
            w.encoded(name, value, false);
        }
        w.out
    }
}

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format(For::ANY))
    }
}

pub(crate) struct Writer {
    pub(crate) out: String,
    /// In front of the next attribute
    separator: Option<char>,
    /// In front of those after it
    next: char,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self {
            out: "pkcs11:".to_owned(),
            separator: None,
            next: ';',
        }
    }

    fn name(&mut self, name: &str) {
        self.out.extend(self.separator.replace(self.next));
        self.out.push_str(name);
        self.out.push('=');
    }

    fn plain(&mut self, name: &str, value: &str) {
        self.name(name);
        self.out.push_str(value);
    }

    pub(crate) fn encoded(&mut self, name: &str, value: &[u8], everything: bool) {
        self.name(name);
        percent_encode(&mut self.out, value, everything);
    }

    fn text(&mut self, name: &str, value: &[u8]) {
        if value.first().is_none_or(|b| *b == 0) {
            return;
        }
        let end = value.iter().rposition(|b| *b != b' ').map_or(0, |i| i + 1);
        self.encoded(name, &value[..end], false);
    }
}
