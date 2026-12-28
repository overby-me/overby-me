//! `src/basic/time-util.c`.

use std::ffi::{CStr, CString};

use crate::config::ZONEINFO_DIR;
use crate::const_concat;
use crate::errno::{Errno, Result};

/// Microseconds, upstream's `usec_t`.
pub type Usec = u64;
/// Nanoseconds, upstream's `nsec_t`.
pub type Nsec = u64;

pub const USEC_INFINITY: Usec = u64::MAX;
pub const NSEC_INFINITY: Nsec = u64::MAX;

pub const USEC_PER_MSEC: Usec = 1000;
pub const USEC_PER_SEC: Usec = 1000 * USEC_PER_MSEC;
pub const USEC_PER_MINUTE: Usec = 60 * USEC_PER_SEC;
pub const USEC_PER_HOUR: Usec = 60 * USEC_PER_MINUTE;
pub const USEC_PER_DAY: Usec = 24 * USEC_PER_HOUR;
pub const USEC_PER_WEEK: Usec = 7 * USEC_PER_DAY;
pub const USEC_PER_MONTH: Usec = 2_629_800 * USEC_PER_SEC;
pub const USEC_PER_YEAR: Usec = 31_557_600 * USEC_PER_SEC;
pub const NSEC_PER_USEC: Nsec = 1000;
pub const NSEC_PER_MSEC: Nsec = 1_000_000;
pub const NSEC_PER_SEC: Nsec = 1_000_000_000;

/// 9999-12-30 23:59:59 UTC. Later ones would need a five-digit year.
pub const USEC_TIMESTAMP_FORMATTABLE_MAX: Usec = 253_402_214_399_000_000;

pub const WHITESPACE: &[char] = &[' ', '\t', '\n', '\r'];

pub fn now(clock: libc::clockid_t) -> Usec {
    now_nsec(clock) / NSEC_PER_USEC
}

/// # Panics
///
/// If there is no such clock, like upstream's.
pub fn now_nsec(clock: libc::clockid_t) -> Nsec {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is valid for writes. The alarm clocks read like their base.
    let r = unsafe { libc::clock_gettime(map_clock_id(clock), &raw mut ts) };
    assert_eq!(r, 0, "clock_gettime({clock}) failed");
    timespec_load_nsec(&ts)
}

/// `CLOCK_*_ALARM` cannot be read everywhere, the clocks they build on can.
fn map_clock_id(c: libc::clockid_t) -> libc::clockid_t {
    match c {
        libc::CLOCK_BOOTTIME_ALARM => libc::CLOCK_BOOTTIME,
        libc::CLOCK_REALTIME_ALARM => libc::CLOCK_REALTIME,
        c => c,
    }
}

pub fn usec_add(a: Usec, b: Usec) -> Usec {
    a.saturating_add(b)
}

pub fn usec_sub_unsigned(timestamp: Usec, delta: Usec) -> Usec {
    if timestamp == USEC_INFINITY {
        return USEC_INFINITY;
    }
    timestamp.saturating_sub(delta)
}

pub fn usec_sub_signed(timestamp: Usec, delta: i64) -> Usec {
    if delta < 0 {
        usec_add(timestamp, delta.unsigned_abs())
    } else {
        usec_sub_unsigned(timestamp, delta as u64)
    }
}

pub fn timespec_load(ts: &libc::timespec) -> Usec {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return USEC_INFINITY;
    }
    (ts.tv_sec as u64)
        .checked_mul(USEC_PER_SEC)
        .and_then(|s| s.checked_add(ts.tv_nsec as u64 / NSEC_PER_USEC))
        .unwrap_or(USEC_INFINITY)
}

pub fn timespec_load_nsec(ts: &libc::timespec) -> Nsec {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return NSEC_INFINITY;
    }
    (ts.tv_sec as u64)
        .checked_mul(NSEC_PER_SEC)
        .and_then(|s| s.checked_add(ts.tv_nsec as u64))
        .unwrap_or(NSEC_INFINITY)
}

pub fn timespec_store(u: Usec) -> libc::timespec {
    if u == USEC_INFINITY {
        return libc::timespec {
            tv_sec: -1,
            tv_nsec: -1,
        };
    }
    libc::timespec {
        tv_sec: (u / USEC_PER_SEC) as libc::time_t,
        tv_nsec: ((u % USEC_PER_SEC) * NSEC_PER_USEC) as libc::c_long,
    }
}

pub fn timespec_store_nsec(n: Nsec) -> libc::timespec {
    if n == NSEC_INFINITY {
        return libc::timespec {
            tv_sec: -1,
            tv_nsec: -1,
        };
    }
    libc::timespec {
        tv_sec: (n / NSEC_PER_SEC) as libc::time_t,
        tv_nsec: (n % NSEC_PER_SEC) as libc::c_long,
    }
}

pub fn timeval_load(tv: &libc::timeval) -> Usec {
    if tv.tv_sec < 0 || tv.tv_usec < 0 {
        return USEC_INFINITY;
    }
    (tv.tv_sec as u64)
        .checked_mul(USEC_PER_SEC)
        .and_then(|s| s.checked_add(tv.tv_usec as u64))
        .unwrap_or(USEC_INFINITY)
}

/// Neither 0 nor infinity, upstream's `timestamp_is_set()`.
pub fn timestamp_is_set(t: Usec) -> bool {
    t > 0 && t != USEC_INFINITY
}

/// Moves a time given relative to one clock base onto another.
pub fn map_clock_usec_raw(from: Usec, from_base: Usec, to_base: Usec) -> Usec {
    if from >= from_base {
        usec_add(to_base, from - from_base)
    } else {
        usec_sub_unsigned(to_base, from_base - from)
    }
}

pub fn map_clock_usec(from: Usec, from_clock: libc::clockid_t, to_clock: libc::clockid_t) -> Usec {
    if map_clock_id(from_clock) == map_clock_id(to_clock) || from == USEC_INFINITY {
        return from;
    }
    map_clock_usec_raw(from, now(from_clock), now(to_clock))
}

/// Like [`map_clock_usec`], but keeps the unset value unset.
pub fn usec_shift_clock(x: Usec, from: libc::clockid_t, to: libc::clockid_t) -> Usec {
    if x == USEC_INFINITY {
        return USEC_INFINITY;
    }
    if map_clock_id(from) == map_clock_id(to) {
        return x;
    }
    let (a, b) = (now(from), now(to));
    if x > a {
        usec_add(b, usec_sub_unsigned(x, a))
    } else {
        usec_sub_unsigned(b, usec_sub_unsigned(a, x))
    }
}

/// One moment on the realtime and the monotonic clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DualTimestamp {
    pub realtime: Usec,
    pub monotonic: Usec,
}

impl DualTimestamp {
    pub const NULL: Self = Self {
        realtime: 0,
        monotonic: 0,
    };

