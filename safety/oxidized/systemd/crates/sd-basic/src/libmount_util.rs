//! `src/shared/libmount-util.c`, with what it needs of libmount: the mount table with the options that only userspace knows about,
//! /etc/fstab, and the names of mount flags.
//!
//! Follows libmount of util-linux 2.42 (Copyright (C) 2009-2025 Karel Zak, LGPL-2.1-or-later). Who wants to hear of changes uses
//! `mount_monitor` of PID 1.

use crate::Result;
use crate::devnum_util::parse_devnum;
use crate::errno::errno_of;
use crate::fstab_util::{fstab_node_to_udev_node, fstab_path};
use crate::mountpoint_util::path_get_mnt_id;
use crate::parse_util::safe_atoi;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use nix::mount::MsFlags;
use nix::sys::stat::{SFlag, stat};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::num::IntErrorKind;

pub const MS_NOSYMFOLLOW: MsFlags = MsFlags::from_bits_retain(0x100);
pub const MS_LAZYTIME: MsFlags = MsFlags::from_bits_retain(1 << 25);

/// A file system in the mount table, or in fstab, where only the fields that are there are set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountFs {
    pub id: i32,
    pub parent: i32,
    pub devno: libc::dev_t,
    /// The directory of the file system that is mounted.
    pub root: String,
    pub target: String,
    /// Options of the mount.
    pub vfs_options: String,
    /// E.g. `shared:1 master:2`.
    pub optional_fields: String,
    pub fstype: String,
    pub source: String,
    /// Options of the file system.
    pub fs_options: String,
    /// Options only userspace knows about, or all options in fstab.
    pub user_options: String,
    pub freq: i32,
    pub passno: i32,
}

impl MountFs {
    /// All options, starting with `ro` if any of them is, else with `rw`.
    pub fn options(&self) -> String {
        let mut l = merge_options(&self.vfs_options, &self.fs_options);
        if !self.user_options.is_empty() {
            if !l.is_empty() {
                l.push(',');
            }
            l.push_str(&self.user_options);
        }
        l
    }

    /// False if something else was mounted on top, so that the path leads elsewhere.
    pub fn id_matches_path(&self) -> Result<bool> {
        let path = &self.target;
        let id = path_get_mnt_id(path)
            .map_err(|e| log_debug_errno!(e, "Failed to get mount ID of '{path}'"))?;
        if id != self.id {
            log_debug!(
                "The mount IDs of '{path}' obtained by libmount and path_get_mnt_id() are different ({} vs {id}).",
                self.id
            );
        }
        Ok(id == self.id)
    }
}

fn merge_options(vfs: &str, fs: &str) -> String {
    if vfs.is_empty() || fs.is_empty() || vfs == fs {
        return if vfs.is_empty() { fs } else { vfs }.into();
    }
    let mut l: Vec<_> = vfs.split(',').chain(fs.split(',')).collect();
    // One flag from each side, as the kernel writes them. libmount leaves any further ones in place.
    let mut read_only = false;
    for _ in 0..2 {
        let Some(i) = ["rw", "ro"]
            .iter()
            .find_map(|flag| l.iter().position(|o| o == flag))
        else {
            break;
        };
        read_only |= l.remove(i) == "ro";
    }
    // Read-only wins, since it takes both to be writable.
    l.insert(0, if read_only { "ro" } else { "rw" });
    l.join(",")
}

/// Undoes the escaping of whitespace and backslashes as three octal digits.
fn unmangle(s: &[u8]) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\'
            && let Some(d) = s.get(i + 1..i + 4)
            && d.iter().all(|c| matches!(c, b'0'..=b'7'))
        {
            out.push(d.iter().fold(0u32, |v, c| v << 3 | u32::from(c - b'0')) as u8);
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn parse_mountinfo_line(line: &[u8]) -> Option<MountFs> {
    let separator = line.windows(3).position(|w| w == b" - ")?;
    let mut head = line[..separator].splitn(7, |b| *b == b' ');
    let number = |s: &[u8]| str::from_utf8(s).ok().and_then(|s| safe_atoi(s).ok());
    let (id, parent) = (number(head.next()?)?, number(head.next()?)?);
    let (major, minor) = str::from_utf8(head.next()?).ok()?.split_once(':')?;
    let devno = libc::makedev(major.parse().ok()?, minor.parse().ok()?);
    let (root, target, vfs_options) = (
        unmangle(head.next()?),
        unmangle(head.next()?),
        unmangle(head.next()?),
    );
    let optional_fields = String::from_utf8_lossy(head.next().unwrap_or_default()).into_owned();

    // The source may be empty.
    let mut tail = line[separator + 3..].splitn(3, |b| *b == b' ');
    let (fstype, source) = (unmangle(tail.next()?), unmangle(tail.next()?));
    let fs_options = unmangle(tail.next().unwrap_or_default().trim_ascii());

    Some(MountFs {
        id,
        parent,
        devno,
        root,
        target,
        vfs_options,
        optional_fields,
        fstype,
        source,
        fs_options,
        ..Default::default()
    })
}

fn devnum_to_node(devno: libc::dev_t) -> Option<String> {
    let uevent = std::fs::read_to_string(format!(
        "/sys/dev/block/{}:{}/uevent",
        libc::major(devno),
        libc::minor(devno)
    ))
    .ok()?;
    let name = uevent.lines().find_map(|l| l.strip_prefix("DEVNAME="))?;
    let node = format!("/dev/{name}");
    // In a container the name can be that of another device, or of none.
    let st = stat(node.as_str()).ok()?;
    (SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFBLK) && st.st_rdev == devno)
        .then_some(node)
}

