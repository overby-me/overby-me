//! Points in calendar time that may repeat, systemd.time(7)'s calendar events.

use crate::errno::{Errno, Result};
use crate::parse_util::parse_fractional_part_u;
use crate::string_util::{endswith_no_case, startswith_no_case, strv_case_in};
use crate::time::{
    USEC_PER_SEC, USEC_TIMESTAMP_FORMATTABLE_MAX, Usec, get_tzname, localtime_or_gmtime_usec,
    mktime_or_timegm_usec, timezone_is_valid, with_timezone,
};
use std::cmp::Ordering;
use std::fmt::{self, Write as _};

const BITS_WEEKDAYS: i32 = (1 << 7) - 1;
const MIN_YEAR: i32 = 1970;
const MAX_YEAR: i32 = 2199;
const CALENDARSPEC_COMPONENTS_MAX: usize = 240;
const USEC_PER_SEC_INT: i32 = USEC_PER_SEC as i32;
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// Ordered by all members, as `calendar_spec_normalize()` sorts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CalendarComponent {
    pub start: i32,
    /// -1 if this is not a range.
    pub stop: i32,
    /// 0 if there is no repetition.
    pub repeat: i32,
}

impl CalendarComponent {
    const fn fixed(value: i32) -> Self {
        Self {
            start: value,
            stop: -1,
            repeat: 0,
        }
    }
}

/// In the lists of components the empty one matches everything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarSpec {
    /// Bit 0 is Monday; -1 for every day.
    pub weekdays_bits: i32,
    /// `day` counts from the end of the month.
    pub end_of_month: bool,
    pub utc: bool,
    /// As in `tm_isdst`: -1 unless the abbreviation of the local time zone was given.
    pub dst: i32,
    pub timezone: Option<String>,

    pub year: Vec<CalendarComponent>,
    pub month: Vec<CalendarComponent>,
    pub day: Vec<CalendarComponent>,

    pub hour: Vec<CalendarComponent>,
    pub minute: Vec<CalendarComponent>,
    pub microsecond: Vec<CalendarComponent>,
}

fn normalize_chain(c: &mut Vec<CalendarComponent>) {
    for i in c.iter_mut() {
        if i.stop > i.start && i.repeat > 0 {
            i.stop -= (i.stop - i.start) % i.repeat;
        }
        // A repetition that cannot happen even once is none.
        if (i.stop > i.start && i.repeat > 0 && i.start.saturating_add(i.repeat) > i.stop)
            || i.start == i.stop
        {
            i.repeat = 0;
            i.stop = -1;
        }
    }
    c.sort();
    c.dedup();
}

/// Turns 12 into 2012 and 89 into 1989.
fn fix_year(c: &mut [CalendarComponent]) {
    for v in c.iter_mut().flat_map(|c| [&mut c.start, &mut c.stop]) {
        match *v {
            0..70 => *v += 2000,
            70..100 => *v += 1900,
            _ => {}
        }
    }
}

fn calendar_spec_normalize(c: &mut CalendarSpec) {
    if c.timezone.as_deref() == Some("UTC") {
        c.utc = true;
        c.timezone = None;
    }
    if c.weekdays_bits <= 0 || c.weekdays_bits >= BITS_WEEKDAYS {
        c.weekdays_bits = -1;
    }
    if c.day.is_empty() {
        c.end_of_month = false;
    }
    fix_year(&mut c.year);
    for chain in [
        &mut c.year,
        &mut c.month,
        &mut c.day,
        &mut c.hour,
        &mut c.minute,
        &mut c.microsecond,
    ] {
        normalize_chain(chain);
    }
}

fn chain_valid(chain: &[CalendarComponent], from: i32, mut to: i32, end_of_month: bool) -> bool {
    chain.iter().all(|c| {
        // Upstream subtracts this once more for every further component.
        if end_of_month {
            to -= 3;
        }
        if c.start < from || c.start > to || c.repeat > to - from {
            return false;
        }
        // At least one repetition has to fit.
        if c.stop >= 0 {
            c.stop >= from && c.stop <= to && c.start + c.repeat <= c.stop
        } else if end_of_month {
            c.start - c.repeat >= from
        } else {
            c.start + c.repeat <= to
        }
    })
}

