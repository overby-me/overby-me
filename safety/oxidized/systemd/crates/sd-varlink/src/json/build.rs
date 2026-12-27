use super::{Map, Value};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::escape;
use sd_basic::hexdecoct::{base32hexmem, base64mem, hexmem};
use sd_basic::id128::{Id128, sd_id128_get_boot};
use sd_basic::pidref::{PidRef, pidref_acquire_pidfd_id, pidref_is_remote, pidref_is_set};
use sd_basic::time::{DualTimestamp, RateLimit};
use sd_basic::{Errno, Result};

/// Builds an object field by field, with the conditional fields upstream has macros for.
///
/// ```
/// use sd_varlink::json::{Builder, format, FormatFlags};
/// let v = Builder::new()
///     .string("name", "foo")
///     .unsigned_non_zero("pid", 0u32)
///     .strv("args", ["a", "b"])
///     .build();
/// assert_eq!(format(&v, FormatFlags::empty()).unwrap(), r#"{"name":"foo","args":["a","b"]}"#);
/// ```
#[derive(Clone, Debug, Default)]
pub struct Builder(Map<String, Value>);

impl Builder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn build(self) -> Value {
        Value::Object(self.0)
    }

    pub fn pair(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.0.insert(name.to_owned(), value.into());
        self
    }

    pub fn pair_condition(self, condition: bool, name: &str, value: impl Into<Value>) -> Self {
        if condition {
            self.pair(name, value)
        } else {
            self
        }
    }

    /// Without a value or with a null one the field is left out.
    pub fn non_null(self, name: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        self.pair_condition(!value.is_null(), name, value)
    }

    /// Leaves out null, empty objects and empty arrays.
    pub fn non_empty(self, name: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        self.pair_condition(!is_blank(&value), name, value)
    }

    /// `None` is null.
    pub fn string<'a>(self, name: &str, s: impl Into<Option<&'a str>>) -> Self {
        self.pair(name, s.into())
    }

    pub fn string_non_empty<'a>(self, name: &str, s: impl Into<Option<&'a str>>) -> Self {
        let s = s.into().unwrap_or_default();
        self.pair_condition(!s.is_empty(), name, s)
    }

    /// The name of an enum value, in the spelling Varlink allows for them.
    pub fn enumeration<'a>(self, name: &str, s: impl Into<Option<&'a str>>) -> Self {
        self.pair(name, s.into().map(json_underscorify))
    }

    pub fn enumeration_non_empty<'a>(self, name: &str, s: impl Into<Option<&'a str>>) -> Self {
        self.non_null(
            name,
            s.into().filter(|s| !s.is_empty()).map(json_underscorify),
        )
    }

    pub fn boolean(self, name: &str, b: bool) -> Self {
        self.pair(name, b)
    }

    /// Leaves out `None`.
    pub fn tristate_non_null(self, name: &str, b: Option<bool>) -> Self {
        self.non_null(name, b)
    }

    pub fn integer(self, name: &str, i: impl Into<i64>) -> Self {
        self.pair(name, i.into())
    }

    pub fn integer_non_zero(self, name: &str, i: impl Into<i64>) -> Self {
        let i = i.into();
        self.pair_condition(i != 0, name, i)
    }

    pub fn integer_non_negative(self, name: &str, i: impl Into<i64>) -> Self {
        let i = i.into();
        self.pair_condition(i >= 0, name, i)
    }

    pub fn unsigned(self, name: &str, u: impl Into<u64>) -> Self {
        self.pair(name, u.into())
    }

    pub fn unsigned_non_zero(self, name: &str, u: impl Into<u64>) -> Self {
        let u = u.into();
        self.pair_condition(u != 0, name, u)
    }

    pub fn unsigned_not_equal(self, name: &str, u: impl Into<u64>, eq: impl Into<u64>) -> Self {
        let u = u.into();
        self.pair_condition(u != eq.into(), name, u)
    }

    pub fn real(self, name: &str, d: f64) -> Self {
        self.pair(name, real(d))
    }

    /// Leaves out `USEC_INFINITY`.
    pub fn finite_usec(self, name: &str, usec: u64) -> Self {
        self.pair_condition(usec != u64::MAX, name, usec)
    }

    pub fn finite_usec_non_zero(self, name: &str, usec: u64) -> Self {
        self.pair_condition(!matches!(usec, 0 | u64::MAX), name, usec)
    }

    /// Leaves out a timestamp of which neither clock is set.
    pub fn dual_timestamp_non_null(self, name: &str, ts: &DualTimestamp) -> Self {
        self.non_null(name, dual_timestamp(ts))
    }

    /// Leaves out a rate limit that is turned off.
    pub fn ratelimit_enabled(self, name: &str, rl: &RateLimit) -> Self {
        self.non_null(name, ratelimit(rl))
    }

    /// Leaves out an unset reference.
    pub fn pidref_non_null(self, name: &str, pidref: &PidRef) -> Result<Self> {
        Ok(self.non_null(name, json_variant_new_pidref(pidref)?))
    }

    pub fn strv<S: AsRef<str>>(self, name: &str, l: impl IntoIterator<Item = S>) -> Self {
        self.pair(name, strv(l))
    }

    pub fn strv_non_empty<S: AsRef<str>>(self, name: &str, l: impl IntoIterator<Item = S>) -> Self {
        self.non_empty(name, strv(l))
    }

    /// Pairs of names and values as a list of assignments.
    pub fn strv_env_pair_non_empty<'a>(
        self,
        name: &str,
        l: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        self.non_empty(name, strv(l.into_iter().map(|(k, v)| format!("{k}={v}"))))
    }

    pub fn base64(self, name: &str, p: &[u8]) -> Self {
        self.pair(name, base64(p))
    }

    pub fn base64_non_empty(self, name: &str, p: &[u8]) -> Self {
        self.pair_condition(!p.is_empty(), name, base64(p))
    }

    pub fn hex(self, name: &str, p: &[u8]) -> Self {
        self.pair(name, hex(p))
    }

    pub fn hex_non_empty(self, name: &str, p: &[u8]) -> Self {
        self.pair_condition(!p.is_empty(), name, hex(p))
    }

    pub fn byte_array(self, name: &str, p: &[u8]) -> Self {
        self.pair(name, byte_array(p))
    }

    pub fn byte_array_non_empty(self, name: &str, p: &[u8]) -> Self {
        self.pair_condition(!p.is_empty(), name, byte_array(p))
    }

    pub fn id128(self, name: &str, id: &[u8; 16]) -> Self {
        self.pair(name, id128(id))
    }

    pub fn id128_non_null(self, name: &str, id: &[u8; 16]) -> Self {
        self.pair_condition(*id != [0; 16], name, id128(id))
    }

    pub fn uuid(self, name: &str, id: &[u8; 16]) -> Self {
        self.pair(name, uuid(id))
    }

    pub fn devnum(self, name: &str, devnum: u64) -> Self {
        self.pair(name, self::devnum(devnum))
    }
}

