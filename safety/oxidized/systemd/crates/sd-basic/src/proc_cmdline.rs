//! `src/basic/proc-cmdline.c`: options on the kernel command line, or in a container on the one
//! of PID 1. In keys `-` and `_` are the same.

use crate::env_util::{secure_getenv, secure_getenv_bytes};
use crate::extract_word::ExtractFlags;
use crate::fileio::read_full_file;
use crate::initrd_util::in_initrd;
use crate::parse_util::parse_boolean;
use crate::process_util::{ProcessCmdlineFlags, pid_get_cmdline, pid_get_cmdline_strv};
use crate::strv::strv_split_full;
use crate::virt::in_container;
use crate::{Errno, Result};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ProcCmdlineFlags: u32 {
        /// In the initrd only look at options with the prefix `rd.`. Outside of it those are
        /// never looked at.
        const RD_STRICT = 1 << 0;
        /// In the initrd treat `rd.foo` like `foo`, so that callbacks only see the latter.
        const STRIP_RD_PREFIX = 1 << 1;
        /// Accept options without a value.
        const VALUE_OPTIONAL = 1 << 2;
        /// Makes [`proc_cmdline_get_bool`] return true if there is no such option.
        const TRUE_WHEN_MISSING = 1 << 3;
    }
}

/// Leaves out what is an option of PID 1 itself, along with its argument.
pub fn proc_cmdline_filter_pid1_args(argv: &[String]) -> Vec<String> {
    // Of the options without an argument, or with an optional one, there is nothing to know, since
    // the latter are always written with "=".
    const WITH_ARGUMENT: [&str; 14] = [
        "log-level",
        "log-target",
        "unit",
        "bus-introspect",
        "crash-chvt",
        "crash-vt",
        "crash-action",
        "deserialize",
        "default-standard-output",
        "default-standard-error",
        "machine-id",
        "service-watchdogs",
        "exit-code",
        "timeout",
    ];
    const SHORT_WITH_ARGUMENT: u8 = b'z';

    let mut filtered = Vec::new();
    let mut is_argument = false;
    let mut args = argv.iter().skip(1);
    while let Some(a) = args.next() {
        if std::mem::take(&mut is_argument) {
            continue;
        }
        if a == "--" {
            filtered.extend(args.cloned());
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            is_argument = WITH_ARGUMENT.contains(&long);
        } else if let Some(short) = a.strip_prefix('-') {
            is_argument = short.bytes().position(|b| b == SHORT_WITH_ARGUMENT)
                == Some(short.len().wrapping_sub(1));
        } else {
            filtered.push(a.clone());
        }
    }
    filtered
}

fn read_proc_cmdline() -> Result<String> {
    Ok(String::from_utf8_lossy(&read_full_file("/proc/cmdline")?).into_owned())
}

/// `$SYSTEMD_PROC_CMDLINE` overrides it for testing.
pub fn proc_cmdline() -> Result<String> {
    Ok(String::from_utf8_lossy(&proc_cmdline_bytes()?).into_owned())
}

/// The same as it is. The kernel does not care whether it is UTF-8.
pub fn proc_cmdline_bytes() -> Result<Vec<u8>> {
    if let Some(e) = secure_getenv_bytes("SYSTEMD_PROC_CMDLINE") {
        return Ok(e.into_bytes());
    }
    if in_container() {
        return pid_get_cmdline(1, None, ProcessCmdlineFlags::empty()).map(String::into_bytes);
    }
    read_full_file("/proc/cmdline")
}

fn split(s: &str) -> Result<Vec<String>> {
    strv_split_full(
        s,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::RELAX | ExtractFlags::RETAIN_ESCAPE,
    )
}

fn proc_cmdline_strv_internal(filter_pid1_args: bool) -> Result<Vec<String>> {
    if let Some(e) = secure_getenv("SYSTEMD_PROC_CMDLINE") {
        return split(&e);
    }
    if in_container() {
        let args = pid_get_cmdline_strv(1, ProcessCmdlineFlags::empty())?;
        return Ok(if filter_pid1_args {
            proc_cmdline_filter_pid1_args(&args)
        } else {
            args
        });
    }
    split(&read_proc_cmdline()?)
}

pub fn proc_cmdline_strv() -> Result<Vec<String>> {
    proc_cmdline_strv_internal(false)
}

/// `None` if the option is not meant for us.
fn mangle_word(word: &str, flags: ProcCmdlineFlags) -> Option<&str> {
    match word.strip_prefix("rd.") {
        Some(_) if !in_initrd() => None,
        Some(c) if flags.contains(ProcCmdlineFlags::STRIP_RD_PREFIX) => Some(c),
        None if flags.contains(ProcCmdlineFlags::RD_STRICT) && in_initrd() => None,
        _ => Some(word),
    }
}

