//! Modes, times and owners as options such as `--mode`, `--mtime` and `--owner` give them.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use crate::names;

const ALL_BITS: u32 = 0o7777;

/// One operation of a mode as `chmod` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeChange {
    operator: char,
    /// The bits of `u`, `g` and `o`. None if there is no such letter: then the umask counts.
    who: Option<u32>,
    bits: u32,
    /// Those of `u`, `g` or `o` in the mode so far, for all three.
    copied: Option<u32>,
    is_x_if_useful: bool,
}

pub fn parse_mode(text: &str) -> Option<Vec<ModeChange>> {
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        let bits = u32::from_str_radix(text, 8)
            .ok()
            .filter(|bits| *bits <= ALL_BITS)?;
        return Some(vec![ModeChange {
            operator: '=',
            who: Some(ALL_BITS),
            bits,
            copied: None,
            is_x_if_useful: false,
        }]);
    }
    let mut changes = Vec::new();
    for part in text.split(',') {
        let start = part.find(['+', '-', '='])?;
        let who = part[..start].chars().try_fold(0, |who, c| {
            Some(
                who | match c {
                    'u' => 0o4700,
                    'g' => 0o2070,
                    'o' => 0o1007,
                    'a' => ALL_BITS,
                    _ => return None,
                },
            )
        })?;
        let mut rest = &part[start..];
        while let Some(operator) = rest.chars().next() {
            let end = rest[1..]
                .find(['+', '-', '='])
                .map_or(rest.len(), |at| at + 1);
            let mut change = ModeChange {
                operator,
                who: Some(who).filter(|_| start > 0),
                bits: 0,
                copied: None,
                is_x_if_useful: false,
            };
            for c in rest[1..end].chars() {
                match c {
                    'r' => change.bits |= 0o444,
                    'w' => change.bits |= 0o222,
                    'x' => change.bits |= 0o111,
                    'X' => change.is_x_if_useful = true,
                    's' => change.bits |= 0o6000,
                    't' => change.bits |= 0o1000,
                    'u' | 'g' | 'o' if end == 2 => {
                        change.copied = "ogu".find(c).map(|n| 3 * n as u32)
                    }
                    _ => return None,
                }
            }
            changes.push(change);
            rest = &rest[end..];
        }
    }
    Some(changes)
}

/// `mode` without the type of the file.
pub fn change_mode(mode: u32, is_directory: bool, changes: &[ModeChange]) -> u32 {
    changes.iter().fold(mode & ALL_BITS, |mode, change| {
        let mut bits = change.bits;
        if let Some(shift) = change.copied {
            bits |= (mode >> shift & 7) * 0o111;
        }
        if change.is_x_if_useful && (is_directory || mode & 0o111 != 0) {
            bits |= 0o111;
        }
        // Of a directory these two change only if somebody asks for it.
        let kept = if is_directory { 0o6000 & !bits } else { 0 };
        let bits = bits & change.who.unwrap_or_else(|| !umask()) & !kept;
        match change.operator {
            '+' => mode | bits,
            '-' => mode & !bits,
            _ => mode & (change.who.map_or(0, |who| !who) | kept) | bits,
        }
    })
}

pub fn umask() -> u32 {
    unsafe {
        let umask = libc::umask(0);
        libc::umask(umask);
        umask
    }
}

/// `NAME`, `NAME:ID` or `ID`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Owner {
    pub name: Option<String>,
    pub id: Option<u32>,
}

impl Owner {
    pub fn parse(text: &str) -> Option<Self> {
        let is_number = text.starts_with(|c: char| c.is_ascii_digit());
        let (name, id) = match text.split_once(':') {
            Some((name, id)) => (name, Some(id)),
            None if is_number => ("", Some(text)),
            None => (text, None),
        };
        Some(Self {
            name: Some(name.to_string()).filter(|name| !name.is_empty()),
            id: id.map(str::parse).transpose().ok()?,
        })
    }
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs() as i64)
}

