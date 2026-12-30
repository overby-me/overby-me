use crate::errno::set;
use crate::vdso::clock_gettime;
use core::ffi::{c_char, c_double, c_int};
use core::fmt::Write as _;
use core::ptr::null_mut;
use libc::{suseconds_t, time_t, timespec, timeval, tm, EINVAL, EOVERFLOW};

pub const SECONDS_OF_DAY: i64 = 86_400;

/// Days since 1970 of a date in the Gregorian calendar.
pub const fn days(year: i64, month: i64, day: i64) -> i64 {
    // The year begins in March, so that the leap day is the last one.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let of_era = y.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// Year, month and day.
pub const fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let of_era = z.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let m = (5 * of_year + 2) / 153;
    let month = if m < 10 { m + 3 } else { m - 9 };
    (
        year + era * 400 + if month <= 2 { 1 } else { 0 },
        month,
        of_year - (153 * m + 2) / 5 + 1,
    )
}

/// `None` if the year does not fit.
pub fn fields(t: i64) -> Option<tm> {
    let (day, seconds) = (
        t.div_euclid(SECONDS_OF_DAY),
        t.rem_euclid(SECONDS_OF_DAY) as c_int,
    );
    let (year, month, of_month) = civil(day);
    Some(tm {
        tm_sec: seconds % 60,
        tm_min: seconds / 60 % 60,
        tm_hour: seconds / 3600,
        tm_mday: of_month as c_int,
        tm_mon: month as c_int - 1,
        tm_year: c_int::try_from(year - 1900).ok()?,
        tm_wday: (day + 4).rem_euclid(7) as c_int,
        tm_yday: (day - days(year, 1, 1)) as c_int,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: c"GMT".as_ptr(),
    })
}

/// The other way round. The fields may be out of range: the 32nd of January is the first of February.
pub fn seconds(t: &tm) -> Option<i64> {
    let months = i64::from(t.tm_mon);
    let year = i64::from(t.tm_year) + 1900 + months.div_euclid(12);
    let day = days(year, months.rem_euclid(12) + 1, 1) + i64::from(t.tm_mday) - 1;
    day.checked_mul(SECONDS_OF_DAY)?
        .checked_add(i64::from(t.tm_hour) * 3600 + i64::from(t.tm_min) * 60 + i64::from(t.tm_sec))
}

#[no_mangle]
pub unsafe extern "C" fn timegm(t: *mut tm) -> time_t {
    let Some((s, f)) = seconds(&*t).and_then(|s| Some((s, fields(s)?))) else {
        set(EOVERFLOW);
        return -1;
    };
    *t = f;
    s
}