pub fn calendar_spec_valid(c: &CalendarSpec) -> bool {
    c.weekdays_bits <= BITS_WEEKDAYS
        && chain_valid(&c.year, MIN_YEAR, MAX_YEAR, false)
        && chain_valid(&c.month, 1, 12, false)
        && chain_valid(&c.day, 1, 31, c.end_of_month)
        && chain_valid(&c.hour, 0, 23, false)
        && chain_valid(&c.minute, 0, 59, false)
        && chain_valid(&c.microsecond, 0, 60 * USEC_PER_SEC_INT - 1, false)
}

fn format_weekdays(out: &mut String, bits: i32) {
    let mut first: Option<usize> = None;
    let end = |out: &mut String, l: usize, x: usize| {
        if x > l + 1 {
            out.push_str(if x > l + 2 { ".." } else { "," });
            out.push_str(WEEKDAYS[x - 1]);
        }
    };
    for (x, name) in WEEKDAYS.iter().enumerate() {
        if bits & (1 << x) != 0 {
            if first.is_none() {
                if !out.is_empty() {
                    out.push(',');
                }
                out.push_str(name);
                first = Some(x);
            }
        } else if let Some(l) = first.take() {
            end(out, l, x);
        }
    }
    if let Some(l) = first {
        end(out, l, WEEKDAYS.len());
    }
}

fn format_chain(out: &mut String, space: usize, chain: &[CalendarComponent], usec: bool) {
    let every_second = CalendarComponent {
        start: 0,
        stop: -1,
        repeat: USEC_PER_SEC_INT,
    };
    let star = |c: &CalendarComponent| {
        c.stop < 0 && (c.start, c.repeat) == (every_second.start, every_second.repeat)
    };
    if chain.is_empty() || (usec && chain.iter().any(star)) {
        out.push('*');
        return;
    }
    let d = if usec { USEC_PER_SEC_INT } else { 1 };
    for (i, c) in chain.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{:0space$}", c.start / d);
        if c.start % d > 0 {
            let _ = write!(out, ".{:06}", c.start % d);
        }
        if c.stop > 0 {
            let _ = write!(out, "..{:0space$}", c.stop / d);
        }
        if c.stop % d > 0 {
            let _ = write!(out, ".{:06}", c.stop % d);
        }
        if c.repeat > 0 && !(c.stop > 0 && c.repeat == d) {
            let _ = write!(out, "/{}", c.repeat / d);
        }
        if c.repeat % d > 0 {
            let _ = write!(out, ".{:06}", c.repeat % d);
        }
    }
}

/// The normalized form.
pub fn calendar_spec_to_string(c: &CalendarSpec) -> String {
    let mut out = String::new();
    if c.weekdays_bits > 0 && c.weekdays_bits <= BITS_WEEKDAYS {
        format_weekdays(&mut out, c.weekdays_bits);
        out.push(' ');
    }
    format_chain(&mut out, 4, &c.year, false);
    out.push('-');
    format_chain(&mut out, 2, &c.month, false);
    out.push(if c.end_of_month { '~' } else { '-' });
    format_chain(&mut out, 2, &c.day, false);
    out.push(' ');
    format_chain(&mut out, 2, &c.hour, false);
    out.push(':');
    format_chain(&mut out, 2, &c.minute, false);
    out.push(':');
    format_chain(&mut out, 2, &c.microsecond, true);

    let zone = if c.utc {
        Some("UTC".into())
    } else if c.timezone.is_some() {
        c.timezone.clone()
    } else if c.dst >= 0 {
        get_tzname(c.dst > 0)
    } else {
        None
    };
    if let Some(zone) = zone {
        out.push(' ');
        out.push_str(&zone);
    }
    out
}