    pub fn now() -> Self {
        Self {
            realtime: now(libc::CLOCK_REALTIME),
            monotonic: now(libc::CLOCK_MONOTONIC),
        }
    }

    pub fn is_set(&self) -> bool {
        timestamp_is_set(self.realtime) || timestamp_is_set(self.monotonic)
    }

    pub fn from_realtime(u: Usec) -> Self {
        if !timestamp_is_set(u) {
            return Self {
                realtime: u,
                monotonic: u,
            };
        }
        Self {
            realtime: u,
            monotonic: map_clock_usec(u, libc::CLOCK_REALTIME, libc::CLOCK_MONOTONIC),
        }
    }

    pub fn from_monotonic(u: Usec) -> Self {
        if u == USEC_INFINITY {
            return Self {
                realtime: u,
                monotonic: u,
            };
        }
        Self {
            realtime: map_clock_usec(u, libc::CLOCK_MONOTONIC, libc::CLOCK_REALTIME),
            monotonic: u,
        }
    }

    /// `u` is on `CLOCK_BOOTTIME`.
    pub fn from_boottime(u: Usec) -> Self {
        if u == USEC_INFINITY {
            return Self {
                realtime: u,
                monotonic: u,
            };
        }
        Self {
            realtime: map_clock_usec(u, libc::CLOCK_BOOTTIME, libc::CLOCK_REALTIME),
            monotonic: map_clock_usec(u, libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC),
        }
    }
}

/// One moment on the realtime, monotonic and boottime clocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TripleTimestamp {
    pub realtime: Usec,
    pub monotonic: Usec,
    pub boottime: Usec,
}

impl TripleTimestamp {
    pub fn now() -> Self {
        Self {
            realtime: now(libc::CLOCK_REALTIME),
            monotonic: now(libc::CLOCK_MONOTONIC),
            boottime: now(libc::CLOCK_BOOTTIME),
        }
    }

    pub fn from_realtime(u: Usec) -> Self {
        if !timestamp_is_set(u) {
            return Self {
                realtime: u,
                monotonic: u,
                boottime: u,
            };
        }
        let n = Self::now();
        Self {
            realtime: u,
            monotonic: map_clock_usec_raw(u, n.realtime, n.monotonic),
            boottime: map_clock_usec_raw(u, n.realtime, n.boottime),
        }
    }

    pub fn from_boottime(u: Usec) -> Self {
        if u == USEC_INFINITY {
            return Self {
                realtime: u,
                monotonic: u,
                boottime: u,
            };
        }
        let n = Self::now();
        Self {
            realtime: map_clock_usec_raw(u, n.boottime, n.realtime),
            monotonic: map_clock_usec_raw(u, n.boottime, n.monotonic),
            boottime: u,
        }
    }

    pub fn by_clock(&self, clock: libc::clockid_t) -> Usec {
        match clock {
            libc::CLOCK_REALTIME | libc::CLOCK_REALTIME_ALARM => self.realtime,
            libc::CLOCK_MONOTONIC => self.monotonic,
            libc::CLOCK_BOOTTIME | libc::CLOCK_BOOTTIME_ALARM => self.boottime,
            _ => USEC_INFINITY,
        }
    }

    pub fn dual(&self) -> DualTimestamp {
        DualTimestamp {
            realtime: self.realtime,
            monotonic: self.monotonic,
        }
    }
}

const TIMESPAN_TABLE: [(&str, Usec); 9] = [
    ("y", USEC_PER_YEAR),
    ("month", USEC_PER_MONTH),
    ("w", USEC_PER_WEEK),
    ("d", USEC_PER_DAY),
    ("h", USEC_PER_HOUR),
    ("min", USEC_PER_MINUTE),
    ("s", USEC_PER_SEC),
    ("ms", USEC_PER_MSEC),
    ("us", 1),
];