impl From<Builder> for Value {
    fn from(b: Builder) -> Value {
        b.build()
    }
}

pub(crate) fn is_blank(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

/// A floating point number. JSON has no NaN and no infinities, those become null.
pub fn real(d: f64) -> Value {
    // Adding zero turns a negative zero into a positive one.
    Value::from(d + 0.0)
}

pub fn strv<S: AsRef<str>>(l: impl IntoIterator<Item = S>) -> Value {
    l.into_iter().map(|s| Value::from(s.as_ref())).collect()
}

pub fn byte_array(p: &[u8]) -> Value {
    p.iter().map(|b| Value::from(*b)).collect()
}

pub fn base64(p: &[u8]) -> Value {
    Value::from(base64mem(p))
}

pub fn base32hex(p: &[u8]) -> Value {
    Value::from(base32hexmem(p, false))
}

pub fn hex(p: &[u8]) -> Value {
    Value::from(hexmem(p))
}

pub fn octescape(p: &[u8]) -> Value {
    Value::from(escape::octescape(p))
}

pub fn id128(id: &[u8; 16]) -> Value {
    hex(id)
}

pub fn uuid(id: &[u8; 16]) -> Value {
    let s = hexmem(id);
    Value::from(format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..]
    ))
}

/// An object with both clocks, or null if neither is set.
pub fn dual_timestamp(ts: &DualTimestamp) -> Value {
    if !ts.is_set() {
        return Value::Null;
    }
    Builder::new()
        .unsigned("realtime", ts.realtime)
        .unsigned("monotonic", ts.monotonic)
        .build()
}

/// Null if the limit is turned off.
pub fn ratelimit(rl: &RateLimit) -> Value {
    if !rl.configured() {
        return Value::Null;
    }
    Builder::new()
        .unsigned("intervalUSec", rl.interval)
        .unsigned("burst", rl.burst)
        .build()
}

/// What tells a process from all others there ever were: the PID, the inode number of its pidfd
/// and the boot ID. Null for an unset reference.
pub fn json_variant_new_pidref(pidref: &PidRef) -> Result<Value> {
    if !pidref_is_set(pidref) {
        return Ok(Value::Null);
    }
    let mut boot_id = Id128::NULL;
    if !pidref_is_remote(pidref) {
        match pidref_acquire_pidfd_id(pidref) {
            Err(e) if !errno_is_not_supported(e) && e != Errno::ENOMEDIUM => return Err(e),
            _ => {}
        }
        if pidref.fd_id.get() > 0 {
            boot_id = sd_id128_get_boot()?;
        }
    }
    Ok(Builder::new()
        .integer("pid", pidref.pid)
        .unsigned_non_zero("pidfdId", pidref.fd_id.get())
        .id128_non_null("bootId", &boot_id.bytes)
        .build())
}

/// Null for 0, which is not a device.
pub fn devnum(devnum: u64) -> Value {
    if devnum == 0 {
        return Value::Null;
    }
    Builder::new()
        .unsigned("major", libc::major(devnum))
        .unsigned("minor", libc::minor(devnum))
        .build()
}

/// Varlink identifiers have no dashes and pluses, so those become underscores.
pub fn json_underscorify(s: &str) -> String {
    s.replace(['-', '+'], "_")
}

pub fn json_dashify(s: &str) -> String {
    s.replace(['_', '+'], "-")
}