impl fmt::Display for CalendarSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&calendar_spec_to_string(self))
    }
}

/// The byte at `i`, or 0 at the end, like in C.
fn at(p: &str, i: usize) -> u8 {
    p.as_bytes().get(i).copied().unwrap_or(0)
}

fn parse_weekdays(p: &mut &str, c: &mut CalendarSpec) -> Result {
    const DAY_NR: [&str; 14] = [
        "Monday",
        "Mon",
        "Tuesday",
        "Tue",
        "Wednesday",
        "Wed",
        "Thursday",
        "Thu",
        "Friday",
        "Fri",
        "Saturday",
        "Sat",
        "Sunday",
        "Sun",
    ];
    // The beginning of the range we are in.
    let mut l: Option<usize> = None;
    let mut first = true;
    loop {
        let found = DAY_NR
            .iter()
            .enumerate()
            .find_map(|(i, name)| Some((i / 2, startswith_no_case(p, name)?)));
        let Some((nr, rest)) = found else {
            // No weekday at all is fine, the string goes on with the date.
            return if first { Ok(()) } else { Err(Errno::EINVAL) };
        };
        if !matches!(at(rest, 0), 0 | b'-' | b'.' | b',' | b' ') {
            return Err(Errno::EINVAL);
        }
        c.weekdays_bits |= 1 << nr;
        if let Some(l) = l {
            if l > nr {
                return Err(Errno::EINVAL);
            }
            for j in l + 1..nr {
                c.weekdays_bits |= 1 << j;
            }
        }
        *p = rest;

        match at(p, 0) {
            0 => return Ok(()),
            b' ' => {
                *p = p.trim_start_matches(' ');
                return Ok(());
            }
            b'.' => {
                if l.is_some() || at(p, 1) != b'.' {
                    return Err(Errno::EINVAL);
                }
                l = Some(nr);
                *p = &p[2..];
            }
            b'-' => {
                if l.is_some() {
                    return Err(Errno::EINVAL);
                }
                l = Some(nr);
                *p = &p[1..];
            }
            _ => {
                l = None;
                *p = &p[1..];
            }
        }

        // A trailing comma is fine, an open range is not.
        if matches!(at(p, 0), 0 | b' ') {
            *p = p.trim_start_matches(' ');
            return if l.is_none() {
                Ok(())
            } else {
                Err(Errno::EINVAL)
            };
        }
        first = false;
    }
}

/// strtoul(): accepts whitespace and a sign, and wraps negative numbers.
fn parse_one_number(p: &str) -> Result<(u64, &str)> {
    let s = p.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return Err(Errno::EINVAL);
    }
    let value: u64 = digits[..n].parse().map_err(|_e| Errno::ERANGE)?;
    Ok((
        if s.starts_with('-') {
            value.wrapping_neg()
        } else {
            value
        },
        &digits[n..],
    ))
}

fn parse_component_decimal(p: &mut &str, usec: bool) -> Result<i32> {
    if !at(p, 0).is_ascii_digit() {
        return Err(Errno::EINVAL);
    }
    let (mut value, mut e) = parse_one_number(p)?;
    if usec {
        value = value.checked_mul(USEC_PER_SEC).ok_or(Errno::ERANGE)?;
        // One "." is a decimal point, but ".." is a range separator.
        if at(e, 0) == b'.' && at(e, 1) != b'.' {
            e = &e[1..];
            let add = parse_fractional_part_u(&mut e, 6)?;
            value = value.checked_add(add.into()).ok_or(Errno::ERANGE)?;
        }
    }
    let value = i32::try_from(value).map_err(|_e| Errno::ERANGE)?;
    *p = e;
    Ok(value)
}