/// Renders a duration such that [`parse_sec`] reads it back. What is below
/// `accuracy` is dropped once something has been printed.
pub fn format_timespan(mut t: Usec, accuracy: Usec) -> String {
    if t == USEC_INFINITY {
        return "infinity".into();
    }
    if t == 0 {
        return "0".into();
    }

    let mut out = String::new();
    for (suffix, unit) in TIMESPAN_TABLE {
        if t == 0 || (t < accuracy && !out.is_empty()) {
            break;
        }
        if t < unit {
            continue;
        }

        let space = if out.is_empty() { "" } else { " " };
        let (a, mut b) = (t / unit, t % unit);

        if t < USEC_PER_MINUTE && b > 0 {
            let mut digits = unit.ilog10() as i32;
            let mut cc = accuracy;
            while cc > 1 {
                b /= 10;
                digits -= 1;
                cc /= 10;
            }
            if digits > 0 {
                out.push_str(&format!(
                    "{space}{a}.{b:0width$}{suffix}",
                    width = digits as usize
                ));
                break;
            }
            b = t % unit;
        }

        out.push_str(&format!("{space}{a}{suffix}"));
        t = b;
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimestampStyle {
    Pretty,
    Us,
    Utc,
    UsUtc,
    Unix,
    Date,
}

/// The time zone is read once, like in C: whoever changes it calls tzset().
pub fn localtime_or_gmtime_usec(t: Usec, utc: bool) -> Result<libc::tm> {
    let secs = (t / USEC_PER_SEC) as libc::time_t;
    // SAFETY: all zeroes is a valid `tm`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let r = if utc {
        // SAFETY: both pointers are valid for the call.
        unsafe { libc::gmtime_r(&raw const secs, &raw mut tm) }
    } else {
        // SAFETY: both pointers are valid for the call.
        unsafe { libc::localtime_r(&raw const secs, &raw mut tm) }
    };
    if r.is_null() {
        Err(Errno::EINVAL)
    } else {
        Ok(tm)
    }
}

pub fn mktime_or_timegm_usec(tm: &mut libc::tm, utc: bool) -> Result<Usec> {
    if tm.tm_year < 69 {
        return Err(Errno::ERANGE);
    }
    let t = if utc {
        // SAFETY: `tm` is valid for reads and writes.
        unsafe { libc::timegm(tm) }
    } else {
        // SAFETY: `tm` is valid for reads and writes.
        unsafe { libc::mktime(tm) }
    };
    if t < 0 {
        return Err(Errno::ERANGE);
    }
    (t as u64)
        .checked_mul(USEC_PER_SEC)
        .filter(|u| *u != USEC_INFINITY)
        .ok_or(Errno::ERANGE)
}

/// `None` for a timestamp that is not set.
pub fn format_timestamp_style(t: Usec, style: TimestampStyle) -> Option<String> {
    if !timestamp_is_set(t) {
        return None;
    }
    if style == TimestampStyle::Unix {
        return Some(format!("@{}", t / USEC_PER_SEC));
    }
    if t > USEC_TIMESTAMP_FORMATTABLE_MAX {
        return Some(
            match style {
                TimestampStyle::Pretty | TimestampStyle::Unix => "--- XXXX-XX-XX XX:XX:XX",
                TimestampStyle::Us => "--- XXXX-XX-XX XX:XX:XX.XXXXXX",
                TimestampStyle::Utc => "--- XXXX-XX-XX XX:XX:XX UTC",
                TimestampStyle::UsUtc => "--- XXXX-XX-XX XX:XX:XX.XXXXXX UTC",
                TimestampStyle::Date => "--- XXXX-XX-XX",
            }
            .into(),
        );
    }

    let utc = matches!(
        style,
        TimestampStyle::Utc | TimestampStyle::UsUtc | TimestampStyle::Date
    );
    let tm = localtime_or_gmtime_usec(t, utc).ok()?;
    let weekday = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][tm.tm_wday as usize];
    let mut out = format!(
        "{weekday} {:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    );
    if style == TimestampStyle::Date {
        return Some(out);
    }
    out.push_str(&format!(
        " {:02}:{:02}:{:02}",
        tm.tm_hour, tm.tm_min, tm.tm_sec
    ));
    if matches!(style, TimestampStyle::Us | TimestampStyle::UsUtc) {
        out.push_str(&format!(".{:06}", t % USEC_PER_SEC));
    }
    if utc {
        out.push_str(" UTC");
    } else if !tm.tm_zone.is_null() {
        // SAFETY: set by localtime_r() to a NUL-terminated string that lives
        // until the next tzset(), and copied right away.
        let zone = unsafe { CStr::from_ptr(tm.tm_zone) }.to_string_lossy();
        if !zone.is_empty() {
            out.push(' ');
            out.push_str(&zone);
        }
    }
    Some(out)
}

pub fn format_timestamp(t: Usec) -> Option<String> {
    format_timestamp_style(t, TimestampStyle::Pretty)
}

pub fn format_timestamp_relative_full(
    t: Usec,
    clock: libc::clockid_t,
    implicit_left: bool,
) -> Option<String> {
    if !timestamp_is_set(t) {
        return None;
    }
    let n = now(clock);
    let (d, s) = if n > t {
        (n - t, " ago")
    } else {
        (t - n, if implicit_left { "" } else { " left" })
    };
    let pair = |big: Usec, big_name: &str, small: Usec, small_name: &str| {
        let (a, b) = (d / big, (d % big) / small);
        let plural = |n: u64| if n == 1 { "" } else { "s" };
        format!(
            "{a} {big_name}{} {b} {small_name}{}{s}",
            plural(a),
            plural(b)
        )
    };
    Some(if d >= USEC_PER_YEAR {
        pair(USEC_PER_YEAR, "year", USEC_PER_MONTH, "month")
    } else if d >= USEC_PER_MONTH {
        pair(USEC_PER_MONTH, "month", USEC_PER_DAY, "day")
    } else if d >= USEC_PER_WEEK {
        pair(USEC_PER_WEEK, "week", USEC_PER_DAY, "day")
    } else if d >= 2 * USEC_PER_DAY {
        format!("{} days{s}", d / USEC_PER_DAY)
    } else if d >= 25 * USEC_PER_HOUR {
        format!("1 day {}h{s}", (d - USEC_PER_DAY) / USEC_PER_HOUR)
    } else if d >= 6 * USEC_PER_HOUR {
        format!("{}h{s}", d / USEC_PER_HOUR)
    } else if d >= USEC_PER_HOUR {
        format!(
            "{}h {}min{s}",
            d / USEC_PER_HOUR,
            (d % USEC_PER_HOUR) / USEC_PER_MINUTE
        )
    } else if d >= 5 * USEC_PER_MINUTE {
        format!("{}min{s}", d / USEC_PER_MINUTE)
    } else if d >= USEC_PER_MINUTE {
        format!(
            "{}min {}s{s}",
            d / USEC_PER_MINUTE,
            (d % USEC_PER_MINUTE) / USEC_PER_SEC
        )
    } else if d >= USEC_PER_SEC {
        format!("{}s{s}", d / USEC_PER_SEC)
    } else if d >= USEC_PER_MSEC {
        format!("{}ms{s}", d / USEC_PER_MSEC)
    } else if d > 0 {
        format!("{d}us{s}")
    } else {
        "now".into()
    })
}

pub fn format_timestamp_relative(t: Usec) -> Option<String> {
    format_timestamp_relative_full(t, libc::CLOCK_REALTIME, false)
}

// In matching order: a prefix of another entry has to come after it.
const USEC_MULTIPLIERS: &[(&str, u64)] = &[
    ("seconds", USEC_PER_SEC),
    ("second", USEC_PER_SEC),
    ("sec", USEC_PER_SEC),
    ("s", USEC_PER_SEC),
    ("minutes", USEC_PER_MINUTE),
    ("minute", USEC_PER_MINUTE),
    ("min", USEC_PER_MINUTE),
    ("months", USEC_PER_MONTH),
    ("month", USEC_PER_MONTH),
    ("M", USEC_PER_MONTH),
    ("msec", USEC_PER_MSEC),
    ("ms", USEC_PER_MSEC),
    ("m", USEC_PER_MINUTE),
    ("hours", USEC_PER_HOUR),
    ("hour", USEC_PER_HOUR),
    ("hr", USEC_PER_HOUR),
    ("h", USEC_PER_HOUR),
    ("days", USEC_PER_DAY),
    ("day", USEC_PER_DAY),
    ("d", USEC_PER_DAY),
    ("weeks", USEC_PER_WEEK),
    ("week", USEC_PER_WEEK),
    ("w", USEC_PER_WEEK),
    ("years", USEC_PER_YEAR),
    ("year", USEC_PER_YEAR),
    ("y", USEC_PER_YEAR),
    ("usec", 1),
    ("us", 1),
    ("μs", 1), // U+03BC, the Greek letter
    ("µs", 1), // U+00B5, the micro sign
];

/// The parser behind `parse_time()` and `parse_nsec()`, which differ in the
/// resolution only. `scale` is what a microsecond counts for.
fn parse_time_scaled(t: &str, default_unit: u64, scale: u64, extra: &[(&str, u64)]) -> Result<u64> {
    let mut p = t.trim_start_matches(WHITESPACE);
    if let Some(rest) = p.strip_prefix("infinity") {
        return if rest.trim_start_matches(WHITESPACE).is_empty() {
            Ok(u64::MAX)
        } else {
            Err(Errno::EINVAL)
        };
    }

    let mut total = 0u64;
    let mut something = false;
    let add = |total: u64, k: u64| {
        total
            .checked_add(k)
            .filter(|v| *v != u64::MAX)
            .ok_or(Errno::ERANGE)
    };
    loop {
        p = p.trim_start_matches(WHITESPACE);
        if p.is_empty() {
            return if something {
                Ok(total)
            } else {
                Err(Errno::EINVAL)
            };
        }
        if p.starts_with('-') {
            return Err(Errno::ERANGE);
        }

        let signless = p.strip_prefix('+').unwrap_or(p);
        let digits = signless.bytes().take_while(u8::is_ascii_digit).count();
        let integer = &signless[..digits];
        // strtoll() consumes nothing, sign included, when there are no digits.
        let rest = if digits == 0 { p } else { &signless[digits..] };
        let value = if digits == 0 {
            0
        } else {
            integer.parse::<i64>().map_err(|_e| Errno::ERANGE)? as u64
        };

        let (fraction, after) = match rest.strip_prefix('.') {
            Some(f) => {
                let n = f.bytes().take_while(u8::is_ascii_digit).count();
                (Some(&f[..n]), &f[n..])
            }
            None if digits == 0 => return Err(Errno::EINVAL),
            None => (None, rest),
        };

        let s = after.trim_start_matches(WHITESPACE);
        let (multiplier, s) = USEC_MULTIPLIERS
            .iter()
            .map(|(n, u)| (*n, u * scale))
            .chain(extra.iter().copied())
            .find_map(|(name, unit)| s.strip_prefix(name).map(|r| (unit, r)))
            .unwrap_or((default_unit, s));
        if s.len() == after.len() && !s.is_empty() {
            return Err(Errno::EINVAL);
        }
        p = s;

        let k = value
            .checked_mul(multiplier)
            .filter(|k| *k < u64::MAX - multiplier)
            .ok_or(Errno::ERANGE)?;
        total = add(total, k)?;
        something = true;

        if let Some(fraction) = fraction {
            if fraction.is_empty() {
                return Err(Errno::EINVAL);
            }
            let mut m = multiplier / 10;
            for b in fraction.bytes() {
                total = add(total, u64::from(b - b'0') * m)?;
                m /= 10;
            }
        }
    }
}

pub fn parse_time(t: &str, default_unit: Usec) -> Result<Usec> {
    parse_time_scaled(t, default_unit, 1, &[])
}

pub fn parse_sec(t: &str) -> Result<Usec> {
    parse_time(t, USEC_PER_SEC)
}

/// Like [`parse_sec`], where 0 means that there is no limit.
pub fn parse_sec_fix_0(t: &str) -> Result<Usec> {
    parse_sec(t).map(|u| if u == 0 { USEC_INFINITY } else { u })
}

/// Like [`parse_sec`], where the empty string means that there is no limit.
pub fn parse_sec_def_infinity(t: &str) -> Result<Usec> {
    if t.trim_start_matches(WHITESPACE).is_empty() {
        Ok(USEC_INFINITY)
    } else {
        parse_sec(t)
    }
}

pub fn parse_nsec(t: &str) -> Result<Nsec> {
    parse_time_scaled(t, 1, NSEC_PER_USEC, &[("nsec", 1), ("ns", 1)])
}

/// Seconds east of UTC, from `+09`, `+0900` or `-03:30`.
pub fn parse_gmtoff(t: &str) -> Result<i64> {
    let mut tm = zero_tm();
    match strptime(t, c"%z", &mut tm) {
        Some("") => Ok(tm.tm_gmtoff),
        _ => Err(Errno::EINVAL),
    }
}

fn zero_tm() -> libc::tm {
    // SAFETY: plain integers and a pointer that may be null.
    unsafe { std::mem::zeroed() }
}

/// Returns the part of `s` that was not consumed.
pub fn strptime<'a>(s: &'a str, format: &CStr, tm: &mut libc::tm) -> Option<&'a str> {
    let c = CString::new(s).ok()?;
    // SAFETY: both strings are NUL-terminated and `tm` is valid.
    let end = unsafe { libc::strptime(c.as_ptr(), format.as_ptr(), tm) };
    if end.is_null() {
        return None;
    }
    // SAFETY: strptime() returns a pointer into the string it was given.
    let consumed = unsafe { end.offset_from(c.as_ptr()) } as usize;
    s.get(consumed..)
}