#[no_mangle]
pub unsafe extern "C" fn gmtime_r(t: *const time_t, out: *mut tm) -> *mut tm {
    match fields(*t) {
        Some(f) => {
            *out = f;
            out
        }
        None => {
            set(EOVERFLOW);
            null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gmtime(t: *const time_t) -> *mut tm {
    static mut RESULT: tm = {
        // SAFETY: a structure of numbers and a pointer.
        unsafe { core::mem::zeroed() }
    };
    gmtime_r(t, &raw mut RESULT)
}

#[no_mangle]
pub unsafe extern "C" fn time(out: *mut time_t) -> time_t {
    let mut now = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    clock_gettime(libc::CLOCK_REALTIME_COARSE, &raw mut now);
    if !out.is_null() {
        *out = now.tv_sec;
    }
    now.tv_sec
}

#[no_mangle]
pub unsafe extern "C" fn gettimeofday(out: *mut timeval, _zone: *mut core::ffi::c_void) -> c_int {
    let mut now = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let r = clock_gettime(libc::CLOCK_REALTIME, &raw mut now);
    *out = timeval {
        tv_sec: now.tv_sec,
        tv_usec: (now.tv_nsec / 1000) as suseconds_t,
    };
    r
}

#[expect(clippy::cast_precision_loss, reason = "the interface wants that type")]
#[no_mangle]
pub extern "C" fn difftime(a: time_t, b: time_t) -> c_double {
    a.wrapping_sub(b) as f64
}

#[no_mangle]
pub unsafe extern "C" fn clock() -> libc::clock_t {
    let mut t = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &raw mut t);
    t.tv_sec * 1_000_000 + t.tv_nsec / 1000
}

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

struct Text {
    p: *mut u8,
    len: usize,
    room: usize,
}

impl core::fmt::Write for Text {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if self.len + s.len() >= self.room {
            return Err(core::fmt::Error);
        }
        let to = self.p.wrapping_add(self.len);
        // SAFETY: there is room for it and a NUL.
        unsafe { to.copy_from_nonoverlapping(s.as_ptr(), s.len()) };
        self.len += s.len();
        Ok(())
    }
}

/// The year and the week in it by ISO 8601.
fn iso_week(t: &tm) -> (i64, i64) {
    let year = i64::from(t.tm_year) + 1900;
    let weekday = i64::from((t.tm_wday + 6) % 7);
    let week = (i64::from(t.tm_yday) - weekday + 10) / 7;
    let weeks = |y: i64| {
        let first = (days(y, 1, 1) + 3).rem_euclid(7);
        let leap = days(y + 1, 1, 1) - days(y, 1, 1) == 366;
        if first == 3 || (leap && first == 2) {
            53
        } else {
            52
        }
    };
    if week < 1 {
        (year - 1, weeks(year - 1))
    } else if week > weeks(year) {
        (year + 1, 1)
    } else {
        (year, week)
    }
}

/// Flags and width in front of a conversion, as glibc has them.
#[derive(Clone, Copy)]
struct Style {
    pad: Option<u8>,
    upper: bool,
    swap: bool,
    width: usize,
}

impl Text {
    fn number(&mut self, s: Style, v: i64, width: usize, pad: u8) -> core::fmt::Result {
        let width = width.max(s.width);
        match s.pad.unwrap_or(pad) {
            b'-' => write!(self, "{v}"),
            b'_' | b' ' => write!(self, "{v:width$}"),
            _ => write!(self, "{v:0width$}"),
        }
    }

    fn text(&mut self, s: Style, v: &str) -> core::fmt::Result {
        for _ in v.len()..s.width {
            self.write_char(if s.pad == Some(b'0') { '0' } else { ' ' })?;
        }
        for c in v.chars() {
            let c = if s.upper {
                c.to_ascii_uppercase()
            } else if s.swap {
                c.to_ascii_lowercase()
            } else {
                c
            };
            self.write_char(c)?;
        }
        Ok(())
    }

    fn format(&mut self, f: &[u8], t: &tm) -> core::fmt::Result {
        let name = |list: &[&'static str], i: c_int| {
            usize::try_from(i).ok().and_then(|i| list.get(i).copied())
        };
        let year = i64::from(t.tm_year) + 1900;
        let mut i = 0;
        while i < f.len() {
            if f[i] != b'%' {
                let n = f[i..]
                    .iter()
                    .position(|c| *c == b'%')
                    .unwrap_or(f.len() - i);
                self.write_str(core::str::from_utf8(&f[i..i + n]).unwrap_or("?"))?;
                i += n;
                continue;
            }
            let start = i;
            i += 1;
            let mut s = Style {
                pad: None,
                upper: false,
                swap: false,
                width: 0,
            };
            while let Some(c) = f.get(i) {
                match c {
                    b'_' | b'-' | b'0' => s.pad = Some(*c),
                    b'^' => s.upper = true,
                    b'#' => s.swap = true,
                    _ => break,
                }
                i += 1;
            }
            while let Some(c) = f.get(i).filter(|c| c.is_ascii_digit()) {
                s.width = (s.width * 10 + usize::from(c - b'0')).min(1 << 16);
                i += 1;
            }
            while matches!(f.get(i), Some(b'E' | b'O')) {
                i += 1;
            }
            let Some(c) = f.get(i) else { break };
            i += 1;
            let hour12 = i64::from((t.tm_hour + 11) % 12 + 1);
            match c {
                b'a' => self.text(s, name(&DAYS, t.tm_wday).map_or("?", |n| &n[..3]))?,
                b'A' => self.text(s, name(&DAYS, t.tm_wday).unwrap_or("?"))?,
                b'b' | b'h' => self.text(s, name(&MONTHS, t.tm_mon).map_or("?", |n| &n[..3]))?,
                b'B' => self.text(s, name(&MONTHS, t.tm_mon).unwrap_or("?"))?,
                b'c' => self.format(b"%a %b %e %H:%M:%S %Y", t)?,
                b'C' => self.number(s, year.div_euclid(100), 1, b'0')?,
                b'd' => self.number(s, i64::from(t.tm_mday), 2, b'0')?,
                b'D' | b'x' => self.format(b"%m/%d/%y", t)?,
                b'e' => self.number(s, i64::from(t.tm_mday), 2, b'_')?,
                b'F' => self.format(b"%Y-%m-%d", t)?,
                b'g' => self.number(s, iso_week(t).0.rem_euclid(100), 2, b'0')?,
                b'G' => self.number(s, iso_week(t).0, 1, b'0')?,
                b'H' => self.number(s, i64::from(t.tm_hour), 2, b'0')?,
                b'I' => self.number(s, hour12, 2, b'0')?,
                b'j' => self.number(s, i64::from(t.tm_yday) + 1, 3, b'0')?,
                b'k' => self.number(s, i64::from(t.tm_hour), 2, b'_')?,
                b'l' => self.number(s, hour12, 2, b'_')?,
                b'm' => self.number(s, i64::from(t.tm_mon) + 1, 2, b'0')?,
                b'M' => self.number(s, i64::from(t.tm_min), 2, b'0')?,
                b'n' => self.write_char('\n')?,
                b'p' => self.text(s, if t.tm_hour >= 12 { "PM" } else { "AM" })?,
                b'P' => self.text(s, if t.tm_hour >= 12 { "pm" } else { "am" })?,
                b'r' => self.format(b"%I:%M:%S %p", t)?,
                b'R' => self.format(b"%H:%M", t)?,
                b's' => {
                    let mut copy = *t;
                    // SAFETY: a structure of ours.
                    let v = unsafe { crate::tz::mktime(&raw mut copy) };
                    self.number(s, v, 1, b'0')?;
                }
                b'S' => self.number(s, i64::from(t.tm_sec), 2, b'0')?,
                b't' => self.write_char('\t')?,
                b'T' | b'X' => self.format(b"%H:%M:%S", t)?,
                b'u' => self.number(s, i64::from((t.tm_wday + 6) % 7 + 1), 1, b'0')?,
                b'U' => self.number(s, i64::from((t.tm_yday - t.tm_wday + 7) / 7), 2, b'0')?,
                b'V' => self.number(s, iso_week(t).1, 2, b'0')?,
                b'w' => self.number(s, i64::from(t.tm_wday), 1, b'0')?,
                b'W' => self.number(
                    s,
                    i64::from((t.tm_yday - (t.tm_wday + 6) % 7 + 7) / 7),
                    2,
                    b'0',
                )?,
                b'y' => self.number(s, year.rem_euclid(100), 2, b'0')?,
                b'Y' => self.number(s, year, 1, b'0')?,
                b'z' if t.tm_isdst >= 0 => {
                    let minutes = t.tm_gmtoff / 60;
                    self.write_char(if t.tm_gmtoff < 0 { '-' } else { '+' })?;
                    self.number(s, minutes.abs() / 60 * 100 + minutes.abs() % 60, 4, b'0')?;
                }
                b'z' => {}
                b'Z' if !t.tm_zone.is_null() => {
                    // SAFETY: localtime_r() has set it.
                    let zone = unsafe { crate::util::bytes(t.tm_zone) };
                    self.text(s, core::str::from_utf8(zone).unwrap_or("?"))?;
                }
                b'Z' => {}
                b'%' => self.write_char('%')?,
                _ => self.write_str(core::str::from_utf8(&f[start..i]).unwrap_or("?"))?,
            }
        }
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "C" fn strftime(
    p: *mut c_char,
    room: usize,
    f: *const c_char,
    t: *const tm,
) -> usize {
    let mut out = Text {
        p: p.cast(),
        len: 0,
        room,
    };
    if room == 0 || out.format(crate::util::bytes(f), &*t).is_err() {
        return 0;
    }
    *p.add(out.len) = 0;
    out.len
}

#[no_mangle]
pub unsafe extern "C" fn strftime_l(
    p: *mut c_char,
    room: usize,
    f: *const c_char,
    t: *const tm,
    _l: libc::locale_t,
) -> usize {
    strftime(p, room, f, t)
}

/// In 26 bytes, so the last year is 9999. The errors are glibc's: it hands the null of localtime_r() on to asctime_r(), which calls it invalid.
#[no_mangle]
pub unsafe extern "C" fn ctime_r(t: *const time_t, p: *mut c_char) -> *mut c_char {
    const SIZE: usize = 26;
    // SAFETY: a structure of numbers and a pointer.
    let mut fields: tm = unsafe { core::mem::zeroed() };
    if crate::tz::localtime_r(t, &raw mut fields).is_null() {
        set(EINVAL);
        return null_mut();
    }
    if strftime(
        p,
        SIZE,
        c"%a %b %e %H:%M:%S %Y\n".as_ptr(),
        &raw const fields,
    ) == 0
    {
        set(EOVERFLOW);
        return null_mut();
    }
    p
}

/// What strptime() has read, for the fields that follow from others.
#[derive(Default)]
struct Seen {
    pm: Option<bool>,
    twelve: bool,
    century: Option<i64>,
    year_of_century: Option<i64>,
    month: bool,
    day: bool,
    year: bool,
    day_of_year: bool,
    weekday: bool,
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn spaces(&mut self) {
        while self
            .s
            .get(self.at)
            .is_some_and(|c| c.is_ascii_whitespace() || *c == 11)
        {
            self.at += 1;
        }
    }

    fn number(&mut self, low: i64, high: i64, digits: usize) -> Option<i64> {
        while self.s.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
        let (mut v, mut used) = (0, 0);
        // One digit more as long as there is a number with it that would be allowed.
        while used < digits && (used == 0 || v * 10 <= high) {
            let Some(c) = self.s.get(self.at + used).filter(|c| c.is_ascii_digit()) else {
                break;
            };
            (v, used) = (v * 10 + i64::from(c - b'0'), used + 1);
        }
        if used == 0 || !(low..=high).contains(&v) {
            return None;
        }
        self.at += used;
        Some(v)
    }

    fn name(&mut self, list: &[&str]) -> Option<c_int> {
        let rest = &self.s[self.at..];
        for (i, name) in list.iter().enumerate() {
            for n in [name.len(), 3] {
                if rest
                    .get(..n)
                    .is_some_and(|r| r.eq_ignore_ascii_case(&name.as_bytes()[..n]))
                {
                    self.at += n;
                    return Some(i as c_int);
                }
            }
        }
        None
    }

    fn zone(&mut self, t: &mut tm) -> Option<()> {
        self.spaces();
        if self.s.get(self.at) == Some(&b'Z') {
            self.at += 1;
            t.tm_gmtoff = 0;
            return Some(());
        }
        let negative = match self.s.get(self.at)? {
            b'+' => false,
            b'-' => true,
            _ => return None,
        };
        self.at += 1;
        let (mut n, mut v) = (0, 0_i64);
        while n < 4 {
            let Some(c) = self.s.get(self.at).filter(|c| c.is_ascii_digit()) else {
                break;
            };
            v = v * 10 + i64::from(c - b'0');
            n += 1;
            self.at += 1;
            if n == 2 && self.s.get(self.at) == Some(&b':') {
                self.at += 1;
            }
        }
        match n {
            2 => v *= 100,
            4 if v % 100 >= 60 => return None,
            4 => {}
            _ => return None,
        }
        t.tm_gmtoff = (v / 100 * 3600 + v % 100 * 60) * if negative { -1 } else { 1 };
        Some(())
    }

    fn parse(&mut self, f: &[u8], t: &mut tm, seen: &mut Seen) -> Option<()> {
        let mut i = 0;
        while i < f.len() {
            let c = f[i];
            i += 1;
            if c.is_ascii_whitespace() {
                self.spaces();
                continue;
            }
            if c != b'%' {
                (self.s.get(self.at) == Some(&c)).then_some(())?;
                self.at += 1;
                continue;
            }
            while matches!(
                f.get(i),
                Some(b'E' | b'O' | b'-' | b'_' | b'0' | b'^' | b'#')
            ) {
                i += 1;
            }
            let c = *f.get(i)?;
            i += 1;
            match c {
                b'%' => {
                    (self.s.get(self.at) == Some(&b'%')).then_some(())?;
                    self.at += 1;
                }
                b'a' | b'A' => {
                    t.tm_wday = self.name(&DAYS)?;
                    seen.weekday = true;
                }
                b'b' | b'B' | b'h' => {
                    t.tm_mon = self.name(&MONTHS)?;
                    seen.month = true;
                }
                b'c' => self.parse(b"%a %b %e %H:%M:%S %Y", t, seen)?,
                b'C' => seen.century = Some(self.number(0, 99, 2)?),
                b'd' | b'e' => {
                    t.tm_mday = self.number(1, 31, 2)? as c_int;
                    seen.day = true;
                }
                b'D' | b'x' => self.parse(b"%m/%d/%y", t, seen)?,
                b'F' => self.parse(b"%Y-%m-%d", t, seen)?,
                b'H' | b'k' => {
                    t.tm_hour = self.number(0, 23, 2)? as c_int;
                    seen.twelve = false;
                }
                b'I' | b'l' => {
                    t.tm_hour = self.number(1, 12, 2)? as c_int % 12;
                    seen.twelve = true;
                }
                b'j' => {
                    t.tm_yday = self.number(1, 366, 3)? as c_int - 1;
                    seen.day_of_year = true;
                }
                b'm' => {
                    t.tm_mon = self.number(1, 12, 2)? as c_int - 1;
                    seen.month = true;
                }
                b'M' => t.tm_min = self.number(0, 59, 2)? as c_int,
                b'n' | b't' => self.spaces(),
                b'p' | b'P' => {
                    let rest = self.s.get(self.at..self.at + 2)?;
                    seen.pm = Some(if rest.eq_ignore_ascii_case(b"PM") {
                        true
                    } else if rest.eq_ignore_ascii_case(b"AM") {
                        false
                    } else {
                        return None;
                    });
                    self.at += 2;
                }
                b'r' => self.parse(b"%I:%M:%S %p", t, seen)?,
                b'R' => self.parse(b"%H:%M", t, seen)?,
                b's' => {
                    let v = self.number(0, i64::MAX / 10, 19)?;
                    // SAFETY: structures of ours.
                    unsafe { crate::tz::localtime_r(&raw const v, &raw mut *t) };
                }
                b'S' => t.tm_sec = self.number(0, 61, 2)? as c_int,
                b'T' | b'X' => self.parse(b"%H:%M:%S", t, seen)?,
                b'u' => {
                    t.tm_wday = self.number(1, 7, 1)? as c_int % 7;
                    seen.weekday = true;
                }
                b'w' => {
                    t.tm_wday = self.number(0, 6, 1)? as c_int;
                    seen.weekday = true;
                }
                b'U'..=b'W' => drop(self.number(0, 53, 2)?),
                b'g' => drop(self.number(0, 99, 2)?),
                b'y' => {
                    let v = self.number(0, 99, 2)?;
                    seen.year_of_century = Some(v);
                    t.tm_year = (if v >= 69 { v } else { v + 100 }) as c_int;
                    seen.year = true;
                }
                b'Y' => {
                    t.tm_year = self.number(0, 9999, 4)? as c_int - 1900;
                    (seen.century, seen.year_of_century, seen.year) = (None, None, true);
                }
                b'z' => self.zone(t)?,
                b'Z' => {}
                _ => return None,
            }
        }
        Some(())
    }
}

#[no_mangle]
pub unsafe extern "C" fn strptime(s: *const c_char, f: *const c_char, t: *mut tm) -> *mut c_char {
    let mut p = Parser {
        s: crate::util::bytes(s),
        at: 0,
    };
    let mut seen = Seen::default();
    let t = &mut *t;
    if p.parse(crate::util::bytes(f), t, &mut seen).is_none() {
        return null_mut();
    }
    if seen.twelve && seen.pm == Some(true) {
        t.tm_hour += 12;
    }
    if let Some(c) = seen.century {
        t.tm_year = ((c - 19) * 100
            + seen
                .year_of_century
                .unwrap_or_else(|| i64::from(t.tm_year).rem_euclid(100)))
            as c_int;
        seen.year = true;
    }
    // What follows from the date, or the date from the number of the day.
    let year = i64::from(t.tm_year) + 1900;
    let first = days(year, 1, 1);
    let dated = seen.year || seen.month || seen.day;
    if dated && seen.day_of_year && !(seen.month && seen.day) {
        let (_, m, d) = civil(first + i64::from(t.tm_yday));
        if !seen.month {
            t.tm_mon = m as c_int - 1;
        }
        if !seen.day {
            t.tm_mday = d as c_int;
        }
    }
    if dated {
        let day = days(
            year,
            i64::from(t.tm_mon) + 1,
            i64::from(if t.tm_mday == 0 { 1 } else { t.tm_mday }),
        );
        if !seen.weekday {
            t.tm_wday = (day + 4).rem_euclid(7) as c_int;
        }
        if !seen.day_of_year {
            t.tm_yday = (day - first) as c_int;
        }
    }
    s.add(p.at).cast_mut()
}