fn calendarspec_from_time_t(c: &mut CalendarSpec, time: u64) -> Result {
    let usec = time.checked_mul(USEC_PER_SEC).ok_or(Errno::ERANGE)?;
    let tm = localtime_or_gmtime_usec(usec, true)?;
    if tm.tm_year > i32::MAX - 1900 {
        return Err(Errno::ERANGE);
    }
    c.utc = true;
    for (chain, value) in [
        (&mut c.year, tm.tm_year + 1900),
        (&mut c.month, tm.tm_mon + 1),
        (&mut c.day, tm.tm_mday),
        (&mut c.hour, tm.tm_hour),
        (&mut c.minute, tm.tm_min),
        (&mut c.microsecond, tm.tm_sec * USEC_PER_SEC_INT),
    ] {
        *chain = vec![CalendarComponent::fixed(value)];
    }
    Ok(())
}

fn parse_components(p: &mut &str, usec: bool) -> Result<Vec<CalendarComponent>> {
    let mut chain = Vec::new();
    loop {
        if chain.len() > CALENDARSPEC_COMPONENTS_MAX {
            return Err(Errno::ENOBUFS);
        }
        let mut e = *p;
        let start = parse_component_decimal(&mut e, usec)?;
        let (mut stop, mut repeat) = (-1, 0);
        if e.starts_with("..") {
            e = &e[2..];
            stop = parse_component_decimal(&mut e, usec)?;
            repeat = if usec { USEC_PER_SEC_INT } else { 1 };
        }
        if at(e, 0) == b'/' {
            e = &e[1..];
            repeat = parse_component_decimal(&mut e, usec)?;
            if repeat == 0 {
                return Err(Errno::ERANGE);
            }
        } else {
            // The implied step of a second cannot happen in a shorter range.
            let next = start.checked_add(repeat).ok_or(Errno::ERANGE)?;
            if usec && stop >= 0 && next > stop {
                return Err(Errno::EINVAL);
            }
        }
        if !matches!(at(e, 0), 0 | b' ' | b',' | b'-' | b'~' | b':') {
            return Err(Errno::EINVAL);
        }
        chain.push(CalendarComponent {
            start,
            stop,
            repeat,
        });
        *p = e;
        if at(e, 0) != b',' {
            return Ok(chain);
        }
        *p = &e[1..];
    }
}

fn parse_chain(p: &mut &str, usec: bool) -> Result<Vec<CalendarComponent>> {
    if let Some(rest) = p.strip_prefix('*') {
        *p = rest;
        return Ok(if usec {
            vec![CalendarComponent {
                start: 0,
                stop: -1,
                repeat: USEC_PER_SEC_INT,
            }]
        } else {
            Vec::new()
        });
    }
    let mut t = *p;
    let chain = parse_components(&mut t, usec)?;
    *p = t;
    Ok(chain)
}

/// Returns true if no time may follow.
fn parse_date(p: &mut &str, c: &mut CalendarSpec) -> Result<bool> {
    let mut t = *p;
    if t.is_empty() {
        return Ok(false);
    }
    if let Some(rest) = t.strip_prefix('@') {
        let (value, rest) = parse_one_number(rest)?;
        calendarspec_from_time_t(c, value)?;
        *p = rest;
        return Ok(true);
    }

    let first = parse_chain(&mut t, false)?;
    // This was a time then, not a date.
    if matches!(at(t, 0), 0 | b':') {
        return Ok(false);
    }

    let mut separator = |t: &mut &str| {
        match at(t, 0) {
            b'~' => c.end_of_month = true,
            b'-' => {}
            _ => return Err(Errno::EINVAL),
        }
        *t = &t[1..];
        Ok(c.end_of_month)
    };
    let end_of_month = separator(&mut t)?;
    let second = parse_chain(&mut t, false)?;
    if matches!(at(t, 0), 0 | b' ') {
        *p = t.trim_start_matches(' ');
        (c.month, c.day) = (first, second);
        return Ok(false);
    }
    if end_of_month {
        return Err(Errno::EINVAL);
    }

    separator(&mut t)?;
    let third = parse_chain(&mut t, false)?;
    if !matches!(at(t, 0), 0 | b' ') {
        return Err(Errno::EINVAL);
    }
    *p = t.trim_start_matches(' ');
    (c.year, c.month, c.day) = (first, second, third);
    Ok(false)
}