const DAY_NR: [(&str, i32); 14] = [
    ("Sunday", 0),
    ("Sun", 0),
    ("Monday", 1),
    ("Mon", 1),
    ("Tuesday", 2),
    ("Tue", 2),
    ("Wednesday", 3),
    ("Wed", 3),
    ("Thursday", 4),
    ("Thu", 4),
    ("Friday", 5),
    ("Fri", 5),
    ("Saturday", 6),
    ("Sat", 6),
];

/// Which clock fields a format leaves for the caller to reset.
#[derive(Clone, Copy, PartialEq)]
enum Precision {
    Fraction,
    Minutes,
    Days,
}

const FORMATS: [(&CStr, Precision); 11] = [
    (c"%y-%m-%d %H:%M:%S", Precision::Fraction),
    (c"%Y-%m-%d %H:%M:%S", Precision::Fraction),
    (c"%Y-%m-%dT%H:%M:%S", Precision::Fraction),
    (c"%b %d %H:%M:%S", Precision::Fraction),
    (c"%y-%m-%d %H:%M", Precision::Minutes),
    (c"%Y-%m-%d %H:%M", Precision::Minutes),
    (c"%Y-%m-%dT%H:%M", Precision::Minutes),
    (c"%y-%m-%d", Precision::Days),
    (c"%Y-%m-%d", Precision::Days),
    (c"%H:%M:%S", Precision::Fraction),
    (c"%H:%M", Precision::Minutes),
];

/// `.123` as microseconds: up to six digits count, more are accepted.
fn parse_fraction(s: &str) -> Result<Usec> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Errno::EINVAL);
    }
    let mut digits = s.bytes().map(|b| u64::from(b - b'0'));
    let mut value = (0..6).fold(0, |v, _| v * 10 + digits.next().unwrap_or(0));
    if digits.next().is_some_and(|d| d >= 5) {
        value += 1;
    }
    Ok(value)
}

