use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::read_nr_open;
use crate::fileio::read_full_file_string;
use crate::parse_util::{parse_size, safe_atou64};
use crate::string_util::WHITESPACE;
use crate::time::{USEC_INFINITY, USEC_PER_SEC, parse_sec, parse_time};
use crate::{Errno, Result};
use libc::{RLIM_INFINITY, rlim_t, rlimit};

/// The number of resource limits; they are numbered from 0.
pub const RLIMIT_MAX: usize = 16;

type Parser = fn(&str) -> Result<rlim_t>;

/// Limit, name, name in `/proc/PID/limits`, parser.
const RLIMIT_TABLE: [(u32, &str, &str, Parser); RLIMIT_MAX] = [
    (
        libc::RLIMIT_AS,
        "AS",
        "Max address space",
        rlimit_parse_size,
    ),
    (
        libc::RLIMIT_CORE,
        "CORE",
        "Max core file size",
        rlimit_parse_size,
    ),
    (libc::RLIMIT_CPU, "CPU", "Max cpu time", rlimit_parse_sec),
    (
        libc::RLIMIT_DATA,
        "DATA",
        "Max data size",
        rlimit_parse_size,
    ),
    (
        libc::RLIMIT_FSIZE,
        "FSIZE",
        "Max file size",
        rlimit_parse_size,
    ),
    (
        libc::RLIMIT_LOCKS,
        "LOCKS",
        "Max file locks",
        rlimit_parse_u64,
    ),
    (
        libc::RLIMIT_MEMLOCK,
        "MEMLOCK",
        "Max locked memory",
        rlimit_parse_size,
    ),
    (
        libc::RLIMIT_MSGQUEUE,
        "MSGQUEUE",
        "Max msgqueue size",
        rlimit_parse_size,
    ),
    (
        libc::RLIMIT_NICE,
        "NICE",
        "Max nice priority",
        rlimit_parse_nice,
    ),
    (
        libc::RLIMIT_NOFILE,
        "NOFILE",
        "Max open files",
        rlimit_parse_u64,
    ),
    (
        libc::RLIMIT_NPROC,
        "NPROC",
        "Max processes",
        rlimit_parse_u64,
    ),
    (
        libc::RLIMIT_RSS,
        "RSS",
        "Max resident set",
        rlimit_parse_size,
    ),
    (
        libc::RLIMIT_RTPRIO,
        "RTPRIO",
        "Max realtime priority",
        rlimit_parse_u64,
    ),
    (
        libc::RLIMIT_RTTIME,
        "RTTIME",
        "Max realtime timeout",
        rlimit_parse_usec,
    ),
    (
        libc::RLIMIT_SIGPENDING,
        "SIGPENDING",
        "Max pending signals",
        rlimit_parse_u64,
    ),
    (
        libc::RLIMIT_STACK,
        "STACK",
        "Max stack size",
        rlimit_parse_size,
    ),
];

fn entry(resource: u32) -> Option<&'static (u32, &'static str, &'static str, Parser)> {
    RLIMIT_TABLE.iter().find(|e| e.0 == resource)
}

pub fn rlimit_to_string(resource: u32) -> Option<&'static str> {
    entry(resource).map(|e| e.1)
}

pub fn rlimit_from_string(s: &str) -> Option<u32> {
    RLIMIT_TABLE.iter().find(|e| e.1 == s).map(|e| e.0)
}

/// Accepts `RLIMIT_NOFILE` and the setting `LimitNOFILE` too.
pub fn rlimit_from_string_harder(s: &str) -> Option<u32> {
    rlimit_from_string(
        s.strip_prefix("RLIMIT_")
            .or_else(|| s.strip_prefix("Limit"))
            .unwrap_or(s),
    )
}

pub fn rlimits_list(prefix: &str) {
    for resource in 0..RLIMIT_MAX as u32 {
        println!("{prefix}{}", rlimit_to_string(resource).unwrap_or_default());
    }
}

/// `RLIMIT_MAKE_CONST()`: the same soft and hard limit.
pub const fn rlimit_make_const(limit: rlim_t) -> rlimit {
    rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    }
}