fn parse_calendar_time(p: &mut &str, c: &mut CalendarSpec) -> Result {
    let zero = || vec![CalendarComponent::fixed(0)];
    let mut t = *p;
    if t.is_empty() {
        (c.hour, c.minute, c.microsecond) = (zero(), zero(), zero());
        return Ok(());
    }

    let h = parse_chain(&mut t, false)?;
    t = t.strip_prefix(':').ok_or(Errno::EINVAL)?;
    let m = parse_chain(&mut t, false)?;
    let s = if t.is_empty() {
        zero()
    } else {
        t = t.strip_prefix(':').ok_or(Errno::EINVAL)?;
        parse_chain(&mut t, true)?
    };
    if !t.is_empty() {
        return Err(Errno::EINVAL);
    }
    *p = t;
    (c.hour, c.minute, c.microsecond) = (h, m, s);
    Ok(())
}

/// Sets `c.dst` or `c.timezone` if there is a time zone at the end, and returns what precedes it.
fn parse_timezone<'a>(p: &'a str, c: &mut CalendarSpec) -> &'a str {
    if let Some(rest) = endswith_no_case(p, " UTC") {
        c.utc = true;
        return rest;
    }
    for dst in [false, true] {
        if let Some(rest) = get_tzname(dst).and_then(|z| endswith_no_case(p, &z)?.strip_suffix(' '))
        {
            c.dst = dst.into();
            return rest;
        }
    }
    if let Some((rest, zone)) = p.rsplit_once(' ')
        && timezone_is_valid(zone)
    {
        c.timezone = Some(zone.into());
        return rest;
    }
    p
}

pub fn calendar_spec_from_string(p: &str) -> Result<CalendarSpec> {
    calendar_spec_from_string_full(p, false)
}

pub fn calendar_spec_from_string_full(
    p: &str,
    warn_on_weekday_mismatch: bool,
) -> Result<CalendarSpec> {
    let mut c = CalendarSpec {
        weekdays_bits: 0,
        end_of_month: false,
        utc: false,
        dst: -1,
        timezone: None,
        year: Vec::new(),
        month: Vec::new(),
        day: Vec::new(),
        hour: Vec::new(),
        minute: Vec::new(),
        microsecond: Vec::new(),
    };
    let mut p = parse_timezone(p, &mut c);
    if p.is_empty() {
        return Err(Errno::EINVAL);
    }

    // How many of microsecond, minute, hour and day are at their beginning, and the months.
    let shorthand: Option<(usize, &[i32])> = if p.eq_ignore_ascii_case("minutely") {
        Some((1, &[]))
    } else if p.eq_ignore_ascii_case("hourly") {
        Some((2, &[]))
    } else if p.eq_ignore_ascii_case("daily") {
        Some((3, &[]))
    } else if p.eq_ignore_ascii_case("monthly") {
        Some((4, &[]))
    } else if strv_case_in(p, &["annually", "yearly", "anually"]) {
        Some((4, &[1]))
    } else if p.eq_ignore_ascii_case("weekly") {
        c.weekdays_bits = 1;
        Some((3, &[]))
    } else if p.eq_ignore_ascii_case("quarterly") {
        Some((4, &[1, 4, 7, 10]))
    } else if strv_case_in(
        p,
        &["biannually", "bi-annually", "semiannually", "semi-annually"],
    ) {
        Some((4, &[1, 7]))
    } else {
        None
    };
    if let Some((n, months)) = shorthand {
        let fields = [
            (&mut c.microsecond, 0),
            (&mut c.minute, 0),
            (&mut c.hour, 0),
            (&mut c.day, 1),
        ];
        for (chain, value) in fields.into_iter().take(n) {
            *chain = vec![CalendarComponent::fixed(value)];
        }
        c.month = months
            .iter()
            .map(|m| CalendarComponent::fixed(*m))
            .collect();
    } else {
        parse_weekdays(&mut p, &mut c)?;
        if !parse_date(&mut p, &mut c)? {
            parse_calendar_time(&mut p, &mut c)?;
        }
        if !p.is_empty() {
            return Err(Errno::EINVAL);
        }
    }

    calendar_spec_normalize(&mut c);
    if !calendar_spec_valid(&c) {
        return Err(Errno::EINVAL);
    }

    if warn_on_weekday_mismatch && let Some(weekday) = calendar_spec_weekday_conflicts(&c) {
        crate::log_warning!(
            "Weekday constraint does not match the fixed date {:04}-{:02}-{:02} (which is a {}), so this timer will never elapse.",
            c.year[0].start,
            c.month[0].start,
            c.day[0].start,
            WEEKDAYS[weekday],
        );
    }
    Ok(c)
}