/// `with_tz`: a time zone was cut off the end of `t`.
fn parse_timestamp_impl(
    mut t: &str,
    with_tz: bool,
    utc: bool,
    isdst: i32,
    gmtoff: i64,
) -> Result<Usec> {
    if with_tz && t.is_empty() {
        return Err(Errno::EINVAL);
    }
    if utc {
        if gmtoff.unsigned_abs() * USEC_PER_SEC > USEC_PER_DAY {
            return Err(Errno::EINVAL);
        }
    } else if gmtoff != 0 {
        return Err(Errno::EINVAL);
    }

    if let (false, Some(rest)) = (with_tz, t.strip_prefix('@')) {
        return parse_sec(rest);
    }

    let finish = |usec: Usec, plus: Usec, minus: Usec| {
        let usec = usec_add(usec, plus);
        if usec < minus {
            return Err(Errno::EINVAL);
        }
        let usec = usec_sub_unsigned(usec, minus);
        if usec > USEC_TIMESTAMP_FORMATTABLE_MAX {
            Err(Errno::EINVAL)
        } else {
            Ok(usec)
        }
    };

    let usec = now(libc::CLOCK_REALTIME);
    if !with_tz {
        if t == "now" {
            return finish(usec, 0, 0);
        }
        if let Some(rest) = t.strip_prefix('+').or_else(|| t.strip_suffix(" left")) {
            return finish(usec, parse_sec(rest)?, 0);
        }
        if let Some(rest) = t.strip_prefix('-').or_else(|| t.strip_suffix(" ago")) {
            return finish(usec, 0, parse_sec(rest)?);
        }
    }

    let mut tm = localtime_or_gmtime_usec(usec, utc)?;
    tm.tm_isdst = isdst;
    let midnight = |tm: &mut libc::tm| (tm.tm_hour, tm.tm_min, tm.tm_sec) = (0, 0, 0);

    let mut weekday = None;
    let mut fractional = 0;
    match t {
        "today" => midnight(&mut tm),
        "yesterday" => {
            tm.tm_mday -= 1;
            midnight(&mut tm);
        }
        "tomorrow" => {
            tm.tm_mday += 1;
            midnight(&mut tm);
        }
        _ => {
            for (name, nr) in DAY_NR {
                if let Some(prefix) = t.get(..name.len())
                    && prefix.eq_ignore_ascii_case(name)
                    && t[name.len()..].starts_with(' ')
                {
                    weekday = Some(nr);
                    t = &t[name.len() + 1..];
                    break;
                }
            }

            let copy = tm;
            let mut matched = false;
            for (format, precision) in FORMATS {
                tm = copy;
                match strptime(t, format, &mut tm) {
                    Some("") => {
                        match precision {
                            Precision::Fraction => {}
                            Precision::Minutes => tm.tm_sec = 0,
                            Precision::Days => midnight(&mut tm),
                        }
                        matched = true;
                    }
                    Some(rest) if precision == Precision::Fraction && rest.starts_with('.') => {
                        fractional = parse_fraction(&rest[1..])?;
                        matched = true;
                    }
                    _ => continue,
                }
                break;
            }
            if !matched {
                return Err(Errno::EINVAL);
            }
        }
    }

    if weekday.is_some_and(|w| w != tm.tm_wday) {
        return Err(Errno::EINVAL);
    }

    let (mut plus, mut minus) = (0, 0);
    if gmtoff < 0 {
        plus = gmtoff.unsigned_abs() * USEC_PER_SEC;
        // The last day of 1969 may still name a time after the epoch, but has
        // no representation in UTC. Compute with the following day instead.
        if (tm.tm_year, tm.tm_mon, tm.tm_mday) == (69, 11, 31) {
            (tm.tm_year, tm.tm_mon, tm.tm_mday) = (70, 0, 1);
            (tm.tm_wday, tm.tm_yday) = (4, 0);
            minus = USEC_PER_DAY;
        }
    } else {
        minus = gmtoff as u64 * USEC_PER_SEC;
    }

    let usec = mktime_or_timegm_usec(&mut tm, utc)?;
    finish(usec_add(usec, fractional), plus, minus)
}

unsafe extern "C" {
    #[link_name = "tzname"]
    static mut TZNAME: [*const libc::c_char; 2];
    fn tzset();
}

/// Abbreviation of the local time zone, outside of or in daylight saving time.
pub fn get_tzname(dst: bool) -> Option<String> {
    // SAFETY: setting $TZ from another thread is excluded by callers.
    unsafe { tzset() };
    // SAFETY: only tzset() changes the array, and callers exclude that as well.
    let p = unsafe { TZNAME[usize::from(dst)] };
    if p.is_null() {
        return None;
    }
    // SAFETY: tzset() lets both entries point to terminated strings that live until it is called
    // again.
    let name = unsafe { CStr::from_ptr(p) }.to_string_lossy();
    Some(name.into_owned()).filter(|s| !s.is_empty())
}

pub fn timezone_is_valid(name: &str) -> bool {
    verify_timezone(name, libc::LOG_DEBUG).is_ok()
}

/// Runs `f` with `$TZ` set to `tz`, the process being single-threaded. Not through the standard
/// library: a child forked meanwhile could never get past its lock on the environment.
pub(crate) fn with_timezone<T>(tz: &str, f: impl FnOnce() -> T) -> T {
    use crate::env_util::{getenv, set_unset_env};
    let saved = getenv("TZ");
    let set = |tz: Option<&str>| {
        let _ = set_unset_env("TZ", tz, true);
        // SAFETY: the callers of the timestamp parser do not run it concurrently
        // with other users of the environment.
        unsafe { tzset() };
    };
    set(Some(tz));
    let r = f();
    set(saved.as_deref());
    r
}

/// Parses everything systemd.time(7) documents as a timestamp.
pub fn parse_timestamp(t: &str) -> Result<Usec> {
    if t.len() > 2
        && let Some(rest) = t.strip_suffix('Z')
        && let Ok(u) = parse_timestamp_impl(rest, true, true, -1, 0)
    {
        return Ok(u);
    }

    if t.len() > 7
        && t.is_char_boundary(t.len() - 6)
        && !t[..t.len() - 6].ends_with(' ')
        && t[t.len() - 6..].starts_with(['+', '-'])
        && let Ok(gmtoff) = parse_gmtoff(&t[t.len() - 6..])
    {
        return parse_timestamp_impl(&t[..t.len() - 6], true, true, -1, gmtoff);
    }

    let Some((head, tz)) = t.rsplit_once(' ') else {
        return parse_timestamp_impl(t, false, false, -1, 0);
    };
    if tz == "UTC" {
        return parse_timestamp_impl(head, true, true, -1, 0);
    }
    if let Ok(gmtoff) = parse_gmtoff(tz) {
        return parse_timestamp_impl(head, true, true, -1, gmtoff);
    }
    // Before the time zone files: the zone's own abbreviation may also be the
    // name of a file, which does not follow a change of the local time zone.
    for dst in [false, true] {
        if get_tzname(dst).as_deref() == Some(tz) {
            return parse_timestamp_impl(head, true, false, i32::from(dst), 0);
        }
    }
    if timezone_is_valid(tz) {
        return with_timezone(tz, || parse_timestamp_impl(head, true, false, -1, 0));
    }
    parse_timestamp_impl(t, false, false, -1, 0)
}

/// Permits `burst` events per `interval`, upstream's `RateLimit`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RateLimit {
    pub interval: Usec,
    pub burst: u32,
    pub num: u32,
    pub begin: Usec,
}