/// Calls the function with the key and value of every option until it fails.
pub fn proc_cmdline_parse(
    mut parse_item: impl FnMut(&str, Option<&str>) -> Result,
    flags: ProcCmdlineFlags,
) -> Result {
    for word in proc_cmdline_strv_internal(true)? {
        let Some(word) = mangle_word(&word, flags) else {
            continue;
        };
        match word.split_once('=') {
            Some((key, value)) => parse_item(key, Some(value))?,
            None => parse_item(word, None)?,
        }
    }
    Ok(())
}

fn relaxed_equal_char(a: u8, b: u8) -> bool {
    a == b || matches!((a, b), (b'_', b'-') | (b'-', b'_'))
}

/// What follows the prefix.
pub fn proc_cmdline_key_startswith<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len()
        || !s
            .bytes()
            .zip(prefix.bytes())
            .all(|(a, b)| relaxed_equal_char(a, b))
    {
        return None;
    }
    Some(&s[prefix.len()..])
}

pub fn proc_cmdline_key_streq(x: &str, y: &str) -> bool {
    proc_cmdline_key_startswith(x, y) == Some("")
}

/// The value of the last option `key=value`. With `VALUE_OPTIONAL` there is also `Some(None)`, if
/// `key` only occurs as a word of its own.
fn cmdline_get_key(args: &[String], key: &str, flags: ProcCmdlineFlags) -> Option<Option<String>> {
    let mut found = None;
    for word in args.iter().filter_map(|p| mangle_word(p, flags)) {
        let Some(e) = proc_cmdline_key_startswith(word, key) else {
            continue;
        };
        if let Some(value) = e.strip_prefix('=') {
            found = Some(Some(value.to_owned()));
        } else if e.is_empty()
            && flags.contains(ProcCmdlineFlags::VALUE_OPTIONAL)
            && found.is_none()
        {
            found = Some(None);
        }
    }
    found
}

/// The value of `key=value`. For options that may lack one see [`proc_cmdline_get_key_optional`],
/// for ones that never have any [`proc_cmdline_has_key`].
pub fn proc_cmdline_get_key(key: &str, flags: ProcCmdlineFlags) -> Result<Option<String>> {
    if key.is_empty() || flags.contains(ProcCmdlineFlags::VALUE_OPTIONAL) {
        return Err(Errno::EINVAL);
    }
    Ok(cmdline_get_key(&proc_cmdline_strv_internal(true)?, key, flags).flatten())
}

/// Upstream's `proc_cmdline_get_key()` with `VALUE_OPTIONAL`: `Some(None)` for `key` alone.
pub fn proc_cmdline_get_key_optional(
    key: &str,
    flags: ProcCmdlineFlags,
) -> Result<Option<Option<String>>> {
    if key.is_empty() {
        return Err(Errno::EINVAL);
    }
    let args = proc_cmdline_strv_internal(true)?;
    Ok(cmdline_get_key(
        &args,
        key,
        flags | ProcCmdlineFlags::VALUE_OPTIONAL,
    ))
}

/// Upstream's `proc_cmdline_get_key()` without a return parameter: whether there is exactly
/// `key`, without a value.
pub fn proc_cmdline_has_key(key: &str, flags: ProcCmdlineFlags) -> Result<bool> {
    if key.is_empty() || flags.contains(ProcCmdlineFlags::VALUE_OPTIONAL) {
        return Err(Errno::EINVAL);
    }
    let args = proc_cmdline_strv_internal(true)?;
    Ok(args
        .iter()
        .filter_map(|p| mangle_word(p, flags))
        .any(|w| proc_cmdline_key_streq(w, key)))
}

/// `key` alone is true. `None` if there is no such option, unless `TRUE_WHEN_MISSING` is given.
pub fn proc_cmdline_get_bool(key: &str, flags: ProcCmdlineFlags) -> Result<Option<bool>> {
    match proc_cmdline_get_key_optional(key, flags)? {
        Some(Some(v)) => parse_boolean(&v).map(Some),
        Some(None) => Ok(Some(true)),
        None => Ok(flags
            .contains(ProcCmdlineFlags::TRUE_WHEN_MISSING)
            .then_some(true)),
    }
}

/// The values of several options. Unlike all others this also looks at the options of PID 1.
pub fn proc_cmdline_get_key_many<const N: usize>(
    flags: ProcCmdlineFlags,
    keys: &[&str; N],
) -> Result<[Option<String>; N]> {
    let args = proc_cmdline_strv()?;
    let flags = flags - ProcCmdlineFlags::VALUE_OPTIONAL;
    Ok(keys.map(|key| cmdline_get_key(&args, key, flags).flatten()))
}

/// For callbacks of [`proc_cmdline_parse`].
pub fn proc_cmdline_value_missing(key: &str, value: Option<&str>) -> bool {
    if value.is_none() {
        crate::log_warning!("Missing argument for {key}= kernel command line switch, ignoring.");
    }
    value.is_none()
}

#[cfg(test)]
#[path = "tests/proc_cmdline.rs"]
mod tests;
