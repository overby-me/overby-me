//! The format of state passed across re-execution and to the executor: `key=value` lines, ended by
//! an empty line. The text is built in a `String` that takes the place of the `FILE*`.
//!
//! The `serialize_*()` functions return whether they wrote anything.

use crate::env_util::strv_env_replace;
use crate::escape::{UnescapeFlags, cunescape, xescape};
use crate::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use crate::fdset::FdSet;
use crate::fileio::{LONG_LINE_MAX, read_stripped_line};
use crate::hexdecoct::{base64mem, hexmem};
use crate::id128::Id128;
use crate::image_policy::{ImagePolicy, image_policy_to_string};
use crate::io_util::loop_write;
use crate::memfd_util::{MFD_ALLOW_SEALING, memfd_new_full, memfd_set_sealed};
use crate::parse_util::{parse_fd, parse_pid, safe_atou64};
use crate::pidref::{PidRef, pidref_is_set, pidref_set_pid, pidref_set_pidfd_consume};
use crate::string_util::yes_no;
use crate::time::{DualTimestamp, RateLimit, USEC_INFINITY, Usec};
use crate::{Errno, Result};
use std::fmt::Display;
use std::io::BufRead;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// The value must not contain newlines, see [`serialize_item_escaped`].
pub fn serialize_item<'a>(
    f: &mut String,
    key: &str,
    value: impl Into<Option<&'a str>>,
) -> Result<bool> {
    let Some(value) = value.into() else {
        return Ok(false);
    };
    // Whoever reads this back has a limit on the length of lines.
    if key.len() + 1 + value.len() + 1 > LONG_LINE_MAX {
        log_warning!("Attempted to serialize overly long item '{key}', refusing.");
        return Err(Errno::EINVAL);
    }
    f.push_str(key);
    f.push('=');
    f.push_str(value);
    f.push('\n');
    Ok(true)
}

pub fn serialize_item_escaped<'a>(
    f: &mut String,
    key: &str,
    value: impl Into<Option<&'a str>>,
) -> Result<bool> {
    match value.into() {
        Some(value) => serialize_item(f, key, xescape(value, " ").as_str()),
        None => Ok(false),
    }
}

/// `value` is typically `format_args!()`.
pub fn serialize_item_format(f: &mut String, key: &str, value: impl Display) -> Result<bool> {
    serialize_item(f, key, value.to_string().as_str())
}

pub fn serialize_item_tristate(f: &mut String, key: &str, value: Option<bool>) -> Result<bool> {
    value.map_or(Ok(false), |b| serialize_item_format(f, key, i32::from(b)))
}

pub fn serialize_item_hexmem(f: &mut String, key: &str, p: &[u8]) -> Result<bool> {
    if p.is_empty() {
        Ok(false)
    } else {
        serialize_item(f, key, hexmem(p).as_str())
    }
}

pub fn serialize_item_base64mem(f: &mut String, key: &str, p: &[u8]) -> Result<bool> {
    if p.is_empty() {
        Ok(false)
    } else {
        serialize_item(f, key, base64mem(p).as_str())
    }
}

fn put_dup(fds: &mut FdSet, fd: BorrowedFd<'_>) -> Result<i32> {
    fds.put_dup(fd)
        .map_err(|e| log_error_errno!(e, "Failed to add file descriptor to serialization set"))
}

/// Adds a duplicate to the set and writes its number.
pub fn serialize_fd<'a>(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    fd: impl Into<Option<BorrowedFd<'a>>>,
) -> Result<bool> {
    let Some(fd) = fd.into() else {
        return Ok(false);
    };
    let copy = put_dup(fds, fd)?;
    serialize_item_format(f, key, copy)
}

