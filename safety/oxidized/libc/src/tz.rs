//! Time zones: the files of the time zone database, and the rules that `TZ=` may have instead.
use crate::errno::set;
use crate::sync::Lock;
use crate::time::{civil, days, fields, SECONDS_OF_DAY as DAY};
use crate::util::{bytes, global, File, Line};
use core::ffi::{c_char, c_int, c_long};
use core::ops::Range;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicI64, Ordering};
use libc::{time_t, tm, EOVERFLOW};

core::arch::global_asm!(
    ".globl __tzname, __timezone, __daylight",
    ".set __tzname, tzname",
    ".set __timezone, timezone",
    ".set __daylight, daylight",
);

#[no_mangle]
pub static mut tzname: [*mut c_char; 2] = [c"UTC".as_ptr().cast_mut(); 2];
#[no_mangle]
pub static mut timezone: c_long = 0;
#[no_mangle]
pub static mut daylight: c_int = 0;

/// Longer ones than any in use. `tm_zone` points to a copy that stays.
type Short = [u8; 16];

#[derive(Clone, Copy)]
struct Local {
    offset: i64,
    dst: bool,
    name: Short,
}

const UTC: Local = Local {
    offset: 0,
    dst: false,
    name: *b"UTC\0\0\0\0\0\0\0\0\0\0\0\0\0",
};

fn short(s: &[u8]) -> Short {
    let mut r = [0; 16];
    let n = s.len().min(15);
    r[..n].copy_from_slice(&s[..n]);
    r
}

#[derive(Clone, Copy)]
enum Day {
    /// 1 to 365, without the 29th of February.
    Julian(i64),
    /// 0 to 365.
    Zero(i64),
    /// Month, week (5 is the last one) and weekday.
    Month(i64, i64, i64),
}

/// When a change happens, in the local time before it.
#[derive(Clone, Copy)]
struct Change {
    day: Day,
    time: i64,
}

#[derive(Clone, Copy)]
struct Rule {
    standard: Local,
    summer: Option<(Local, Change, Change)>,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn eat(&mut self, c: u8) -> bool {
        let there = self.0.first() == Some(&c);
        if there {
            self.0 = &self.0[1..];
        }
        there
    }

    fn number(&mut self, max: i64) -> Option<i64> {
        let n = self.0.iter().take_while(|c| c.is_ascii_digit()).count();
        let v = crate::util::number(&self.0[..n])
            .and_then(|v| i64::try_from(v).ok())
            .filter(|v| *v <= max)?;
        self.0 = &self.0[n..];
        Some(v)
    }

    fn name(&mut self) -> Option<Short> {
        let quoted = self.eat(b'<');
        let ok = |c: &u8| {
            if quoted {
                c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-')
            } else {
                c.is_ascii_alphabetic()
            }
        };
        let n = self.0.iter().take_while(|c| ok(c)).count();
        let name = &self.0[..n];
        self.0 = &self.0[n..];
        if n < 3 || (quoted && !self.eat(b'>')) {
            return None;
        }
        Some(short(name))
    }

    /// `[+-]hh[:mm[:ss]]`
    fn time(&mut self, max: i64) -> Option<i64> {
        let negative = self.eat(b'-');
        if !negative {
            self.eat(b'+');
        }
        let mut v = self.number(max)? * 3600;
        if self.eat(b':') {
            v += self.number(59)? * 60;
            if self.eat(b':') {
                v += self.number(59)?;
            }
        }
        Some(if negative { -v } else { v })
    }

    fn change(&mut self) -> Option<Change> {
        let day = if self.eat(b'J') {
            Day::Julian(self.number(365).filter(|d| *d > 0)?)
        } else if self.eat(b'M') {
            let m = self.number(12).filter(|m| *m > 0)?;
            self.eat(b'.').then_some(())?;
            let w = self.number(5).filter(|n| *n > 0)?;
            self.eat(b'.').then_some(())?;
            Day::Month(m, w, self.number(6)?)
        } else {
            Day::Zero(self.number(365)?)
        };
        let time = if self.eat(b'/') {
            self.time(167)?
        } else {
            7200
        };
        Some(Change { day, time })
    }
}

impl Change {
    fn in_year(self, year: i64) -> i64 {
        let leap = days(year + 1, 1, 1) - days(year, 1, 1) == 366;
        let first = days(year, 1, 1);
        let day = match self.day {
            Day::Julian(n) => first + n - 1 + i64::from(leap && n >= 60),
            Day::Zero(n) => first + n,
            Day::Month(m, w, weekday) => {
                let start = days(year, m, 1);
                let next = if m == 12 {
                    days(year + 1, 1, 1)
                } else {
                    days(year, m + 1, 1)
                };
                // 1970 began with a Thursday.
                let mut d = start + (weekday - (start + 4)).rem_euclid(7) + (w - 1) * 7;
                if d >= next {
                    d -= 7;
                }
                d
            }
        };
        day * DAY + self.time
    }
}