fn find_end_of_month(tm: &libc::tm, utc: bool, day: i32) -> i32 {
    let mut t = *tm;
    t.tm_mon += 1;
    t.tm_mday = 1 - day;
    if mktime_or_timegm_usec(&mut t, utc).is_err() || t.tm_mon != tm.tm_mon {
        return -1;
    }
    t.tm_mday
}

/// Moves `val` on to the earliest match and tells whether that changed it. `ENOENT` if there is no
/// match. `month` is the date to look at if the components count from the end of the month.
fn find_matching_component(
    chain: &[CalendarComponent],
    utc: bool,
    month: Option<&libc::tm>,
    val: &mut i32,
) -> Result<bool> {
    if chain.is_empty() {
        return Ok(false);
    }
    let mut d: Option<i32> = None;
    for c in chain {
        let (mut start, mut stop) = (c.start, c.stop);
        if let Some(tm) = month {
            start = find_end_of_month(tm, utc, c.start);
            stop = find_end_of_month(tm, utc, c.stop);
            if stop > 0 {
                std::mem::swap(&mut start, &mut stop);
            }
        }
        if start >= *val {
            if d.is_none_or(|d| start < d) {
                d = Some(start);
            }
        } else if c.repeat > 0 {
            let steps = (i64::from(*val) - i64::from(start)).div_euclid(c.repeat.into())
                + i64::from((i64::from(*val) - i64::from(start)) % i64::from(c.repeat) > 0);
            let k = i32::try_from(i64::from(start) + steps * i64::from(c.repeat));
            if let Ok(k) = k
                && d.is_none_or(|d| k < d)
                && (stop < 0 || k <= stop)
            {
                d = Some(k);
            }
        }
    }
    let d = d.ok_or(Errno::ENOENT)?;
    let changed = *val != d;
    *val = d;
    Ok(changed)
}

/// Whether the date was within bounds, else it is moved forward to the next valid one.
fn tm_within_bounds(tm: &mut libc::tm, utc: bool) -> Result<bool> {
    // Impossible dates like "*-02-31" are searched for up to here.
    if tm.tm_year + 1900 > MAX_YEAR {
        return Err(Errno::ERANGE);
    }
    let mut t = *tm;
    mktime_or_timegm_usec(&mut t, utc)?;

    // If something was normalized it was out of bounds. That can skip the next match, e.g. 3-33
    // becomes 4-2 which skips 4-1, hence reset the units below.
    let changes = [
        t.tm_year.cmp(&tm.tm_year),
        t.tm_mon.cmp(&tm.tm_mon),
        t.tm_mday.cmp(&tm.tm_mday),
        t.tm_hour.cmp(&tm.tm_hour),
        t.tm_min.cmp(&tm.tm_min),
        t.tm_sec.cmp(&tm.tm_sec),
    ];
    let first = changes.iter().position(|c| c.is_ne());
    match first {
        Some(0) => (t.tm_mon, t.tm_mday) = (0, 1),
        Some(1) => t.tm_mday = 1,
        Some(2) => t.tm_hour = 0,
        Some(3) => t.tm_min = 0,
        Some(4) => t.tm_sec = 0,
        _ => {}
    }

    match first.map_or(Ordering::Equal, |i| changes[i]) {
        Ordering::Less => Err(Errno::EDEADLK), // Refuse to go backward.
        Ordering::Greater => {
            *tm = t;
            Ok(false)
        }
        Ordering::Equal => Ok(true),
    }
}