/// `mnt_guess_system_root()`: the device of the root file system, for which the kernel makes up /dev/root if it mounted it itself.
fn guess_system_root(devno: libc::dev_t) -> Option<String> {
    // That of btrfs is none of a device.
    if libc::major(devno) > 0
        && let Some(node) = devnum_to_node(devno)
    {
        return Some(node);
    }
    let root = proc_cmdline_get_key("root", ProcCmdlineFlags::empty()).ok()??;
    root_to_node(&root)
}

/// What `root=` names, as far as the kernel understands it without an initrd.
fn root_to_node(root: &str) -> Option<String> {
    if let Ok(devno) = parse_devnum(root) {
        return devnum_to_node(devno);
    }
    if let Ok(n) = u32::from_str_radix(root, 16) {
        // new_decode_dev() of the kernel
        return devnum_to_node(libc::makedev(n >> 8 & 0xfff, n & 0xff | n >> 12 & 0xfff00));
    }
    match std::fs::canonicalize(fstab_node_to_udev_node(root)) {
        Ok(node) => node.into_os_string().into_string().ok(),
        // A container does not have the device, but can tell which one it is.
        Err(_) => (!is_tag(root)).then(|| root.to_owned()),
    }
}

/// The mounts in the order of the file: later ones are on top of earlier ones with the same target.
/// Lines that make no sense are skipped.
pub fn parse_mountinfo_data(data: &[u8]) -> Vec<MountFs> {
    let mut l: Vec<_> = data
        .split(|b| *b == b'\n')
        .filter_map(parse_mountinfo_line)
        .collect();
    // In a container there can be many, all of the same file system.
    let mut root = None;
    for fs in l.iter_mut().filter(|fs| fs.source == "/dev/root") {
        if let Some(node) = root.get_or_insert_with(|| guess_system_root(fs.devno)) {
            fs.source.clone_from(node);
        }
    }
    l
}

/// From an open /proc/self/mountinfo, which is read from its beginning.
#[expect(
    clippy::verbose_file_reads,
    reason = "the file is open already, and has no path that we know"
)]
pub fn libmount_parse_mountinfo_file(mut f: &File) -> Result<Vec<MountFs>> {
    let mut data = Vec::new();
    f.rewind()
        .and_then(|()| f.read_to_end(&mut data))
        .map_err(|e| errno_of(&e))?;
    Ok(parse_mountinfo_data(&data))
}

pub fn libmount_parse_mountinfo() -> Result<Vec<MountFs>> {
    Ok(parse_mountinfo_data(
        &std::fs::read("/proc/self/mountinfo").map_err(|e| errno_of(&e))?,
    ))
}

/// With options like `_netdev`, which mount(8) keeps in a file for those who ask.
pub fn libmount_parse_with_utab() -> Result<Vec<MountFs>> {
    let mut l = libmount_parse_mountinfo()?;
    // Without it, or if it cannot be read, there are no such options.
    if let Ok(utab) = std::fs::read(utab_path()) {
        merge_utab(&mut l, &utab);
    }
    Ok(l)
}

/// `mnt_get_utab_path()`
pub fn utab_path() -> String {
    crate::env_util::secure_getenv("LIBMOUNT_UTAB").unwrap_or_else(|| "/run/mount/utab".into())
}

/// A line of utab: `ID=36 SRC=/dev/sda1 TARGET=/a\\040b ROOT=/ OPTS=_netdev`, in any order, and more that nobody needs here.
#[derive(Default)]
struct UtabEntry {
    id: i32,
    source: Option<String>,
    target: Option<String>,
    root: Option<String>,
    options: Option<String>,
    has_attributes: bool,
}