impl RateLimit {
    pub const OFF: Self = Self::new(USEC_INFINITY, u32::MAX);

    pub const fn new(interval: Usec, burst: u32) -> Self {
        Self {
            interval,
            burst,
            num: 0,
            begin: 0,
        }
    }

    pub fn configured(&self) -> bool {
        self.interval > 0 && self.burst > 0
    }

    pub fn reset(&mut self) {
        (self.num, self.begin) = (0, 0);
    }

    /// Counts an event, and tells whether it is within the limit.
    pub fn below(&mut self) -> bool {
        if !self.configured() {
            return true;
        }
        let ts = now(libc::CLOCK_BOOTTIME);
        if self.begin == 0 || usec_sub_unsigned(ts, self.begin) > self.interval {
            self.begin = ts;
            self.num = 1;
            return true;
        }
        if self.num == u32::MAX {
            return false;
        }
        self.num += 1;
        self.num <= self.burst
    }

    /// How many events were dropped since the interval began.
    pub fn num_dropped(&self) -> u32 {
        if self.num == u32::MAX {
            u32::MAX
        } else {
            self.num.saturating_sub(self.burst)
        }
    }

    pub fn end(&self) -> Usec {
        if self.begin == 0 {
            0
        } else {
            usec_add(self.begin, self.interval)
        }
    }

    pub fn left(&self) -> Usec {
        if self.begin == 0 {
            0
        } else {
            usec_sub_unsigned(self.end(), now(libc::CLOCK_BOOTTIME))
        }
    }
}

pub const MSEC_PER_SEC: u64 = 1000;
pub const NSEC_PER_MINUTE: Nsec = 60 * NSEC_PER_SEC;
pub const NSEC_PER_HOUR: Nsec = 60 * NSEC_PER_MINUTE;
pub const NSEC_PER_DAY: Nsec = 24 * NSEC_PER_HOUR;
pub const NSEC_PER_WEEK: Nsec = 7 * NSEC_PER_DAY;
pub const NSEC_PER_MONTH: Nsec = 2_629_800 * NSEC_PER_SEC;
pub const NSEC_PER_YEAR: Nsec = 31_557_600 * NSEC_PER_SEC;

pub const TIME_T_MAX: libc::time_t = libc::time_t::MAX;

/// Makes utimensat() leave a timestamp alone.
pub const TIMESPEC_OMIT: libc::timespec = libc::timespec {
    tv_sec: 0,
    tv_nsec: libc::UTIME_OMIT,
};

impl DualTimestamp {
    pub const INFINITY: Self = Self {
        realtime: USEC_INFINITY,
        monotonic: USEC_INFINITY,
    };
}

impl TripleTimestamp {
    pub const NULL: Self = Self {
        realtime: 0,
        monotonic: 0,
        boottime: 0,
    };

    pub fn is_set(&self) -> bool {
        timestamp_is_set(self.realtime)
            || timestamp_is_set(self.monotonic)
            || timestamp_is_set(self.boottime)
    }
}

pub fn timeval_store(u: Usec) -> libc::timeval {
    if u == USEC_INFINITY || u / USEC_PER_SEC > TIME_T_MAX as u64 {
        return libc::timeval {
            tv_sec: -1,
            tv_usec: -1,
        };
    }
    libc::timeval {
        tv_sec: (u / USEC_PER_SEC) as _,
        tv_usec: (u % USEC_PER_SEC) as _,
    }
}

pub fn format_timestamp_relative_monotonic(t: Usec) -> Option<String> {
    format_timestamp_relative_full(t, libc::CLOCK_MONOTONIC, false)
}

/// `None` for the style that only code can ask for.
pub fn timestamp_style_to_string(style: TimestampStyle) -> Option<&'static str> {
    match style {
        TimestampStyle::Pretty => Some("pretty"),
        TimestampStyle::Us => Some("us"),
        TimestampStyle::Utc => Some("utc"),
        TimestampStyle::UsUtc => Some("us+utc"),
        TimestampStyle::Unix => Some("unix"),
        TimestampStyle::Date => None,
    }
}

/// Accepts the micro sign and the Greek letter for the "u".
pub fn timestamp_style_from_string(s: &str) -> Option<TimestampStyle> {
    match s {
        "pretty" => Some(TimestampStyle::Pretty),
        "us" | "\u{b5}s" | "\u{3bc}s" => Some(TimestampStyle::Us),
        "utc" => Some(TimestampStyle::Utc),
        "us+utc" | "\u{b5}s+utc" | "\u{3bc}s+utc" => Some(TimestampStyle::UsUtc),
        "unix" => Some(TimestampStyle::Unix),
        _ => None,
    }
}

/// The second field of the lines of a table that `pick` selects by the first one, if valid.
fn read_timezones(path: &str, pick: impl Fn([&str; 3]) -> Option<&str>) -> Result<Vec<String>> {
    let text = std::fs::read(path).map_err(|e| crate::errno::errno_of(&e))?;
    let mut zones = Vec::new();
    for line in String::from_utf8_lossy(&text).lines() {
        let mut words = line.split_ascii_whitespace();
        let mut next = || words.next().unwrap_or_default();
        if let Some(tz) = pick([next(), next(), next()])
            && timezone_is_valid(tz)
        {
            zones.push(tz.to_owned());
        }
    }
    Ok(zones)
}

/// The names of all installed time zones, sorted, always including UTC.
pub fn get_timezones() -> Result<Vec<String>> {
    // "Zone NAME ..." and "Link TARGET NAME", see zic(8).
    let mut r = read_timezones(
        const_concat!(ZONEINFO_DIR, "/tzdata.zi"),
        |[kind, f1, f2]| match kind.bytes().next()? {
            b'Z' | b'z' => Some(f1),
            b'L' | b'l' => Some(f2),
            _ => None,
        },
    );
    if let Err(e @ Errno::ENOENT) = r {
        crate::log_debug_errno!(
            e,
            "Could not get timezone data from tzdata.zi, using zone1970.tab"
        );
        // "COUNTRIES COORDINATES NAME [COMMENTS]"
        r = read_timezones(
            const_concat!(ZONEINFO_DIR, "/zone1970.tab"),
            |[cc, _, tz]| (!cc.starts_with('#')).then_some(tz),
        );
        if let Err(e @ Errno::ENOENT) = r {
            crate::log_debug_errno!(
                e,
                "Could not get timezone data from zone1970.tab, using UTC"
            );
            r = Ok(Vec::new());
        }
    }
    let mut zones = r?;
    zones.push("UTC".into());
    zones.sort_unstable();
    zones.dedup();
    Ok(zones)
}