fn weekday_from_monday(tm: &libc::tm) -> usize {
    (tm.tm_wday as usize + 6) % 7
}

fn matches_weekday(weekdays_bits: i32, tm: &libc::tm, utc: bool) -> bool {
    if !(0..BITS_WEEKDAYS).contains(&weekdays_bits) {
        return true;
    }
    let mut t = *tm;
    mktime_or_timegm_usec(&mut t, utc)
        .and_then(|usec| localtime_or_gmtime_usec(usec, utc))
        .is_ok_and(|t| weekdays_bits & (1 << weekday_from_monday(&t)) != 0)
}

/// The actual weekday, counted from Monday, if the date is a fixed one that is on none of the
/// weekdays asked for.
pub fn calendar_spec_weekday_conflicts(spec: &CalendarSpec) -> Option<usize> {
    if spec.weekdays_bits <= 0 || spec.weekdays_bits >= BITS_WEEKDAYS || spec.end_of_month {
        return None;
    }
    let fixed = |chain: &[CalendarComponent]| match chain {
        [c] if c.repeat == 0 && (c.stop < 0 || c.stop == c.start) => Some(c.start),
        _ => None,
    };

    // SAFETY: plain integers and a pointer that may be null.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = fixed(&spec.year)? - 1900;
    tm.tm_mon = fixed(&spec.month)? - 1;
    tm.tm_mday = fixed(&spec.day)?;
    let wanted = tm;
    // UTC, since daylight saving time does not matter for a date.
    let usec = mktime_or_timegm_usec(&mut tm, true).ok()?;
    let tm = localtime_or_gmtime_usec(usec, true).ok()?;
    // A date that does not exist.
    if (tm.tm_year, tm.tm_mon, tm.tm_mday) != (wanted.tm_year, wanted.tm_mon, wanted.tm_mday) {
        return None;
    }
    (!matches_weekday(spec.weekdays_bits, &tm, true)).then(|| weekday_from_monday(&tm))
}

/// In case the calculation gets stuck, see https://bugzilla.redhat.com/show_bug.cgi?id=1941335.
const MAX_CALENDAR_ITERATIONS: usize = 1000;