/// The time of `--mtime`: that of a file, or one of the usual forms of a date.
pub fn parse_time(text: &str) -> Option<i64> {
    if text.starts_with(['/', '.']) {
        return Some(fs::metadata(names::to_path(text)).ok()?.mtime());
    }
    if let Some(seconds) = text.strip_prefix('@') {
        let whole = seconds
            .split_once(['.', ','])
            .map_or(seconds, |(whole, _)| whole);
        return whole.parse().ok();
    }
    parse_date(text, now())
}

fn parse_date(text: &str, now: i64) -> Option<i64> {
    let text = text.to_lowercase();
    // As in `2020-01-02T03:04:05Z`.
    let separators = Regex::new(r"(\d)(?:t(\d)|(z)\b)").ok()?;
    let text = separators.replace_all(&text, "$1 $2$3");
    const MONTHS: &str = "jan feb mar apr may jun jul aug sep oct nov dec";
    let month = |name: &str| MONTHS.split(' ').position(|month| name.starts_with(month));
    let find = |pattern: &str, rest: &mut &str| -> Option<Vec<String>> {
        let pattern = Regex::new(&format!(r"^(?:{pattern})(?:[\s,]+|$|\b)")).ok()?;
        let found = pattern.captures(rest)?;
        *rest = &rest[found.get(0)?.end()..];
        Some(
            found
                .iter()
                .skip(1)
                .map(|group| group.map_or(String::new(), |g| g.as_str().to_string()))
                .collect(),
        )
    };
    let mut time = local_time(now);
    let (mut has_date, mut has_time) = (false, false);
    let mut zone = None;
    let mut seconds = 0;
    let mut rest = text.trim();
    let mut set_date = |time: &mut libc::tm, year: &str, month: i32, day: &str| -> Option<()> {
        (time.tm_year, time.tm_mon, time.tm_mday) = (
            year.parse::<i32>().ok()? - 1900,
            month - 1,
            day.parse().ok()?,
        );
        has_date = true;
        ((1..=12).contains(&month) && (1..=31).contains(&time.tm_mday)).then_some(())
    };
    while !rest.is_empty() {
        if let Some(date) = find(r"(\d{4})-(\d{1,2})-(\d{1,2})", &mut rest)
            .or_else(|| find(r"(\d{4})/(\d{1,2})/(\d{1,2})", &mut rest))
            .or_else(|| find(r"(\d{4})(\d{2})(\d{2})", &mut rest))
        {
            set_date(&mut time, &date[0], date[1].parse().ok()?, &date[2])?;
        } else if let Some(clock) = find(r"(\d{1,2}):(\d{2})(?::(\d{2})(?:[.,]\d+)?)?", &mut rest) {
            time.tm_hour = clock[0].parse().ok()?;
            time.tm_min = clock[1].parse().ok()?;
            time.tm_sec = clock[2].parse().unwrap_or(0);
            has_time = true;
            if time.tm_hour > 23 || time.tm_min > 59 || time.tm_sec > 60 {
                return None;
            }
        } else if let Some(date) = find(r"(\d{1,2})[ -]([a-z]{3,9})[ -](\d{4})", &mut rest) {
            set_date(&mut time, &date[2], month(&date[1])? as i32 + 1, &date[0])?;
        } else if let Some(date) = find(r"([a-z]{3,9}) (\d{1,2}),? (\d{4})", &mut rest) {
            set_date(&mut time, &date[2], month(&date[0])? as i32 + 1, &date[1])?;
        } else if let Some(offset) =
            find(r"([+-])(\d{2}):?(\d{2})?", &mut rest).filter(|_| has_time)
        {
            let minutes = offset[1].parse::<i64>().ok()? * 60 + offset[2].parse().unwrap_or(0);
            zone = Some(if offset[0] == "-" {
                -60 * minutes
            } else {
                60 * minutes
            });
        } else if find("z|utc|gmt", &mut rest).is_some() {
            zone = Some(0);
        } else if find("now|today|(?:mon|tue|wed|thu|fri|sat|sun)", &mut rest).is_some() {
        } else if find("yesterday", &mut rest).is_some() {
            time.tm_mday -= 1;
        } else if find("tomorrow", &mut rest).is_some() {
            time.tm_mday += 1;
        } else if let Some(shift) = find(
            r"([+-]?\d+) ?(sec|second|min|minute|hour|day|week|fortnight|month|year)s?( ago)?",
            &mut rest,
        ) {
            let count: i32 = shift[0].parse().ok()?;
            let count = if shift[2].is_empty() { count } else { -count };
            match &shift[1][..] {
                "sec" | "second" => seconds += i64::from(count),
                "min" | "minute" => seconds += 60 * i64::from(count),
                "hour" => seconds += 3600 * i64::from(count),
                "day" => time.tm_mday += count,
                "week" => time.tm_mday += 7 * count,
                "fortnight" => time.tm_mday += 14 * count,
                "month" => time.tm_mon += count,
                _ => time.tm_year += count,
            }
        } else {
            return None;
        }
    }
    if text.trim().is_empty() || has_date && !has_time {
        (time.tm_hour, time.tm_min, time.tm_sec) = (0, 0, 0);
    }
    time.tm_isdst = -1;
    let time = match zone {
        Some(offset) => unsafe { libc::timegm(&mut time) - offset },
        None => unsafe { libc::mktime(&mut time) },
    };
    Some(time + seconds)
}