impl Rule {
    fn parse(s: &[u8]) -> Option<Self> {
        let mut r = Reader(s);
        let name = r.name()?;
        let standard = Local {
            offset: -r.time(24)?,
            dst: false,
            name,
        };
        if r.0.is_empty() {
            return Some(Self {
                standard,
                summer: None,
            });
        }
        let name = r.name()?;
        let offset = if r.0.is_empty() || r.0[0] == b',' {
            standard.offset + 3600
        } else {
            -r.time(24)?
        };
        let summer = Local {
            offset,
            dst: true,
            name,
        };
        let (from, to) = if r.0.is_empty() {
            // What the United States have, as everybody does it.
            (
                Change {
                    day: Day::Month(3, 2, 0),
                    time: 7200,
                },
                Change {
                    day: Day::Month(11, 1, 0),
                    time: 7200,
                },
            )
        } else {
            r.eat(b',');
            let from = r.change()?;
            r.eat(b',').then_some(())?;
            (from, r.change()?)
        };
        r.0.is_empty().then_some(Self {
            standard,
            summer: Some((summer, from, to)),
        })
    }

    fn at(&self, t: i64) -> Local {
        let Some((summer, from, to)) = self.summer else {
            return self.standard;
        };
        // Before 1970 the changes are those of 1970, as with glibc.
        let year = civil((t + self.standard.offset).div_euclid(DAY))
            .0
            .max(1970);
        let from = from.in_year(year) - self.standard.offset;
        let to = to.in_year(year) - summer.offset;
        let is = if from < to {
            (from..to).contains(&t)
        } else {
            !(to..from).contains(&t)
        };
        if is {
            summer
        } else {
            self.standard
        }
    }
}

/// Where the parts of a file are. Everything was checked when it was read.
struct Database {
    file: File,
    times: usize,
    count: usize,
    kinds: usize,
    types: Range<usize>,
    names: Range<usize>,
    rule: Option<Rule>,
}

impl Database {
    fn new(file: File) -> Option<Self> {
        let all = file.as_bytes();
        let header = |at: usize| -> Option<[usize; 6]> {
            let h = all.get(at..at + 44).filter(|h| h.starts_with(b"TZif"))?;
            let mut n = [0; 6];
            for (i, n) in n.iter_mut().enumerate() {
                *n = u32::from_be_bytes(h[20 + 4 * i..24 + 4 * i].try_into().ok()?) as usize;
                if *n > 1 << 20 {
                    return None;
                }
            }
            Some(n)
        };
        let size = |[ut, std, leap, time, kind, chars]: [usize; 6], w: usize| {
            time * (w + 1) + kind * 6 + chars + leap * (w + 4) + std + ut
        };
        let first = header(0)?;
        let (at, n, w) = if all[4] >= b'2' {
            let at = 44 + size(first, 4);
            (at, header(at)?, 8)
        } else {
            (0, first, 4)
        };
        // Version 1 has times that end in 2038. Nobody makes such files any more.
        if w == 4 {
            return None;
        }
        let [.., time, kind, chars] = n;
        let times = at + 44;
        let kinds = times + time * 8;
        let types = kinds + time..kinds + time + kind * 6;
        let names = types.end..types.end + chars;
        let end = times + size(n, 8);
        if kind == 0
            || end > all.len()
            || all[kinds..types.start]
                .iter()
                .any(|k| usize::from(*k) >= kind)
        {
            return None;
        }
        let rule = all[end..]
            .strip_prefix(b"\n")
            .and_then(|r| r.split(|c| *c == b'\n').next())
            .and_then(Rule::parse);
        Some(Self {
            times,
            count: time,
            kinds,
            types,
            names,
            rule,
            file,
        })
    }

    fn time(&self, i: usize) -> i64 {
        let at = self.times + i * 8;
        i64::from_be_bytes(
            self.file.as_bytes()[at..at + 8]
                .try_into()
                .unwrap_or_default(),
        )
    }

    fn kind(&self, i: usize) -> Local {
        let all = self.file.as_bytes();
        let t = &all[self.types.clone()][i * 6..i * 6 + 6];
        let names = &all[self.names.clone()];
        let name = names
            .get(usize::from(t[5])..)
            .and_then(|n| n.split(|c| *c == 0).next())
            .unwrap_or(b"");
        Local {
            offset: i64::from(i32::from_be_bytes([t[0], t[1], t[2], t[3]])),
            dst: t[4] != 0,
            name: short(name),
        }
    }