/// Whether this names a time zone file below `/usr/share/zoneinfo`; if not, why. "UTC" is always
/// accepted, since it is the fallback when no time zones are installed.
pub fn verify_timezone(name: &str, log_level: i32) -> Result {
    if name == "UTC" {
        return Ok(());
    }
    let valid_chars = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_+/".contains(&b));
    if name.is_empty()
        || !valid_chars
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
    {
        return Err(Errno::EINVAL);
    }
    if name.len() >= libc::PATH_MAX as usize {
        return Err(Errno::ENAMETOOLONG);
    }

    let t = format!("{ZONEINFO_DIR}/{name}");
    let errno_of = |e: std::io::Error| crate::errno::errno_of(&e);
    let mut f = std::fs::File::open(&t).map_err(|e| {
        crate::log_full_errno!(log_level, errno_of(e), "Failed to open timezone file '{t}'")
    })?;
    let kind = f.metadata().map_err(errno_of).map(|m| m.file_type());
    let regular = kind.and_then(|k| match k {
        k if k.is_dir() => Err(Errno::EISDIR),
        k if k.is_file() => Ok(()),
        _ => Err(Errno::EBADFD),
    });
    regular.map_err(|e| {
        crate::log_full_errno!(log_level, e, "Timezone file '{t}' is not a regular file")
    })?;
    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut f, &mut magic).map_err(|e| {
        crate::log_full_errno!(
            log_level,
            errno_of(e),
            "Failed to read from timezone file '{t}'"
        )
    })?;
    if &magic != b"TZif" {
        crate::log_full!(log_level, "Timezone file '{t}' has wrong magic bytes");
        return Err(Errno::EBADMSG);
    }
    Ok(())
}

pub fn clock_supported(clock: libc::clockid_t) -> bool {
    match clock {
        libc::CLOCK_MONOTONIC | libc::CLOCK_REALTIME | libc::CLOCK_BOOTTIME => true,
        _ => {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `ts` is valid for writes.
            unsafe { libc::clock_gettime(clock, &raw mut ts) >= 0 }
        }
    }
}

pub fn etc_localtime() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        crate::env_util::secure_getenv("SYSTEMD_ETC_LOCALTIME")
            .unwrap_or_else(|| "/etc/localtime".into())
    })
}

/// The system's time zone. `EINVAL` if /etc/localtime is not a symlink to a valid one.
pub fn get_timezone() -> Result<String> {
    let t = match nix::fcntl::readlink(etc_localtime()) {
        Ok(t) => t.into_string().map_err(|_t| Errno::EINVAL)?,
        // Like glibc does.
        Err(Errno::ENOENT) => return Ok("UTC".into()),
        Err(e) => return Err(e),
    };
    crate::path_util::path_startswith_set(
        &t,
        &[
            const_concat!(ZONEINFO_DIR, "/"),
            const_concat!("..", ZONEINFO_DIR, "/"),
        ],
    )
    .filter(|e| timezone_is_valid(e))
    .map(str::to_owned)
    .ok_or(Errno::EINVAL)
}

pub fn get_timezone_prefer_env() -> Result<String> {
    if let Some(e) = crate::env_util::getenv("TZ")
        && let Some(e) = e.strip_prefix(':')
        && timezone_is_valid(e)
    {
        return Ok(e.into());
    }
    get_timezone()
}

/// # Panics
///
/// If the C library does not know, which upstream asserts too.
pub fn sysconf_clock_ticks_cached() -> u64 {
    static HZ: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HZ.get_or_init(|| {
        // SAFETY: no pointers involved.
        let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        assert!(t > 0, "sysconf(_SC_CLK_TCK) returned {t}");
        t as u64
    })
}

pub fn usec_to_jiffies(u: Usec) -> u32 {
    u.div_ceil(USEC_PER_SEC / sysconf_clock_ticks_cached()) as u32
}

pub fn jiffies_to_usec(j: u32) -> Usec {
    (u64::from(j) * USEC_PER_SEC).div_ceil(sysconf_clock_ticks_cached())
}

pub fn in_utc_timezone() -> bool {
    unsafe extern "C" {
        #[link_name = "timezone"]
        static TIMEZONE: libc::c_long;
        #[link_name = "daylight"]
        static DAYLIGHT: libc::c_int;
    }
    // SAFETY: tzset() sets both. Setting $TZ from another thread is excluded by callers.
    unsafe {
        tzset();
        TIMEZONE == 0 && DAYLIGHT == 0
    }
}

/// Sleeps by the monotonic clock, for the full time even if signals arrive, except for
/// `USEC_INFINITY`, which any signal ends with `EINTR`.
pub fn usleep_safe(usec: Usec) -> Result {
    if usec == 0 {
        return Ok(());
    }
    if usec == USEC_INFINITY {
        // SAFETY: no pointers involved.
        return Errno::result(unsafe { libc::pause() }).map(drop);
    }
    let mut t = timespec_store(usec);
    loop {
        let mut remaining = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: both pointers are valid for the call. The function returns the error.
        match unsafe {
            libc::clock_nanosleep(libc::CLOCK_MONOTONIC, 0, &raw const t, &raw mut remaining)
        } {
            0 => return Ok(()),
            libc::EINTR => t = remaining,
            r => return Err(Errno::from_raw(r)),
        }
    }
}

/// A timer that becomes readable, with `ECANCELED`, when the realtime clock jumps.
pub fn time_change_fd() -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // SAFETY: no pointers involved.
    let fd = Errno::result(unsafe {
        libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
    })?;
    // SAFETY: the descriptor was just opened and belongs to nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };

    let set = |tv_sec: libc::time_t| {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let its = libc::itimerspec {
            it_interval: zero,
            it_value: libc::timespec { tv_sec, ..zero },
        };
        let flags = libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET;
        // SAFETY: `its` is valid for reads.
        Errno::result(unsafe {
            libc::timerfd_settime(fd.as_raw_fd(), flags, &raw const its, std::ptr::null_mut())
        })
    };
    // Some 32-bit kernels do not support 64-bit times.
    set(TIME_T_MAX).or_else(|e| {
        if usize::BITS < 64 {
            set(i32::MAX as _)
        } else {
            Err(e)
        }
    })?;
    Ok(fd)
}

/// `BIRTH_DATE_UNSET`: a `tm` with nothing in it but a year that does not exist.
pub fn birth_date_unset() -> libc::tm {
    // SAFETY: all zeroes is a valid `tm`.
    libc::tm {
        tm_year: i32::MIN,
        ..unsafe { std::mem::zeroed() }
    }
}

pub fn birth_date_is_set(tm: &libc::tm) -> bool {
    tm.tm_year != i32::MIN
}