/// `None` if one of the values makes no sense, or if there is none.
fn parse_utab_line(line: &[u8]) -> Option<UtabEntry> {
    let mut e = UtabEntry::default();
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    for word in line.split(|b| *b == b' ') {
        let Some(i) = word.iter().position(|b| *b == b'=') else {
            continue;
        };
        let (key, value) = (&word[..i], &word[i + 1..]);
        let value = value.split(|b| *b == b'\t').next().unwrap_or_default();
        let field = match key {
            b"ID" if e.id == 0 => {
                e.id = str::from_utf8(value).ok()?.parse().ok()?;
                continue;
            }
            b"SRC" => &mut e.source,
            b"TARGET" => &mut e.target,
            b"ROOT" => &mut e.root,
            b"OPTS" => &mut e.options,
            b"ATTRS" => {
                e.has_attributes = true;
                continue;
            }
            _ => continue,
        };
        if field.is_none() {
            *field = Some(unmangle(value)).filter(|v| !v.is_empty());
            field.as_ref()?;
        }
    }
    Some(e)
}

/// Whether the source of a mount stands for a device with this property. mount(8) writes the device itself.
fn is_tag(source: &str) -> bool {
    source
        .split_once('=')
        .is_some_and(|(name, _)| ["LABEL", "UUID", "PARTLABEL", "PARTUUID", "ID"].contains(&name))
}

/// `streq_paths()`: slashes that do not matter are ignored, but nothing else.
fn same_path(a: &str, b: &str) -> bool {
    fn names(path: &str) -> impl Iterator<Item = &str> {
        path.split('/').filter(|name| !name.is_empty())
    }
    a == b || (a.starts_with('/') == b.starts_with('/') && names(a).eq(names(b)))
}

/// Adds the options to the mounts that the lines are about.
fn merge_utab(mounts: &mut [MountFs], utab: &[u8]) {
    let entries: Vec<_> = utab
        .split(|b| *b == b'\n')
        .filter(|line| !line.trim_ascii_start().starts_with(b"#"))
        .filter_map(parse_utab_line)
        .collect();
    if entries.is_empty() {
        return;
    }
    // There can be thousands of both.
    let by_id: HashMap<i32, usize> = mounts
        .iter()
        .enumerate()
        .map(|(i, fs)| (fs.id, i))
        .collect();
    let mut is_merged = vec![false; mounts.len()];
    // The last mount of a directory is the one on top, and the last line the one about it.
    for e in entries.into_iter().rev() {
        let (Some(source), Some(target), Some(root)) = (&e.source, &e.target, &e.root) else {
            continue;
        };
        if is_tag(source) || (e.options.is_none() && !e.has_attributes) {
            continue;
        }
        let found = if e.id > 0 {
            by_id.get(&e.id).copied().filter(|i| !is_merged[*i])
        } else {
            mounts.iter().enumerate().rposition(|(i, fs)| {
                !is_merged[i]
                    && fs.root == *root
                    && same_path(&fs.target, target)
                    && same_path(&fs.source, source)
            })
        };
        if let Some(i) = found {
            is_merged[i] = true;
            mounts[i].user_options = e.options.unwrap_or_default();
        }
    }
}

/// Lines that make no sense are skipped. `ENOENT` if there is no fstab.
pub fn libmount_parse_fstab() -> Result<Vec<MountFs>> {
    let mut f = std::fs::File::open(fstab_path()).map_err(|e| errno_of(&e))?;
    let mut data = Vec::new();
    // libmount does not say why.
    std::io::Read::read_to_end(&mut f, &mut data).map_err(|_e| crate::Errno::EINVAL)?;
    Ok(parse_fstab_data(&data))
}

pub fn parse_fstab_data(data: &[u8]) -> Vec<MountFs> {
    data.split_inclusive(|b| *b == b'\n')
        .filter_map(|line| {
            let nul = line.iter().position(|b| *b == 0);
            let line = match (line.strip_suffix(b"\n"), nul) {
                // libmount takes a line for corrupted if the line break is not in the C string...
                (Some(_), Some(_)) => return None,
                (Some(line), None) => line,
                // ... unless it is the last one, which need not have any.
                (None, nul) => &line[..nul.unwrap_or(line.len())],
            };
            parse_fstab_line(line.strip_suffix(b"\r").unwrap_or(line))
        })
        .collect()
}