    fn after(&self, i: usize) -> Local {
        self.kind(usize::from(self.file.as_bytes()[self.kinds + i]))
    }

    fn at(&self, t: i64) -> Local {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = (low + high) / 2;
            if self.time(middle) <= t {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        match (low, self.rule) {
            (n, Some(rule)) if n == self.count => rule.at(t),
            (0, _) => self.kind(0),
            (n, _) => self.after(n - 1),
        }
    }
}

enum Zone {
    Rule(Rule),
    Database(Database),
}

impl Zone {
    fn at(&self, t: i64) -> Local {
        match self {
            Self::Rule(r) => r.at(t),
            Self::Database(d) => d.at(t),
        }
    }

    /// The last standard time and the last summer time, for the global variables.
    fn both(&self) -> (Local, Local) {
        match self {
            Self::Rule(r) => (r.standard, r.summer.map_or(r.standard, |s| s.0)),
            Self::Database(d) => {
                let find = |dst: bool| {
                    (0..d.count)
                        .rev()
                        .map(|i| d.after(i))
                        .find(|l| l.dst == dst)
                };
                let standard = find(false).unwrap_or_else(|| d.kind(0));
                (standard, find(true).unwrap_or(standard))
            }
        }
    }
}

struct State {
    zone: Zone,
    /// What was asked for, and which file that was then.
    wanted: Line,
    file: (u64, u64, i64, i64),
    ready: bool,
}

static mut STATE: State = State {
    zone: Zone::Rule(Rule {
        standard: UTC,
        summer: None,
    }),
    wanted: Line::new(),
    file: (0, 0, 0, 0),
    ready: false,
};
static LOCK: Lock = Lock::new();

/// A copy of the name that stays as long as the program.
unsafe fn keep(name: &Short) -> *mut c_char {
    static mut NAMES: [Short; 64] = [[0; 16]; 64];
    let names = global(&raw mut NAMES);
    let i = names
        .iter()
        .position(|n| n == name || n[0] == 0)
        .unwrap_or(names.len() - 1);
    names[i] = *name;
    names[i].as_mut_ptr().cast()
}

unsafe fn identity(path: *const c_char) -> (u64, u64, i64, i64) {
    let mut st: libc::stat64 = core::mem::zeroed();
    let e = crate::errno::get();
    let r = crate::calls::stat64(path, &raw mut st);
    set(e);
    if r == 0 {
        (st.st_dev, st.st_ino, st.st_mtime, st.st_mtime_nsec)
    } else {
        (0, 0, 0, 0)
    }
}

/// The file for a name like `Europe/Copenhagen`.
unsafe fn path_of(name: &[u8]) -> Line {
    let mut path = Line::new();
    if name.starts_with(b"/") {
        path.push(name);
        return path;
    }
    let dir = crate::env::getenv(c"TZDIR".as_ptr());
    if !dir.is_null() && *dir != 0 {
        path.push(bytes(dir));
    } else {
        path.push(
            if crate::calls::access(c"/usr/share/zoneinfo".as_ptr(), libc::F_OK) == 0 {
                b"/usr/share/zoneinfo"
            } else {
                b"/etc/zoneinfo"
            },
        );
    }
    path.push(b"/");
    path.push(name);
    path
}

unsafe fn update(again: bool) {
    let s = global(&raw mut STATE);
    if s.ready && !again {
        return;
    }
    let tz = crate::env::getenv(c"TZ".as_ptr());
    let tz = if tz.is_null() { None } else { Some(bytes(tz)) };
    let name = tz.map_or(&b"/etc/localtime"[..], |t| {
        t.strip_prefix(b":").unwrap_or(t)
    });
    let path = path_of(name);
    let file = if name.is_empty() {
        (0, 0, 0, 0)
    } else {
        identity(path.as_ptr())
    };
    if s.ready && s.wanted.as_bytes() == name && s.file == file {
        return;
    }
    let e = crate::errno::get();
    let zone = if name.is_empty()
        || (crate::start::aux(libc::AT_SECURE) != 0
            && tz.is_some()
            && name.contains(&b'/')
            && name.starts_with(b"/"))
    {
        None
    } else {
        let from_file = File::read(path.as_ptr(), 1 << 20)
            .and_then(Database::new)
            .map(Zone::Database);
        // Whatever is no rule is a name for UTC.
        let other = || Rule {
            standard: Local {
                name: Reader(name).name().unwrap_or_default(),
                ..UTC
            },
            summer: None,
        };
        from_file.or_else(|| Some(Zone::Rule(Rule::parse(name).unwrap_or_else(other))))
    };
    set(e);
    s.zone = zone.unwrap_or(Zone::Rule(Rule {
        standard: UTC,
        summer: None,
    }));
    s.wanted = Line::new();
    s.wanted.push(name);
    s.file = file;
    s.ready = true;
    let (standard, summer) = s.zone.both();
    tzname = [keep(&standard.name), keep(&summer.name)];
    timezone = -standard.offset;
    daylight = c_int::from(summer.dst);
}

#[no_mangle]
pub unsafe extern "C" fn tzset() {
    LOCK.lock();
    update(true);
    LOCK.unlock();
}

unsafe fn local(t: i64, out: *mut tm, again: bool) -> *mut tm {
    LOCK.lock();
    update(again);
    let l = global(&raw mut STATE).zone.at(t);
    let zone = keep(&l.name);
    LOCK.unlock();
    let Some(f) = t.checked_add(l.offset).and_then(fields) else {
        set(EOVERFLOW);
        return null_mut();
    };
    *out = f;
    (*out).tm_isdst = c_int::from(l.dst);
    (*out).tm_gmtoff = l.offset;
    (*out).tm_zone = zone;
    out
}

#[no_mangle]
pub unsafe extern "C" fn localtime_r(t: *const time_t, out: *mut tm) -> *mut tm {
    local(*t, out, false)
}

#[no_mangle]
pub unsafe extern "C" fn localtime(t: *const time_t) -> *mut tm {
    static mut RESULT: tm = {
        // SAFETY: a structure of numbers and a pointer.
        unsafe { core::mem::zeroed() }
    };
    local(*t, &raw mut RESULT, true)
}

/// The offset of the last answer. Of two moments that look the same glibc takes the one that is closer to what it had before.
static LAST: AtomicI64 = AtomicI64::new(0);

/// The moment at which a clock on the wall shows this. There may be two of them in autumn, and none in spring.
#[no_mangle]
pub unsafe extern "C" fn mktime(out: *mut tm) -> time_t {
    // Seconds beyond a minute are real ones, that pass while somebody changes the clock.
    let mut whole = *out;
    whole.tm_sec = whole.tm_sec.clamp(0, 59);
    let more = i64::from((*out).tm_sec - whole.tm_sec);
    let Some(wall) = crate::time::seconds(&whole) else {
        set(EOVERFLOW);
        return -1;
    };
    let wanted = (*out).tm_isdst;
    LOCK.lock();
    update(true);
    let zone = &global(&raw mut STATE).zone;
    let t = solve(zone, wall, wanted);
    if let Some(t) = t {
        LAST.store(wall.wrapping_sub(t), Ordering::Relaxed);
    }
    let t = t.map(|t| t + more);
    LOCK.unlock();
    let mut r: tm = core::mem::zeroed();
    let Some(t) = t.filter(|t| !local(*t, &raw mut r, false).is_null()) else {
        set(EOVERFLOW);
        return -1;
    };
    *out = r;
    t
}

fn solve(zone: &Zone, wall: i64, wanted: c_int) -> Option<i64> {
    const TWO_DAYS: i64 = 2 * DAY;
    let before = zone.at(wall.checked_sub(TWO_DAYS)?);
    let after = zone.at(wall.checked_add(TWO_DAYS)?);
    let fits = |l: &Local| zone.at(wall - l.offset).offset == l.offset;
    let is_wanted = |l: &Local| wanted < 0 || l.dst == (wanted > 0);
    // Offsets that are in use around that time.
    let near = [
        zone.at(wall - LAST.load(Ordering::Relaxed)),
        before,
        after,
        zone.at(wall - before.offset),
        zone.at(wall - after.offset),
    ];
    if let Some(l) = near
        .iter()
        .find(|l| fits(l) && is_wanted(&zone.at(wall - l.offset)))
    {
        return Some(wall - l.offset);
    }
    // In the hour that is left out: as if the clock had not been changed yet.
    let t = wall - near.iter().find(|l| fits(l)).unwrap_or(&before).offset;
    if wanted < 0 || zone.at(t).dst == (wanted > 0) {
        return Some(t);
    }
    // Somebody says summer time in winter: the time that it would be, by the nearest summer in ten years.
    const WEEK: i64 = 7 * DAY;
    for i in 1..=520 {
        for l in [zone.at(t - i * WEEK), zone.at(t + i * WEEK)] {
            if l.dst == (wanted > 0) {
                return Some(wall - l.offset);
            }
        }
    }
    Some(if wanted > 0 { t - 3600 } else { t + 3600 })
}