/// Parses YYYY-MM-DD. The first result is midnight UTC, or `USEC_INFINITY` if dates before 1970 are
/// allowed. Of the second one only year, month and day are set.
pub fn parse_calendar_date_full(s: &str, allow_pre_epoch: bool) -> Result<(Usec, libc::tm)> {
    // SAFETY: all zeroes is a valid `tm`.
    let mut parsed: libc::tm = unsafe { std::mem::zeroed() };
    if strptime(s, c"%Y-%m-%d", &mut parsed) != Some("") {
        return Err(Errno::EINVAL);
    }

    let mut copy = parsed;
    let usec = if allow_pre_epoch {
        // -1 is a valid result too, but then the day of the week is set.
        copy.tm_wday = -1;
        // SAFETY: `copy` is valid for reads and writes.
        if unsafe { libc::timegm(&raw mut copy) } == -1 && copy.tm_wday == -1 {
            return Err(Errno::EINVAL);
        }
        USEC_INFINITY
    } else {
        mktime_or_timegm_usec(&mut copy, true)?
    };

    // Refuse what had to be normalized, e.g. February 30.
    if (copy.tm_mday, copy.tm_mon, copy.tm_year) != (parsed.tm_mday, parsed.tm_mon, parsed.tm_year)
    {
        return Err(Errno::EINVAL);
    }
    let tm = libc::tm {
        tm_mday: parsed.tm_mday,
        tm_mon: parsed.tm_mon,
        tm_year: parsed.tm_year,
        ..birth_date_unset()
    };
    Ok((usec, tm))
}

pub fn parse_calendar_date(s: &str) -> Result<Usec> {
    parse_calendar_date_full(s, false).map(|(usec, _)| usec)
}

pub fn parse_birth_date(s: &str) -> Result<libc::tm> {
    parse_calendar_date_full(s, true).map(|(_, tm)| tm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timespans_are_formatted_like_upstream() {
        for (usec, expected) in [
            (0, "0"),
            (USEC_INFINITY, "infinity"),
            (100_000, "100ms"),
            (USEC_PER_SEC, "1s"),
            (1_500_000, "1.500000s"),
            (1_234, "1.234ms"),
            (90 * USEC_PER_SEC, "1min 30s"),
            (USEC_PER_MINUTE + 1, "1min 1us"),
            (USEC_PER_DAY, "1d"),
        ] {
            assert_eq!(format_timespan(usec, 0), expected);
        }
        assert_eq!(format_timespan(1_234_567, 1000), "1.234s");
        assert_eq!(format_timespan(1_234_567, USEC_PER_SEC), "1s");
        assert_eq!(format_timespan(USEC_PER_MINUTE + 500, USEC_PER_SEC), "1min");
    }

    // From upstream's test-time-util.c.
    #[test]
    fn durations_are_parsed_like_upstream() {
        for (text, expected) in [
            ("5s", Ok(5 * USEC_PER_SEC)),
            ("5s500ms", Ok(5 * USEC_PER_SEC + 500 * USEC_PER_MSEC)),
            (" 5s 500ms  ", Ok(5 * USEC_PER_SEC + 500 * USEC_PER_MSEC)),
            (" 5.5s  ", Ok(5 * USEC_PER_SEC + 500 * USEC_PER_MSEC)),
            (
                " 5.5s 0.5ms ",
                Ok(5 * USEC_PER_SEC + 500 * USEC_PER_MSEC + 500),
            ),
            (" .22s ", Ok(220 * USEC_PER_MSEC)),
            (" .50y ", Ok(USEC_PER_YEAR / 2)),
            ("2.5", Ok(2_500_000)),
            (".7", Ok(700 * USEC_PER_MSEC)),
            ("23us", Ok(23)),
            ("23µs", Ok(23)),
            ("infinity", Ok(USEC_INFINITY)),
            (" infinity ", Ok(USEC_INFINITY)),
            ("+3.1s", Ok(3100 * USEC_PER_MSEC)),
            ("3.1s.2", Ok(3300 * USEC_PER_MSEC)),
            ("3.1 .2", Ok(3300 * USEC_PER_MSEC)),
            ("3.1 sec .2 sec", Ok(3300 * USEC_PER_MSEC)),
            (" xyz ", Err(Errno::EINVAL)),
            ("", Err(Errno::EINVAL)),
            (" . ", Err(Errno::EINVAL)),
            (" 5. ", Err(Errno::EINVAL)),
            (".s ", Err(Errno::EINVAL)),
            ("-5s ", Err(Errno::ERANGE)),
            ("-0.3s ", Err(Errno::ERANGE)),
            ("0.-0s ", Err(Errno::EINVAL)),
            ("3.+1s", Err(Errno::EINVAL)),
            ("3. 1s", Err(Errno::EINVAL)),
            ("3.s", Err(Errno::EINVAL)),
            ("12.34.56", Err(Errno::EINVAL)),
            ("infinity .7", Err(Errno::EINVAL)),
        ] {
            assert_eq!(parse_sec(text), expected, "{text:?}");
        }
        assert_eq!(parse_nsec("5us"), Ok(5000));
        assert_eq!(parse_nsec("7"), Ok(7));
        assert_eq!(parse_time("5", USEC_PER_MSEC), Ok(5000));
    }

    #[test]
    fn timestamps_round_trip() {
        let t = parse_timestamp("2012-09-22 16:34:22.123456 UTC").unwrap();
        assert_eq!(t, 1_348_331_662_123_456);
        for (style, expected) in [
            (TimestampStyle::Utc, "Sat 2012-09-22 16:34:22 UTC"),
            (TimestampStyle::UsUtc, "Sat 2012-09-22 16:34:22.123456 UTC"),
            (TimestampStyle::Unix, "@1348331662"),
            (TimestampStyle::Date, "Sat 2012-09-22"),
        ] {
            assert_eq!(format_timestamp_style(t, style).as_deref(), Some(expected));
        }
        for same in [
            "2012-09-22T16:34:22.123456Z",
            "2012-09-22T18:34:22.123456+02:00",
            "Sat 2012-09-22 16:34:22.123456 UTC",
        ] {
            assert_eq!(parse_timestamp(same), Ok(t), "{same}");
        }
        assert_eq!(
            parse_timestamp("1969-12-31 23:00:00 -06"),
            Ok(5 * USEC_PER_HOUR)
        );
        assert_eq!(parse_timestamp("@1234"), Ok(1234 * USEC_PER_SEC));
        assert_eq!(
            parse_timestamp("Sun 2012-09-22 16:34:22 UTC"),
            Err(Errno::EINVAL)
        );
        assert_eq!(parse_timestamp("bogus"), Err(Errno::EINVAL));
        assert_eq!(format_timestamp(0), None);
    }

    #[test]
    fn rate_limit_counts_within_the_interval() {
        let mut r = RateLimit::new(USEC_PER_HOUR, 2);
        assert!(r.below() && r.below() && !r.below());
        assert_eq!(r.num_dropped(), 1);
        r.reset();
        assert!(r.below());
        assert!(RateLimit::default().below());
    }
}

#[cfg(test)]
#[path = "tests/time.rs"]
mod upstream_tests;