fn parse_fstab_line(line: &[u8]) -> Option<MountFs> {
    let blank = |b: &u8| matches!(b, b' ' | b'\t');
    let mut rest = line;
    let mut next = || {
        rest = &rest[rest.iter().take_while(|b| blank(b)).count()..];
        let (word, after) = rest.split_at(rest.iter().take_while(|b| !blank(b)).count());
        rest = after;
        (!word.is_empty()).then_some((word, after.is_empty()))
    };
    let (source, _) = next().filter(|(word, _)| !word.starts_with(b"#"))?;
    let (target, _) = next()?;
    let (fstype, _) = next()?;
    let (user_options, _) = next().unwrap_or_default();
    // strtol(), of which libmount keeps the lower half. A number that is too large is only an error if something follows.
    let mut number = || {
        let Some((word, is_last)) = next() else {
            return Some(0);
        };
        match str::from_utf8(word).ok()?.parse::<i64>() {
            Ok(n) => Some(n as i32),
            Err(_) if !is_last => None,
            Err(e) => match e.kind() {
                IntErrorKind::PosOverflow => Some(i64::MAX as i32),
                IntErrorKind::NegOverflow => Some(i64::MIN as i32),
                _ => None,
            },
        }
    };
    let (freq, passno) = (number()?, number()?);
    Some(MountFs {
        source: unmangle(source),
        target: unmangle(target),
        fstype: unmangle(fstype),
        user_options: unmangle(user_options),
        freq,
        passno,
        ..Default::default()
    })
}

/// Name, flags, and whether the name clears them.
const LINUX_MAP: &[(&str, MsFlags, bool)] = {
    use MsFlags as M;
    &[
        ("ro", M::MS_RDONLY, false),
        ("rw", M::MS_RDONLY, true),
        ("exec", M::MS_NOEXEC, true),
        ("noexec", M::MS_NOEXEC, false),
        ("suid", M::MS_NOSUID, true),
        ("nosuid", M::MS_NOSUID, false),
        ("dev", M::MS_NODEV, true),
        ("nodev", M::MS_NODEV, false),
        ("sync", M::MS_SYNCHRONOUS, false),
        ("async", M::MS_SYNCHRONOUS, true),
        ("dirsync", M::MS_DIRSYNC, false),
        ("remount", M::MS_REMOUNT, false),
        ("bind", M::MS_BIND, false),
        ("rbind", M::MS_BIND.union(M::MS_REC), false),
        ("silent", M::MS_SILENT, false),
        ("loud", M::MS_SILENT, true),
        ("move", M::MS_MOVE, false),
        ("iversion", M::MS_I_VERSION, false),
        ("noiversion", M::MS_I_VERSION, true),
        ("mand", M::MS_MANDLOCK, false),
        ("nomand", M::MS_MANDLOCK, true),
        ("atime", M::MS_NOATIME, true),
        ("noatime", M::MS_NOATIME, false),
        ("diratime", M::MS_NODIRATIME, true),
        ("nodiratime", M::MS_NODIRATIME, false),
        ("relatime", M::MS_RELATIME, false),
        ("norelatime", M::MS_RELATIME, true),
        ("strictatime", M::MS_STRICTATIME, false),
        ("nostrictatime", M::MS_STRICTATIME, true),
        ("lazytime", MS_LAZYTIME, false),
        ("nolazytime", MS_LAZYTIME, true),
        ("symfollow", MS_NOSYMFOLLOW, true),
        ("nosymfollow", MS_NOSYMFOLLOW, false),
        ("unbindable", M::MS_UNBINDABLE, false),
        ("runbindable", M::MS_UNBINDABLE.union(M::MS_REC), false),
        ("private", M::MS_PRIVATE, false),
        ("rprivate", M::MS_PRIVATE.union(M::MS_REC), false),
        ("slave", M::MS_SLAVE, false),
        ("rslave", M::MS_SLAVE.union(M::MS_REC), false),
        ("shared", M::MS_SHARED, false),
        ("rshared", M::MS_SHARED.union(M::MS_REC), false),
    ]
};

/// Applies the option to the flags. False if it is not about flags.
pub fn mount_option_apply_flag(option: &str, flags: &mut MsFlags) -> bool {
    let Some((_, id, invert)) = LINUX_MAP.iter().find(|(name, ..)| *name == option) else {
        return false;
    };
    flags.set(*id, !invert);
    true
}

/// The flags among the options.
pub fn mount_options_to_flags(options: &str) -> MsFlags {
    let mut flags = MsFlags::empty();
    for option in options.split(',') {
        mount_option_apply_flag(option, &mut flags);
    }
    flags
}

#[cfg(test)]
#[path = "tests/libmount_util.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/libmount_oracle.rs"]
mod oracle;

#[cfg(test)]
#[path = "tests/libmount_upstream.rs"]
mod upstream;