pub fn serialize_fd_many(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    fd_array: &[BorrowedFd<'_>],
) -> Result<bool> {
    if fd_array.is_empty() {
        return Ok(false);
    }
    let copies = fd_array
        .iter()
        .map(|fd| Ok(put_dup(fds, *fd)?.to_string()))
        .collect::<Result<Vec<_>>>()?;
    serialize_item(f, key, copies.join(" ").as_str())
}

pub fn serialize_usec(f: &mut String, key: &str, usec: Usec) -> Result<bool> {
    if usec == USEC_INFINITY {
        Ok(false)
    } else {
        serialize_item_format(f, key, usec)
    }
}

pub fn serialize_dual_timestamp(f: &mut String, key: &str, t: &DualTimestamp) -> Result<bool> {
    if !t.is_set() {
        return Ok(false);
    }
    serialize_item_format(f, key, format_args!("{} {}", t.realtime, t.monotonic))
}

/// One line each. Goes on after an error and returns the first one.
pub fn serialize_strv<T: AsRef<str>>(f: &mut String, key: &str, l: &[T]) -> Result<bool> {
    let mut ret = Ok(false);
    for i in l {
        let r = serialize_item_escaped(f, key, i.as_ref());
        if ret == Ok(false) || (r.is_err() && ret.is_ok()) {
            ret = r;
        }
    }
    ret
}

/// Not escaped, the elements must not contain newlines.
pub fn serialize_string_set<T: AsRef<str>>(
    f: &mut String,
    key: &str,
    s: impl IntoIterator<Item = T>,
) -> Result<bool> {
    let mut any = false;
    for e in s {
        serialize_item(f, key, e.as_ref())?;
        any = true;
    }
    Ok(any)
}

pub fn serialize_id128(f: &mut String, key: &str, id: Id128) -> Result<bool> {
    if id.is_null() {
        Ok(false)
    } else {
        serialize_item_format(f, key, id)
    }
}

pub fn serialize_image_policy(f: &mut String, key: &str, p: Option<&ImagePolicy>) -> Result<bool> {
    if p.is_none() {
        return Ok(false);
    }
    serialize_item(f, key, image_policy_to_string(p, false).as_str())
}

pub fn serialize_pidref(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    pidref: &PidRef,
) -> Result<bool> {
    if !pidref_is_set(pidref) {
        return Ok(false);
    }
    // The bare PID always follows, for older versions; and the PID goes along with the pidfd,
    // since it cannot be determined from that anymore once the process was reaped.
    if let Some(fd) = pidref.pidfd() {
        let copy = put_dup(fds, fd)?;
        serialize_item_format(f, key, format_args!("@{copy}:{}", pidref.pid))?;
    }
    serialize_item_format(f, key, pidref.pid)
}

pub fn serialize_ratelimit(f: &mut String, key: &str, rl: &RateLimit) -> Result<bool> {
    serialize_item_format(
        f,
        key,
        format_args!("{} {} {} {}", rl.begin, rl.interval, rl.num, rl.burst),
    )
}

pub fn serialize_bool(f: &mut String, key: &str, b: bool) -> Result<bool> {
    serialize_item(f, key, yes_no(b))
}

/// Writes nothing for false.
pub fn serialize_bool_elide(f: &mut String, key: &str, b: bool) -> Result<bool> {
    if b {
        serialize_bool(f, key, b)
    } else {
        Ok(false)
    }
}

/// The next line without surrounding whitespace, `None` at the end marker or the end of the file.
/// `&mut text.as_bytes()` does for text in memory.
pub fn deserialize_read_line(f: &mut impl BufRead) -> Result<Option<String>> {
    let line = read_stripped_line(f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read serialization line"))?;
    Ok(line.filter(|l| !l.is_empty()))
}

/// Takes the descriptor out of the set.
pub fn deserialize_fd(fds: &mut FdSet, value: &str) -> Result<OwnedFd> {
    let parsed = parse_fd(value).inspect_err(|r| {
        log_debug_errno_field!(r, "Failed to parse file descriptor serialization: {value}");
    })?;
    fds.remove(parsed)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire fd from serialization fds"))
}

/// `EINVAL` unless there are exactly `n`.
pub fn deserialize_fd_many(fds: &mut FdSet, value: &str, n: usize) -> Result<Vec<OwnedFd>> {
    let mut fd_array = Vec::with_capacity(n);
    let mut p = Some(value);
    while let Some(w) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        if fd_array.len() >= n {
            return Err(Errno::EINVAL);
        }
        fd_array.push(deserialize_fd(fds, &w)?);
    }
    if fd_array.len() < n {
        Err(Errno::EINVAL)
    } else {
        Ok(fd_array)
    }
}

/// Appends to the list.
pub fn deserialize_strv(value: &str, l: &mut Vec<String>) -> Result {
    l.push(cunescape(value, UnescapeFlags::empty())?);
    Ok(())
}

pub fn deserialize_usec(value: &str) -> Result<Usec> {
    safe_atou64(value).map_err(|e| log_debug_errno!(e, "Failed to parse usec value \"{value}\""))
}

/// `%lu` of sscanf(), except that negative numbers are refused.
fn scan_u64(p: &mut &str) -> Option<u64> {
    let s = p.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    let s = s.strip_prefix('+').unwrap_or(s);
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    *p = &s[n..];
    Some(s[..n].parse().unwrap_or(u64::MAX))
}

pub fn deserialize_dual_timestamp(value: &str) -> Result<DualTimestamp> {
    let mut p = value;
    let (Some(realtime), Some(monotonic)) = (scan_u64(&mut p), scan_u64(&mut p)) else {
        log_debug!("Failed to parse dual timestamp value \"{value}\".");
        return Err(Errno::EINVAL);
    };
    if !p.is_empty() {
        return Err(Errno::EINVAL);
    }
    Ok(DualTimestamp {
        realtime,
        monotonic,
    })
}

/// Sets one variable in the environment block.
pub fn deserialize_environment(value: &str, list: &mut Vec<String>) -> Result {
    let unescaped = cunescape(value, UnescapeFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to unescape"))?;
    strv_env_replace(list, &unescaped)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to append environment variable"))
}

pub fn deserialize_pidref(fds: &mut FdSet, value: &str) -> Result<PidRef> {
    let pid_from = |s: &str| {
        parse_pid(s).inspect_err(|errno| {
            log_debug_errno_field!(errno, "Failed to parse PID: {s}");
        })
    };
    let r = if let Some(e) = value.strip_prefix('@') {
        let [fdstr, pidstr] = extract_many_words(&mut Some(e), Some(":"), ExtractFlags::empty())
            .map_err(|error| log_debug_errno!(error, "Failed to deserialize pidref '{e}'"))?;
        let Some(fdstr) = fdstr else {
            log_debug!("Cannot deserialize pidref from empty string.");
            return Err(Errno::EINVAL);
        };
        let fd = deserialize_fd(fds, &fdstr)?;
        match pidstr {
            Some(pidstr) => {
                return Ok(PidRef {
                    pid: pid_from(&pidstr)?,
                    fd: Some(fd),
                    ..PidRef::NULL
                });
            }
            // Up to 255.4 only the pidfd was written.
            None => pidref_set_pidfd_consume(fd),
        }
    } else {
        pidref_set_pid(pid_from(value)?)
    };
    r.map_err(|e| log_debug_errno!(e, "Failed to initialize pidref"))
}

/// Restores the state of the limit. The counter is only kept if the configuration did not change.
pub fn deserialize_ratelimit(rl: &mut RateLimit, name: &str, value: &str) {
    let mut p = value;
    let mut next = || scan_u64(&mut p);
    let (Some(begin), Some(interval), Some(num), Some(burst)) = (next(), next(), next(), next())
    else {
        log_notice!("Failed to parse {name}, ignoring: {value}");
        return;
    };
    rl.num = if interval == rl.interval && burst == u64::from(rl.burst) {
        num as u32
    } else {
        0
    };
    rl.begin = begin;
}

pub fn open_serialization_fd(ident: &str) -> Result<OwnedFd> {
    let fd = memfd_new_full(Some(ident), MFD_ALLOW_SEALING)?;
    log_debug!("Serializing {ident} to memfd.");
    Ok(fd)
}

/// Rewinds and seals.
pub fn finish_serialization_fd(fd: BorrowedFd<'_>) -> Result {
    nix::unistd::lseek(fd, 0, nix::unistd::Whence::SeekSet)?;
    memfd_set_sealed(fd)
}

/// The place of `open_serialization_file()` and `finish_serialization_file()`: a sealed memfd with
/// the text, positioned at its start.
pub fn serialization_to_fd(ident: &str, f: &str) -> Result<OwnedFd> {
    let fd = open_serialization_fd(ident)?;
    loop_write(fd.as_fd(), f)?;
    finish_serialization_fd(fd.as_fd())?;
    Ok(fd)
}

#[cfg(test)]
#[path = "tests/serialize.rs"]
mod tests;
