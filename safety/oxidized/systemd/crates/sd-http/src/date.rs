//! `parsedate.c` of curl: the dates of HTTP, and nearly anything else that somebody could take for one.

/// Minutes to the west of Greenwich
const ZONES: [(&[u8], i32); 44] = [
    (b"ADT", 180),
    (b"AST", 240),
    (b"BST", -60),
    (b"CAT", 600),
    (b"CCT", -480),
    (b"CDT", 300),
    (b"CET", -60),
    (b"CST", 360),
    (b"EDT", 240),
    (b"EET", -120),
    (b"EST", 300),
    (b"FST", -120),
    (b"FWT", -60),
    (b"GMT", 0),
    (b"GST", -600),
    (b"HDT", 540),
    (b"HST", 600),
    (b"JST", -540),
    (b"MDT", 360),
    (b"MET", -60),
    (b"MST", 420),
    (b"NZT", -720),
    (b"PDT", 420),
    (b"PST", 480),
    (b"UTC", 0),
    (b"WAT", 60),
    (b"WET", 0),
    (b"YDT", 480),
    (b"YST", 540),
    (b"AHST", 600),
    (b"CEST", -120),
    (b"EADT", -660),
    (b"EAST", -600),
    (b"IDLE", -720),
    (b"IDLW", 720),
    (b"MEST", -120),
    (b"MESZ", -120),
    (b"MEWT", -60),
    (b"NZDT", -780),
    (b"NZST", -720),
    (b"WADT", -480),
    (b"WAST", -420),
    (b"NT", 660),
    (b"UT", 0),
];

const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];
const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const NAME_MAX: usize = 12;

#[derive(Default)]
struct When {
    has_weekday: bool,
    month: Option<i64>,
    day: Option<i64>,
    time: Option<(i64, i64, i64)>,
    year: Option<i64>,
    /// In seconds
    offset: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Day,
    Year,
}

/// In seconds. The abbreviations are upper case.
fn zone(name: &[u8]) -> Option<i64> {
    let minutes = match name {
        // The letters of the military
        [b'J'] => return None,
        [c @ b'A'..=b'I'] => -i32::from(c - b'A' + 1) * 60,
        [c @ b'K'..=b'M'] => -i32::from(c - b'A') * 60,
        [c @ b'N'..=b'Y'] => i32::from(c - b'N' + 1) * 60,
        [b'Z'] => 0,
        _ => ZONES.iter().find(|(n, _)| *n == name)?.1,
    };
    Some(i64::from(minutes) * 60)
}

impl When {
    fn name(&mut self, name: &[u8]) -> Option<()> {
        if name.len() == NAME_MAX {
            return None;
        }
        let lower = name.to_ascii_lowercase();
        let is_weekday = DAYS
            .iter()
            .any(|d| d.as_bytes() == lower || d.as_bytes()[..3] == lower);
        if is_weekday && !self.has_weekday {
            self.has_weekday = true;
            return Some(());
        }
        if self.month.is_none()
            && let Some(n) = MONTHS.iter().position(|m| m.as_bytes() == lower)
        {
            self.month = Some(n as i64);
            return Some(());
        }
        if self.offset.is_none() {
            self.offset = Some(zone(name)?);
            return Some(());
        }
        None
    }

    /// `before` is what is in front of the number.
    fn number(
        &mut self,
        value: i64,
        digits: usize,
        before: Option<u8>,
        next: &mut Next,
    ) -> Option<()> {
        if self.offset.is_none()
            && digits == 4
            && value <= 1400
            && let Some(sign @ (b'+' | b'-')) = before
        {
            let seconds = (value / 100 * 60 + value % 100) * 60;
            self.offset = Some(if sign == b'+' { -seconds } else { seconds });
            return Some(());
        }
        if digits == 8 && self.year.is_none() && self.month.is_none() && self.day.is_none() {
            self.year = Some(value / 10000);
            self.month = Some(value % 10000 / 100 - 1).filter(|m| *m >= 0);
            self.day = Some(value % 100);
            return Some(());
        }
        if *next == Next::Day && self.day.is_none() {
            *next = Next::Year;
            if (1..32).contains(&value) {
                self.day = Some(value);
                return Some(());
            }
        }
        if *next == Next::Year && self.year.is_none() {
            self.year = Some(match value {
                71..100 => value + 1900,
                0..71 => value + 2000,
                _ => value,
            });
            if self.day.is_none() {
                *next = Next::Day;
            }
            return Some(());
        }
        None
    }

    /// In seconds since 1970
    fn time(&self) -> Option<i64> {
        const DAYS_BEFORE: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        let (hour, minute, second) = self.time.unwrap_or_default();
        let (day, month, year) = (self.day?, self.month?, self.year?);
        if year < 1583 || day > 31 {
            return None;
        }
        let days_before = DAYS_BEFORE.get(usize::try_from(month).ok()?)?;
        let y = year - i64::from(month <= 1);
        let leap_days = y / 4 - y / 100 + y / 400 - 477;
        let days = (year - 1970) * 365 + leap_days + days_before + day - 1;
        Some(((days * 24 + hour) * 60 + minute) * 60 + second + self.offset.unwrap_or(0))
    }
}

/// `HH:MM:SS` or `HH:MM`, and how long it is
fn clock(s: &[u8]) -> Option<((i64, i64, i64), usize)> {
    let mut at = 0;
    let mut number = |colon: bool| {
        let start = at + usize::from(colon);
        if colon && s.get(at) != Some(&b':') {
            return None;
        }
        let digits = s[start.min(s.len())..]
            .iter()
            .take(2)
            .take_while(|c| c.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        at = start + digits;
        let n = &s[start..at];
        Some(n.iter().fold(0, |n, c| n * 10 + i64::from(c - b'0')))
    };
    let hour = number(false).filter(|h| *h < 24)?;
    let minute = number(true).filter(|m| *m < 60)?;
    let second = number(true);
    if second.is_some_and(|s| s > 60) {
        return None;
    }
    Some(((hour, minute, second.unwrap_or(0)), at))
}

/// `curl_getdate()`, in seconds since 1970
pub fn parse(date: &str) -> Option<i64> {
    const PARTS_MAX: usize = 6;
    let date = date.as_bytes();
    let mut when = When::default();
    let mut next = Next::Day;
    let mut at = 0;
    for _ in 0..PARTS_MAX {
        at += date[at..]
            .iter()
            .take_while(|c| !c.is_ascii_alphanumeric())
            .count();
        let rest = &date[at..];
        let Some(first) = rest.first() else { break };
        if first.is_ascii_alphabetic() {
            let n = rest
                .iter()
                .take(NAME_MAX)
                .take_while(|c| c.is_ascii_alphabetic());
            let n = n.count();
            when.name(&rest[..n])?;
            at += n;
            continue;
        }
        if when.time.is_none()
            && let Some((time, n)) = clock(rest)
        {
            when.time = Some(time);
            at += n;
            continue;
        }
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let value: i64 = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
        if value > 99_999_999 {
            return None;
        }
        let before = at.checked_sub(1).map(|n| date[n]);
        when.number(value, digits, before, &mut next)?;
        at += digits;
    }
    // -1 means that there is an error.
    when.time().map(|t| if t == -1 { 0 } else { t })
}

#[cfg(test)]
#[path = "tests/date.rs"]
mod tests;
