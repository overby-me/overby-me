use crate::config::path_is_os_mount;
use crate::device_nodes::{devnode_same, encode_devnode_name};
use crate::env_util::secure_getenv;
use crate::errno::errno_is_device_absent;
use crate::extract_word::ExtractFlags;
use crate::initrd_util::in_initrd;
use crate::libmount_util::{MountFs, libmount_parse_fstab};
use crate::parse_util::safe_atoi;
use crate::path_util::{is_device_path, path_equal, path_in_set, path_startswith_set};
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use crate::strv::{strv_join, strv_split_full};
use crate::{Errno, Result};
use std::sync::atomic::{AtomicI8, Ordering};

static CACHED_ENABLED: AtomicI8 = AtomicI8::new(-1);

/// Whether `fstab=` on the kernel command line allows us to look at it.
pub fn fstab_enabled() -> bool {
    match CACHED_ENABLED.load(Ordering::Relaxed) {
        -1 => {}
        b => return b > 0,
    }
    let flags = ProcCmdlineFlags::STRIP_RD_PREFIX | ProcCmdlineFlags::TRUE_WHEN_MISSING;
    let enabled = proc_cmdline_get_bool("fstab", flags).unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to parse fstab= kernel command line option, ignoring"
        );
        None
    });
    fstab_set_enabled(enabled.unwrap_or(true))
}

pub fn fstab_set_enabled(enabled: bool) -> bool {
    CACHED_ENABLED.store(enabled.into(), Ordering::Relaxed);
    enabled
}

/// Empty if there is no fstab, or if it is not to be used.
fn read_fstab() -> Result<Vec<MountFs>> {
    if !fstab_enabled() {
        return Ok(Vec::new());
    }
    match libmount_parse_fstab() {
        Err(Errno::ENOENT) => Ok(Vec::new()),
        r => r,
    }
}

pub fn fstab_has_fstype(fstype: &str) -> Result<bool> {
    Ok(read_fstab()?.iter().any(|fs| fs.fstype == fstype))
}

/// Whether it exists independently of us, i.e. is mounted before we start and stays after we end.
pub fn fstab_is_extrinsic(mount: &str, opts: Option<&str>) -> bool {
    path_in_set(mount, &["/", "/usr", "/etc"])
        || path_is_os_mount(mount)
        || path_startswith_set(
            mount,
            &["/run/initramfs", "/run/nextroot", "/proc", "/sys", "/dev"],
        )
        .is_some()
        || (fstab_test_option(opts, &["x-initrd.mount"]) && !in_initrd())
}

fn fstab_is_same_node(what_fstab: &str, path: &str) -> Result<bool> {
    let node = fstab_node_to_udev_node(what_fstab);
    if path_equal(&node, path) {
        return Ok(true);
    }
    if is_device_path(path) && is_device_path(&node) {
        devnode_same(&node, path)
    } else {
        Ok(false)
    }
}

pub fn fstab_has_mount_point_prefix_strv<T: AsRef<str>>(prefixes: &[T]) -> Result<bool> {
    Ok(read_fstab()?
        .iter()
        .any(|fs| path_startswith_set(&fs.target, prefixes).is_some()))
}

/// Whether there is an entry with this mount point and this device, as far as they are given.
pub fn fstab_is_mount_point_full(mount_point: Option<&str>, path: Option<&str>) -> Result<bool> {
    for fs in read_fstab()? {
        if mount_point.is_some_and(|w| !path_equal(&fs.target, w)) {
            continue;
        }
        let Some(path) = path else { return Ok(true) };
        match fstab_is_same_node(&fs.source, path) {
            Ok(false) => {}
            Err(e) if errno_is_device_absent(e) => {}
            r => return r,
        }
    }
    Ok(false)
}

pub fn fstab_is_mount_point(mount_point: &str) -> Result<bool> {
    fstab_is_mount_point_full(Some(mount_point), None)
}

pub fn fstab_has_node(path: &str) -> Result<bool> {
    fstab_is_mount_point_full(None, Some(path))
}

/// `\,` and `\\` are the only escape sequences, everything else stays as it is.
fn fstab_unescape_option(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(c @ (',' | '\\')) => out.push(c),
            Some(c) => out.extend(['\\', c]),
            None => out.push('\\'),
        }
    }
    out
}

/// What the options say about some names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilteredOptions<'a> {
    /// The last name that was found.
    pub name: Option<&'a str>,
    /// The values, unescaped. From [`fstab_filter_options`] at most one, that of the last match.
    pub values: Vec<String>,
    /// All the other options.
    pub filtered: String,
}