/// `usec` is the part of the time below a second. `ENOENT` if the expression does not elapse
/// anymore.
fn find_next(spec: &CalendarSpec, tm: &mut libc::tm, usec: &mut Usec) -> Result {
    let mut c = *tm;
    let mut tm_usec = *usec as i32;
    let mut invalidate_dst = false;

    for _ in 0..MAX_CALENDAR_ITERATIONS {
        let _ = mktime_or_timegm_usec(&mut c, spec.utc);
        if !invalidate_dst {
            c.tm_isdst = spec.dst;
        }

        c.tm_year += 1900;
        let r = find_matching_component(&spec.year, spec.utc, None, &mut c.tm_year);
        c.tm_year -= 1900;
        if r? {
            (c.tm_mon, c.tm_mday) = (0, 1);
            (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
        }
        if tm_within_bounds(&mut c, spec.utc) != Ok(true) {
            return Err(Errno::ENOENT);
        }

        c.tm_mon += 1;
        let r = find_matching_component(&spec.month, spec.utc, None, &mut c.tm_mon);
        c.tm_mon -= 1;
        if r == Ok(true) {
            c.tm_mday = 1;
            (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
        }
        match r.and_then(|_| tm_within_bounds(&mut c, spec.utc)) {
            Err(_) => {
                c.tm_year += 1;
                (c.tm_mon, c.tm_mday) = (0, 1);
                (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }

        let month = c;
        let r = find_matching_component(
            &spec.day,
            spec.utc,
            spec.end_of_month.then_some(&month),
            &mut c.tm_mday,
        );
        if r == Ok(true) {
            (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
        }
        match r.and_then(|_| tm_within_bounds(&mut c, spec.utc)) {
            Err(_) => {
                c.tm_mon += 1;
                c.tm_mday = 1;
                (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }

        if !matches_weekday(spec.weekdays_bits, &c, spec.utc) {
            c.tm_mday += 1;
            (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
            continue;
        }

        let r = find_matching_component(&spec.hour, spec.utc, None, &mut c.tm_hour);
        if r == Ok(true) {
            (c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0);
        }
        match r.and_then(|_| tm_within_bounds(&mut c, spec.utc)) {
            Err(_) => {
                c.tm_mday += 1;
                (c.tm_hour, c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0, 0);
                continue;
            }
            // The hour may be missing due to a time zone change.
            Ok(false) => continue,
            Ok(true) => {}
        }

        let r = find_matching_component(&spec.minute, spec.utc, None, &mut c.tm_min);
        if r == Ok(true) {
            (c.tm_sec, tm_usec) = (0, 0);
        }
        match r.and_then(|_| tm_within_bounds(&mut c, spec.utc)) {
            Err(_) => {
                c.tm_hour += 1;
                (c.tm_min, c.tm_sec, tm_usec) = (0, 0, 0);
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }

        c.tm_sec = c.tm_sec * USEC_PER_SEC_INT + tm_usec;
        let r = find_matching_component(&spec.microsecond, spec.utc, None, &mut c.tm_sec);
        tm_usec = c.tm_sec % USEC_PER_SEC_INT;
        c.tm_sec /= USEC_PER_SEC_INT;
        match r.and_then(|_| tm_within_bounds(&mut c, spec.utc)) {
            Err(_) => {
                c.tm_min += 1;
                (c.tm_sec, tm_usec) = (0, 0);
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }

        let key = |t: &libc::tm| {
            (
                t.tm_year, t.tm_mon, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec,
            )
        };
        if key(tm)
            .cmp(&key(&c))
            .then((*usec).cmp(&(tm_usec as Usec + 1)))
            .is_ge()
        {
            // We are stuck: advance, and let mktime() determine the transition.
            invalidate_dst = true;
            c.tm_hour += 1;
            continue;
        }

        *tm = c;
        *usec = tm_usec as Usec;
        return Ok(());
    }

    crate::log_warning!("Infinite loop in calendar calculation: {spec}");
    Err(Errno::EDEADLK)
}

fn calendar_spec_next_usec_impl(spec: &CalendarSpec, usec: Usec) -> Result<Usec> {
    if usec > USEC_TIMESTAMP_FORMATTABLE_MAX {
        return Err(Errno::EINVAL);
    }
    let usec = usec + 1;
    let mut tm = localtime_or_gmtime_usec(usec, spec.utc)?;
    let mut tm_usec = usec % USEC_PER_SEC;
    find_next(spec, &mut tm, &mut tm_usec)?;
    Ok(mktime_or_timegm_usec(&mut tm, spec.utc)? + tm_usec)
}

/// The first time after `usec` that matches, `ENOENT` if there is none. Changes `$TZ` while it
/// runs if the expression names a time zone, so it must not race with other threads doing so.
pub fn calendar_spec_next_usec(spec: &CalendarSpec, usec: Usec) -> Result<Usec> {
    match spec.timezone.as_deref() {
        None | Some("") => calendar_spec_next_usec_impl(spec, usec),
        Some(tz) => with_timezone(tz, || calendar_spec_next_usec_impl(spec, usec)),
    }
}

#[cfg(test)]
#[path = "tests/calendarspec.rs"]
mod tests;