pub fn getrlimit(resource: u32) -> Result<rlimit> {
    let mut rl = rlimit_make_const(0);
    // SAFETY: the result is written to a local.
    Errno::result(unsafe { libc::getrlimit(resource, &raw mut rl) }).map(|_| rl)
}

pub fn setrlimit(resource: u32, rlim: &rlimit) -> Result {
    // SAFETY: only reads the struct.
    Errno::result(unsafe { libc::setrlimit(resource, rlim) }).map(drop)
}

/// Sets the limit, or what the hard limit permits of it.
pub fn setrlimit_closest(resource: u32, rlim: &rlimit) -> Result {
    match setrlimit(resource, rlim) {
        Err(Errno::EPERM) => {}
        r => return r,
    }
    let highest = getrlimit(resource)?;
    // Then the refusal has other reasons.
    if highest.rlim_max == RLIM_INFINITY {
        return Err(Errno::EPERM);
    }
    let fixed = rlimit {
        rlim_cur: rlim.rlim_cur.min(highest.rlim_max),
        rlim_max: rlim.rlim_max.min(highest.rlim_max),
    };
    if fixed.rlim_cur == highest.rlim_cur && fixed.rlim_max == highest.rlim_max {
        return Ok(());
    }
    log_debug!(
        "Failed at setting rlimit {} for resource RLIMIT_{}. Will attempt setting value {} instead.",
        rlim.rlim_max,
        rlimit_to_string(resource).unwrap_or("n/a"),
        fixed.rlim_max
    );
    setrlimit(resource, &fixed)
}

/// On failure also tells for which limit.
pub fn setrlimit_closest_all(
    rlim: &[Option<rlimit>; RLIMIT_MAX],
) -> std::result::Result<(), (Errno, u32)> {
    for (i, rl) in rlim.iter().enumerate() {
        if let Some(rl) = rl {
            setrlimit_closest(i as u32, rl).map_err(|e| (e, i as u32))?;
        }
    }
    Ok(())
}

fn finite(u: u64) -> Result<rlim_t> {
    if u == RLIM_INFINITY {
        Err(Errno::ERANGE)
    } else {
        Ok(u)
    }
}

fn rlimit_parse_u64(val: &str) -> Result<rlim_t> {
    if val == "infinity" {
        Ok(RLIM_INFINITY)
    } else {
        finite(safe_atou64(val)?)
    }
}

fn rlimit_parse_size(val: &str) -> Result<rlim_t> {
    if val == "infinity" {
        Ok(RLIM_INFINITY)
    } else {
        finite(parse_size(val, 1024)?)
    }
}

fn rlimit_parse_sec(val: &str) -> Result<rlim_t> {
    match parse_sec(val)? {
        USEC_INFINITY => Ok(RLIM_INFINITY),
        t => finite(t.div_ceil(USEC_PER_SEC)),
    }
}

fn rlimit_parse_usec(val: &str) -> Result<rlim_t> {
    // Both infinities are the same number.
    parse_time(val, 1)
}

/// Either a nice level with a sign, or the raw value, which is 20 minus the nice level. Raw is
/// also the value 0, although no nice level corresponds to it, since it is the kernel's default.
fn rlimit_parse_nice(val: &str) -> Result<rlim_t> {
    if let Some(v) = val.strip_prefix('+') {
        let rl = safe_atou64(v)?;
        if rl >= libc::PRIO_MAX as u64 {
            Err(Errno::ERANGE)
        } else {
            Ok(20 - rl)
        }
    } else if let Some(v) = val.strip_prefix('-') {
        let rl = safe_atou64(v)?;
        if rl > -libc::PRIO_MIN as u64 {
            Err(Errno::ERANGE)
        } else {
            Ok(20 + rl)
        }
    } else {
        let rl = safe_atou64(val)?;
        if rl > (20 - libc::PRIO_MIN) as u64 {
            Err(Errno::ERANGE)
        } else {
            Ok(rl)
        }
    }
}

pub fn rlimit_parse_one(resource: u32, val: &str) -> Result<rlim_t> {
    entry(resource).ok_or(Errno::EINVAL)?.3(val)
}