/// The time now, in the form that strftime(3) has.
pub fn format_now(format: &str) -> String {
    let format = std::ffi::CString::new(format).unwrap_or_default();
    let mut text = [0u8; 256];
    let time = local_time(now());
    let length =
        unsafe { libc::strftime(text.as_mut_ptr().cast(), text.len(), format.as_ptr(), &time) };
    String::from_utf8_lossy(&text[..length]).into_owned()
}

pub fn local_time(time: i64) -> libc::tm {
    unsafe {
        let mut local = std::mem::zeroed();
        libc::localtime_r(&time, &mut local);
        local
    }
}

#[cfg(test)]
mod tests {
    use super::{Owner, change_mode, parse_date, parse_mode};

    /// Each of these was given to GNU tar 1.35 with `--mode`, for a file with 644 and a directory with 755.
    #[test]
    fn changes_modes_like_gnu_tar() {
        for (text, file, directory) in [
            ("0600", 0o600, 0o600),
            ("4755", 0o4755, 0o4755),
            ("a+x,u-r", 0o355, 0o355),
            ("g=u", 0o664, 0o775),
            ("a+X", 0o644, 0o755),
            ("u+s", 0o4644, 0o4755),
            ("a+t", 0o1644, 0o1755),
            ("go=u-w", 0o644, 0o755),
            ("ug=rw,o=r", 0o664, 0o664),
            ("a=", 0, 0),
        ] {
            let changes = parse_mode(text).unwrap();
            assert_eq!(change_mode(0o644, false, &changes), file, "{text}");
            assert_eq!(change_mode(0o755, true, &changes), directory, "{text}");
        }
        for text in ["", "zz", "888", "u", "u+q", "10000"] {
            assert_eq!(parse_mode(text), None, "{text}");
        }
    }

    #[test]
    fn reads_dates() {
        const NOW: i64 = 1_600_000_000;
        for (text, time) in [
            ("2020-01-02 03:04:05 utc", Some(1_577_934_245)),
            ("2020-01-02t03:04:05z", Some(1_577_934_245)),
            ("2020-01-02t03:04:05.5+01:00", Some(1_577_930_645)),
            ("thu, 02 jan 2020 03:04:05 +0000", Some(1_577_934_245)),
            ("now", Some(NOW)),
            ("3 hours ago", Some(NOW - 3 * 3600)),
            ("nonsense", None),
            ("2020-13-01", None),
        ] {
            assert_eq!(parse_date(text, NOW), time, "{text}");
        }
    }

    #[test]
    fn reads_owners() {
        let owner = |name: &str, id| Owner {
            name: Some(name.to_string()).filter(|name| !name.is_empty()),
            id,
        };
        assert_eq!(Owner::parse("0"), Some(owner("", Some(0))));
        assert_eq!(Owner::parse("a:5"), Some(owner("a", Some(5))));
        assert_eq!(Owner::parse("+5"), Some(owner("+5", None)));
        assert_eq!(Owner::parse("a:b"), None);
    }
}