impl FilteredOptions<'_> {
    pub fn value(&self) -> Option<&str> {
        self.values.last().map(String::as_str)
    }
}

fn split_options<'a>(
    opts: Option<&str>,
    names: &[&'a str],
    all_values: bool,
) -> Result<FilteredOptions<'a>> {
    let mut r = FilteredOptions::default();
    let Some(opts) = opts else { return Ok(r) };
    let mut rest = Vec::new();
    for opt in strv_split_full(opts, Some(","), ExtractFlags::UNESCAPE_RELAX)? {
        let found = names.iter().find_map(|name| {
            let x = opt.strip_prefix(name)?;
            let value = x.strip_prefix('=');
            (value.is_some() || (x.is_empty() && !all_values)).then_some((*name, value))
        });
        let Some((name, value)) = found else {
            rest.push(opt);
            continue;
        };
        r.name = Some(name);
        if !all_values {
            r.values.clear();
        }
        r.values.extend(value.map(fstab_unescape_option));
    }
    r.filtered = strv_join(&rest, ",");
    Ok(r)
}

/// Finds the options with these names, with or without a value.
pub fn fstab_filter_options<'a>(
    opts: Option<&str>,
    names: &[&'a str],
) -> Result<FilteredOptions<'a>> {
    split_options(opts, names, false)
}

/// Returns the values of all options with these names, ignoring those without one.
pub fn fstab_filter_options_values<'a>(
    opts: Option<&str>,
    names: &[&'a str],
) -> Result<FilteredOptions<'a>> {
    split_options(opts, names, true)
}

/// The last of the names that is among the options, with or without a value. Never fails.
pub fn fstab_find_option<'a>(opts: Option<&str>, names: &[&'a str]) -> Option<&'a str> {
    let opts = opts?;
    let mut found = None;
    let mut word = 0;
    loop {
        // The next comma that is not escaped.
        let mut end = word;
        while let Some(c) = opts.as_bytes().get(end).filter(|c| **c != b',') {
            end += if *c == b'\\' { 2 } else { 1 };
        }
        let option = opts.get(word..end.min(opts.len())).unwrap_or_default();
        let is_match = |name: &&&str| {
            option
                .strip_prefix(**name)
                .is_some_and(|x| x.is_empty() || x.starts_with('='))
        };
        found = names.iter().find(is_match).copied().or(found);
        if end >= opts.len() {
            return found;
        }
        word = end + 1;
    }
}

pub fn fstab_test_option(opts: Option<&str>, names: &[&str]) -> bool {
    fstab_find_option(opts, names).is_some()
}

/// Which of the two is last, false if there is none of them.
pub fn fstab_test_yes_no_option(opts: Option<&str>, yes: &str, no: &str) -> bool {
    fstab_find_option(opts, &[yes, no]) == Some(yes)
}

/// The priority of a swap area, if there is one.
pub fn fstab_find_pri(opts: Option<&str>) -> Result<Option<i32>> {
    fstab_filter_options(opts, &["pri"])?
        .value()
        .map(safe_atoi)
        .transpose()
}

fn tag_to_udev_node(tagvalue: &str, by: &str) -> String {
    // Quotes around the value are removed, without looking at what is in between.
    let u = ['"', '\'']
        .iter()
        .find_map(|q| tagvalue.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(tagvalue);
    format!("/dev/disk/by-{by}/{}", encode_devnode_name(u))
}

/// Turns `UUID=...` and the like into the path of the symlink udev creates.
pub fn fstab_node_to_udev_node(p: &str) -> String {
    [
        ("LABEL=", "label"),
        ("UUID=", "uuid"),
        ("PARTUUID=", "partuuid"),
        ("PARTLABEL=", "partlabel"),
    ]
    .iter()
    .find_map(|(tag, by)| Some(tag_to_udev_node(p.strip_prefix(tag)?, by)))
    .unwrap_or_else(|| p.into())
}

pub fn fstab_path() -> String {
    secure_getenv("SYSTEMD_FSTAB").unwrap_or_else(|| "/etc/fstab".into())
}

pub fn fstab_is_bind(options: Option<&str>, fstype: Option<&str>) -> bool {
    fstab_test_option(options, &["bind", "rbind"]) || matches!(fstype, Some("bind" | "rbind"))
}

#[cfg(test)]
#[path = "tests/fstab_util.rs"]
mod tests;