/// `soft:hard`, or one value for both.
pub fn rlimit_parse(resource: u32, val: &str) -> Result<rlimit> {
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS;
    let mut p = Some(val);
    let soft = extract_first_word(&mut p, Some(":"), flags)?.ok_or(Errno::EINVAL)?;
    let sl = rlimit_parse_one(resource, &soft)?;
    let hard = extract_first_word(&mut p, Some(":"), flags)?;
    if p.is_some_and(|p| !p.is_empty()) {
        return Err(Errno::EINVAL);
    }
    let hl = match hard {
        None => sl,
        Some(hard) => rlimit_parse_one(resource, &hard)?,
    };
    if sl > hl {
        return Err(Errno::EILSEQ);
    }
    Ok(rlimit {
        rlim_cur: sl,
        rlim_max: hl,
    })
}

pub fn rlimit_format(rl: &rlimit) -> String {
    let one = |v: u64| {
        if v == RLIM_INFINITY {
            "infinity".into()
        } else {
            v.to_string()
        }
    };
    if rl.rlim_cur == rl.rlim_max {
        one(rl.rlim_cur)
    } else {
        format!("{}:{}", one(rl.rlim_cur), one(rl.rlim_max))
    }
}

/// Raises the limits as far as possible towards `limit`, or, with `None`, the maximum. Only for
/// programs that never use select().
pub fn rlimit_nofile_bump(limit: Option<u32>) -> Result {
    let limit = limit.unwrap_or_else(read_nr_open).max(3);
    setrlimit_closest(libc::RLIMIT_NOFILE, &rlimit_make_const(limit.into()))
        .map_err(|e| log_debug_errno!(e, "Failed to set RLIMIT_NOFILE"))
}

/// Resets the soft limit to what select() can cope with. Returns whether that changed anything.
pub fn rlimit_nofile_safe() -> Result<bool> {
    let mut rl = getrlimit(libc::RLIMIT_NOFILE)
        .map_err(|e| log_debug_errno!(e, "Failed to query RLIMIT_NOFILE"))?;
    let fd_setsize = libc::FD_SETSIZE as rlim_t;
    if rl.rlim_cur <= fd_setsize {
        return Ok(false);
    }
    // An inherited hard limit beyond the kernel's maximum would be refused.
    rl.rlim_max = rl.rlim_max.min(read_nr_open().into());
    rl.rlim_cur = fd_setsize.min(rl.rlim_max);
    setrlimit(libc::RLIMIT_NOFILE, &rl).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to lower RLIMIT_NOFILE's soft limit to {}",
            rl.rlim_cur
        )
    })?;
    Ok(true)
}

/// 0 is ourselves.
pub fn pid_getrlimit(pid: libc::pid_t, resource: u32) -> Result<rlimit> {
    if pid == 0 || pid == crate::process_util::getpid_cached() {
        return getrlimit(resource);
    }
    let mut rl = rlimit_make_const(0);
    // SAFETY: the result is written to a local.
    match Errno::result(unsafe { libc::prlimit(pid, resource, std::ptr::null(), &raw mut rl) }) {
        Ok(_) => return Ok(rl),
        Err(Errno::EPERM | Errno::EACCES) => {}
        Err(e) => return Err(e),
    }

    // This one is world readable. If it fails nevertheless, the first error is the one that counts.
    let limits =
        read_full_file_string(&format!("/proc/{pid}/limits")).map_err(|_e| Errno::EPERM)?;
    let name = entry(resource).ok_or(Errno::EINVAL)?.2;
    let parse = |s: &str| {
        if s == "unlimited" {
            Ok(RLIM_INFINITY)
        } else {
            safe_atou64(s)
        }
    };
    for line in limits.lines().skip(1) {
        let Some(e) = line.strip_prefix(name).filter(|e| e.starts_with(' ')) else {
            continue;
        };
        let mut words = e
            .split(|c| WHITESPACE.contains(c))
            .filter(|w| !w.is_empty());
        if let (Some(soft), Some(hard)) = (words.next(), words.next()) {
            return Ok(rlimit {
                rlim_cur: parse(soft)?,
                rlim_max: parse(hard)?,
            });
        }
    }
    Err(Errno::ENOTRECOVERABLE)
}

#[cfg(test)]
#[path = "tests/rlimit_util.rs"]
mod tests;
