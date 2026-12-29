//! `src/udev/udev-node.c`: the symlinks to device nodes, and the permissions of the nodes.
//!
//! Several devices may want the same symlink. For each symlink there is a directory below /run/udev/links/ with an
//! entry for every device that claims it, itself a symlink to `PRIORITY:DEVNODE`, and the highest priority wins.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use indexmap::IndexMap;
use nix::dir::Dir;
use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{Mode, fstat, lstat};
use nix::unistd::{AccessFlags, UnlinkatFlags, access, symlinkat, unlink, unlinkat};
use sd_basic::chase::{ChaseFlags, chase_and_stat_full};
use sd_basic::devnum_util::device_path_make_major_minor;
use sd_basic::dirent_util::read_entries_all;
use sd_basic::errno::errno_is_device_absent_or_empty;
use sd_basic::escape::xescape;
use sd_basic::fs_util::{
    SymlinkFlags, fchmod_and_chown, futimens_opath, open_mkdir, readlinkat_malloc, rmdir_parents,
    symlinkat_atomic_full,
};
use sd_basic::hexdecoct::urlsafe_base64char;
use sd_basic::label_util::LabelFixFlags;
use sd_basic::lock_util::{LockFile, make_lock_file};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::mkdir::{mkdir_p, mkdir_parents, mkdir_parents_label};
use sd_basic::parse_util::safe_atoi;
use sd_basic::path_util::{
    empty_or_root, path_is_normalized, path_join, path_simplify, path_startswith,
};
use sd_basic::selinux_util::{mac_selinux_apply_fd, mac_selinux_fix_full};
use sd_basic::siphash24::siphash24_string;
use sd_basic::smack_util::{SmackAttr, mac_smack_apply_fd};
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::user_util::{GID_INVALID, UID_INVALID};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_full_errno, log_warning};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_error, log_device_full_errno,
    log_device_full_errno_field, log_device_warning_errno,
};

const UDEV_NODE_HASH_KEY: [u8; 16] = [
    0xb9, 0x6a, 0xf1, 0xce, 0x40, 0x31, 0x44, 0x1a, 0x9e, 0x19, 0xec, 0x8b, 0xae, 0xf3, 0xe3, 0x2f,
];

/// `sizeof(char[NAME_MAX+1])`
const NAME_SIZE: usize = libc::FILENAME_MAX as usize / 16;

fn node_remove_symlink(dev: &Device, slink: &str) -> Result {
    match unlink(slink) {
        Err(e) if e != Errno::ENOENT => {
            return Err(log_device_debug_errno!(
                dev,
                e,
                "Failed to remove '{slink}'"
            ));
        }
        _ => {}
    }
    let _ = rmdir_parents(slink, "/dev");
    Ok(())
}

fn node_create_symlink(dev: &Device, devnode: Option<&str>, slink: &str) -> Result {
    let devnode = match devnode {
        Some(devnode) => devnode.to_owned(),
        None => dev
            .devname()
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?,
    };

    match lstat(slink) {
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFLNK => {
            log_device_debug!(
                dev,
                "Conflicting inode '{slink}' found, symlink to '{devnode}' will not be created."
            );
            return Err(Errno::EEXIST);
        }
        Err(e) if e != Errno::ENOENT => {
            return Err(log_device_debug_errno!(
                dev,
                e,
                "Failed to lstat() '{slink}'"
            ));
        }
        _ => {}
    }

    mkdir_parents_label(slink, 0o755).map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to create parent directory of '{slink}'")
    })?;

    symlinkat_atomic_full(
        &devnode,
        AT_FDCWD,
        slink,
        SymlinkFlags::MAKE_RELATIVE | SymlinkFlags::LABEL,
    )
    .map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to create symlink '{slink}' to '{devnode}'")
    })?;
    log_device_debug!(dev, "Successfully created symlink '{slink}' to '{devnode}'");
    Ok(())
}

/// Priority and device node of the entry `id`. `ENODEV` if there is none, or the node is gone.
fn stack_directory_read_one(dir: BorrowedFd, id: &str) -> Result<(i32, String)> {
    let buf = readlinkat_malloc(dir, id)
        .map_err(|e| if e == Errno::ENOENT { Errno::ENODEV } else { e })?;
    let (priority, devnode) = buf
        .split_once(':')
        .filter(|(p, _)| !p.is_empty())
        .ok_or(Errno::EINVAL)?;
    // The node may vanish after this check, but then there will be a uevent. This only shortens the time in which the
    // symlink points to nothing.
    if access(devnode, AccessFlags::F_OK).is_err() {
        return Err(Errno::ENODEV);
    }
    Ok((safe_atoi(priority)?, devnode.to_owned()))
}

/// The device node with the highest priority. With `add` our own device is a candidate.
fn stack_directory_find_prioritized_devnode(
    dev: &Device,
    dirfd: &OwnedFd,
    add: bool,
) -> Result<Option<String>> {
    let mut best = if add {
        Some((dev.devlink_priority()?, dev.devname()?))
    } else {
        None
    };

    let mut dir = Dir::openat(
        dirfd,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let id = dev.device_id()?;
    for entry in read_entries_all(&mut dir)? {
        // Dot files are temporary.
        let Some(name) = entry.name().filter(|n| !n.starts_with('.') && *n != id) else {
            continue;
        };
        match stack_directory_read_one(dirfd.as_fd(), name) {
            Err(Errno::ENODEV) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to read '{name}', ignoring");
            }
            Ok(found) => {
                if best.as_ref().is_none_or(|b| found.0 > b.0) {
                    best = Some(found);
                }
            }
        }
    }
    Ok(best.map(|(_, devnode)| devnode))
}

fn link_search_and_update(dev: &Device, slink: &str, dirfd: &OwnedFd, add: bool) -> Result {
    let devnode = stack_directory_find_prioritized_devnode(dev, dirfd, add).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to determine device node with the highest priority for '{slink}'"
        )
    })?;
    if let Some(devnode) = devnode {
        return node_create_symlink(dev, Some(&devnode), slink);
    }
    log_device_debug!(dev, "No reference left for '{slink}', removing");
    node_remove_symlink(dev, slink)
}

fn stack_directory_update(dev: &Device, dirfd: &OwnedFd, add: bool) -> Result {
    let id = dev.device_id()?;
    if !add {
        return match unlinkat(dirfd, id.as_str(), UnlinkatFlags::NoRemoveDir) {
            Err(Errno::ENOENT) => Ok(()),
            r => r,
        };
    }
    let devname = dev.devname()?;
    let data = format!("{}:{devname}", dev.devlink_priority()?);
    if readlinkat_malloc(dirfd.as_fd(), &id).is_ok_and(|old| old == data) {
        return Ok(());
    }
    let _ = unlinkat(dirfd, id.as_str(), UnlinkatFlags::NoRemoveDir);
    symlinkat(data.as_str(), dirfd, id.as_str())
}

/// A file name for a path, of less than `size` bytes. If that is not enough a hash replaces the end.
pub fn udev_node_escape_path(src: &str, size: usize) -> Vec<u8> {
    let mut dest = Vec::new();
    for b in src.bytes() {
        let one = [b];
        let escaped: &[u8] = match b {
            b'/' => b"\\x2f",
            b'\\' => b"\\x5c",
            _ => &one,
        };
        if dest.len() + escaped.len() > size - 12 {
            let h = siphash24_string(src, &UDEV_NODE_HASH_KEY);
            // Upstream does not initialize what is between the text and the hash, which are at most 3 bytes.
            dest.resize(size - 12, 0);
            dest.extend(
                (0..=10)
                    .rev()
                    .map(|k| urlsafe_base64char((h >> (k * 6) & 63) as u8)),
            );
            return dest;
        }
        dest.extend_from_slice(escaped);
    }
    dest
}

fn stack_directory_get_name(slink: &str) -> Result<String> {
    let s = path_simplify(slink);
    if !path_is_normalized(&s) {
        return Err(Errno::EINVAL);
    }
    let name = path_startswith(&s, "/dev")
        .filter(|n| !empty_or_root(Some(n)))
        .ok_or(Errno::EINVAL)?;
    let mut escaped = udev_node_escape_path(name, NAME_SIZE);
    escaped.truncate(
        escaped
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(escaped.len()),
    );
    // A character may have been cut in half in front of the hash.
    String::from_utf8(escaped).ok().ok_or(Errno::EINVAL)
}

/// The directory with the entries of a symlink. It is removed again if it is empty in the end, before the lock is
/// given up.
struct StackDirectory {
    path: String,
    fd: OwnedFd,
    _lock: LockFile,
}

impl Drop for StackDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.path);
    }
}

fn stack_directory_open_and_lock(dev: &Device, slink: &str) -> Result<StackDirectory> {
    let name = stack_directory_get_name(slink).map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to build stack directory name for '{slink}'")
    })?;
    for dir in ["/run/udev/links/", "/run/udev/links.lock/"] {
        mkdir_p(dir, 0o755)
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to create '{dir}'"))?;
    }

    let lockname = path_join(&["/run/udev/links.lock/", &name]);
    let lock = make_lock_file(&lockname, libc::LOCK_EX)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to create and lock '{lockname}'"))?;

    // Not before the lock is taken, or another worker may remove the directory.
    let path = path_join(&["/run/udev/links/", &name]);
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_RDONLY;
    let fd = open_mkdir(&path, flags, 0o755)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to open stack directory '{path}'"))?;
    Ok(StackDirectory {
        path,
        fd,
        _lock: lock,
    })
}

/// ID and priority of the device a symlink points to.
fn node_get_current(slink: &str, dirfd: &OwnedFd) -> Result<(String, i32)> {
    let id = Device::new_from_devname(slink)?.device_id()?;
    let (priority, _) = stack_directory_read_one(dirfd.as_fd(), &id)?;
    Ok((id, priority))
}

fn link_update(dev: &Device, slink: &str, add: bool) -> Result {
    let dir = stack_directory_open_and_lock(dev, slink)?;

    let current = if add {
        match node_get_current(slink, &dir.fd) {
            Err(e) if errno_is_device_absent_or_empty(e) => None,
            r => Some(r.map_err(|e| {
                log_device_debug_errno!(
                    dev,
                    e,
                    "Failed to get the current device node priority for '{slink}'"
                )
            })?),
        }
    } else {
        None
    };

    stack_directory_update(dev, &dir.fd, add).map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to update stack directory for '{slink}'")
    })?;

    if !add {
        // The device number may have been reused by now, so the ID of the device behind the symlink says nothing. If
        // it points to the node of another device, that one takes care of it.
        let (target, st) = match chase_and_stat_full(slink, None, ChaseFlags::empty()) {
            Err(e) => {
                if e != Errno::ENOENT {
                    log_device_debug_errno!(dev, e, "Failed to chase and stat '{slink}', ignoring");
                }
                return link_search_and_update(dev, slink, &dir.fd, add);
            }
            Ok(r) => r,
        };
        let node = dev
            .devname()
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?;
        if node != target {
            // A user may have changed the symlink.
            if path_startswith(&target, "/dev/").is_none() {
                log_device_debug!(
                    dev,
                    "Symbolic link '{slink}' points to '{target}' which is outside of '/dev/', updating it."
                );
            } else if !matches!(st.st_mode & libc::S_IFMT, libc::S_IFBLK | libc::S_IFCHR) {
                log_device_debug!(
                    dev,
                    "Symbolic link '{slink}' points to '{target}' which is not a device node, updating it."
                );
            } else {
                return Ok(());
            }
        }
        return link_search_and_update(dev, slink, &dir.fd, add);
    }

    let Some((current_id, current_priority)) = current else {
        return link_search_and_update(dev, slink, &dir.fd, add);
    };
    let id = dev
        .device_id()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device id"))?;
    let priority = dev
        .devlink_priority()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get devlink priority"))?;

    if current_id == id {
        if current_priority <= priority {
            return Ok(());
        }
        // Another device may have the highest priority now.
        return link_search_and_update(dev, slink, &dir.fd, add);
    }
    if current_priority > priority {
        return Ok(());
    }
    node_create_symlink(dev, None, slink)
}

/// `/dev/block/MAJOR:MINOR` or `/dev/char/MAJOR:MINOR`
fn device_get_devpath_by_devnum(dev: &Device) -> Result<String> {
    let devnum = dev.devnum()?;
    let mode = if dev.in_subsystem(&["block"])? {
        libc::S_IFBLK
    } else {
        libc::S_IFCHR
    };
    device_path_make_major_minor(mode, devnum)
}

/// Creates the symlinks of the device, and removes those that it had in `dev_old` only.
pub fn udev_node_update(dev: &Device, dev_old: Option<&Device>) -> Result {
    for devlink in dev_old.map(Device::devlinks).unwrap_or_default() {
        if dev.has_devlink(&devlink) {
            continue;
        }
        log_device_debug!(
            dev,
            "Removing/updating old device symlink '{devlink}', which is no longer belonging to this device."
        );
        if let Err(e) = link_update(dev, &devlink, false) {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to remove/update device symlink '{devlink}', ignoring"
            );
        }
    }

    for devlink in dev.devlinks() {
        if let Err(e) = link_update(dev, &devlink, true) {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to create/update device symlink '{devlink}', ignoring"
            );
        }
    }

    let filename = device_get_devpath_by_devnum(dev)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device path"))?;
    node_create_symlink(dev, None, &filename).map_err(|e| {
        log_device_warning_errno!(dev, e, "Failed to create device symlink '{filename}'")
    })
}

pub fn udev_node_remove(dev: &Device) -> Result {
    for devlink in dev.devlinks() {
        if let Err(e) = link_update(dev, &devlink, false) {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to remove/update device symlink '{devlink}', ignoring"
            );
        }
    }
    let filename = device_get_devpath_by_devnum(dev)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device path"))?;
    node_remove_symlink(dev, &filename)
}

/// Who may use a device node. All of it is optional.
#[derive(Clone, Copy)]
struct Permissions<'a> {
    apply_mac: bool,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    seclabel_list: Option<&'a IndexMap<String, String>>,
}

fn udev_node_apply_permissions_impl(
    dev: Option<&Device>,
    node_fd: BorrowedFd,
    devnode: &str,
    p: Permissions,
) -> Result {
    let Permissions {
        apply_mac,
        mut mode,
        uid,
        gid,
        seclabel_list,
    } = p;
    let stats = fstat(node_fd)
        .map_err(|e| log_device_debug_errno!(dev, e, "cannot stat() node {devnode}"))?;

    // A group without a mode is meant to have access.
    if mode == MODE_INVALID && gid != GID_INVALID && gid > 0 {
        mode = 0o660;
    }

    let apply_mode = mode != MODE_INVALID && stats.st_mode & 0o777 != mode & 0o777;
    let apply_uid = uid != UID_INVALID && stats.st_uid != uid;
    let apply_gid = gid != GID_INVALID && stats.st_gid != gid;

    if apply_mode || apply_uid || apply_gid || apply_mac {
        let shown = format!(
            "uid={}, gid={}, mode={:#o}",
            if uid == UID_INVALID {
                stats.st_uid
            } else {
                uid
            },
            if gid == GID_INVALID {
                stats.st_gid
            } else {
                gid
            },
            crate::udev_node::Octal(if mode == MODE_INVALID {
                stats.st_mode & 0o777
            } else {
                mode & 0o777
            })
        );
        let level = |e| {
            if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_ERR
            }
        };
        if apply_mode || apply_uid || apply_gid {
            log_device_debug!(dev, "Setting permissions {devnode}, {shown}");
            if let Err(e) = fchmod_and_chown(node_fd, mode, uid, gid) {
                log_device_full_errno!(
                    dev,
                    level(e),
                    e,
                    "Failed to set owner/mode of {devnode} to {shown}"
                );
            }
        } else {
            log_device_debug!(dev, "Preserve permissions of {devnode}, {shown}");
        }

        let (mut selinux, mut smack) = (false, false);
        for (name, label) in seclabel_list.into_iter().flatten() {
            let (what, r) = match name.as_str() {
                "selinux" => {
                    selinux = true;
                    (
                        "SELinux",
                        mac_selinux_apply_fd(node_fd, Some(devnode), label),
                    )
                }
                "smack" => {
                    smack = true;
                    (
                        "SMACK",
                        mac_smack_apply_fd(node_fd, SmackAttr::Access, Some(label)),
                    )
                }
                _ => {
                    log_device_error!(
                        dev,
                        "SECLABEL: unknown subsystem, ignoring '{name}'='{label}'"
                    );
                    continue;
                }
            };
            match r {
                Err(e) => {
                    log_device_full_errno!(
                        dev,
                        level(e),
                        e,
                        "SECLABEL: failed to set {what} label '{label}'"
                    );
                }
                Ok(()) => log_device_debug!(dev, "SECLABEL: set {what} label '{label}'"),
            }
        }
        if !selinux {
            let flags = LabelFixFlags::IGNORE_ENOENT;
            let _ = mac_selinux_fix_full(node_fd, None, Some(devnode), flags, None);
        }
        if !smack {
            let _ = mac_smack_apply_fd(node_fd, SmackAttr::Access, None);
        }
    }

    // Also if nothing changed, e.g. when there is a new medium.
    if let Err(e) = futimens_opath(node_fd, None) {
        log_device_debug_errno!(dev, e, "Failed to adjust timestamp of node {devnode}");
    }
    Ok(())
}

/// `%#o`, which has a single zero in front.
struct Octal(libc::mode_t);

impl std::fmt::Octal for Octal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{:o}", if self.0 == 0 { "" } else { "0" }, self.0)
    }
}

pub fn udev_node_apply_permissions(
    dev: &Device,
    apply_mac: bool,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    seclabel_list: &IndexMap<String, String>,
) -> Result {
    let devnode = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get devname"))?;
    let node_fd = match dev.open(OFlag::O_PATH | OFlag::O_CLOEXEC) {
        // This is racy by nature.
        Err(e) if errno_is_device_absent_or_empty(e) => {
            log_device_full_errno_field!(
                dev,
                LOG_DEBUG,
                e,
                "Device node {devnode} is missing, skipping handling."
            );
            return Ok(());
        }
        r => r.map_err(|e| log_device_debug_errno!(dev, e, "Cannot open node {devnode}"))?,
    };
    let p = Permissions {
        apply_mac,
        mode,
        uid,
        gid,
        seclabel_list: Some(seclabel_list),
    };
    udev_node_apply_permissions_impl(Some(dev), node_fd.as_fd(), &devnode, p)
}

/// For nodes that exist although their driver is not loaded yet.
pub fn static_node_apply_permissions(
    name: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    tags: &[&str],
) -> Result {
    if uid == UID_INVALID && gid == GID_INVALID && mode == MODE_INVALID && tags.is_empty() {
        return Ok(());
    }

    let devnode = format!("/dev/{name}");
    let node_fd = match open(
        devnode.as_str(),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Err(e) => {
            let ignore = errno_is_device_absent_or_empty(e);
            log_full_errno!(
                if ignore { LOG_DEBUG } else { LOG_WARNING },
                e,
                "Failed to open device node '{devnode}'{}",
                if ignore { ", ignoring" } else { "" }
            );
            return if ignore { Ok(()) } else { Err(e) };
        }
        Ok(fd) => fd,
    };
    let stats = fstat(&node_fd).map_err(|e| log_error_errno!(e, "Failed to stat {devnode}"))?;
    if !matches!(stats.st_mode & libc::S_IFMT, libc::S_IFBLK | libc::S_IFCHR) {
        log_warning!("{devnode} is neither block nor character device, ignoring.");
        return Ok(());
    }

    // Symlinks in a directory for each tag, so that nodes without a device can be tagged as well.
    for tag in tags {
        let p = path_join(&["/run/udev/static_node-tags/", tag, &xescape(name, "/.")]);
        mkdir_parents(&p, 0o755)
            .map_err(|e| log_error_errno!(e, "Failed to create parent directory for {p}"))?;
        match symlinkat(devnode.as_str(), AT_FDCWD, p.as_str()) {
            Err(e) if e != Errno::EEXIST => {
                return Err(log_error_errno!(
                    e,
                    "Failed to create symlink {p} -> {devnode}"
                ));
            }
            _ => {}
        }
    }

    let p = Permissions {
        apply_mac: false,
        mode,
        uid,
        gid,
        seclabel_list: None,
    };
    udev_node_apply_permissions_impl(None, node_fd.as_fd(), &devnode, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/udev/test-udev-node.c`
    #[test]
    fn paths_become_file_names() {
        let check = |path: &str, expected: &str| {
            assert_eq!(
                String::from_utf8(udev_node_escape_path(path, NAME_SIZE)).unwrap(),
                expected
            );
        };
        for name in [
            "nvme-eui.1922908022470001001b448b44ccb9d6",
            "nvme-eui.1922908022470001001b448b44ccb9d6-part1",
            "nvme-eui.1922908022470001001b448b44ccb9d6-part2",
            "nvme-WDC_PC_SN720_SDAQNTW-512G-1001_192290802247",
            "nvme-WDC_PC_SN720_SDAQNTW-512G-1001_192290802247-part1",
            "nvme-WDC_PC_SN720_SDAQNTW-512G-1001_192290802247-part2",
            "usb-Generic-_SD_MMC_20120501030900000-0:0",
        ] {
            check(
                &format!("/disk/by-id/{name}"),
                &format!("\\x2fdisk\\x2fby-id\\x2f{name}"),
            );
        }

        // What is too long ends in a hash.
        let long = |n: usize| "a".repeat(n);
        let (path, name) = ("/disk/by-id/", "\\x2fdisk\\x2fby-id\\x2f");
        let filled = format!("{name}{}", long(244 - name.len()));
        check(
            &format!("{path}{}", long(255 - path.len())),
            &format!("{filled}N3YhcCqFeID"),
        );
        let shorter = format!("{path}{}", long(256 - 12 - 9 - path.len()));
        check(
            &format!("{shorter}N3YhcCqFeID"),
            &format!("{filled}L1oK9iKWdmi"),
        );
        check(&format!("{shorter}a"), &format!("{filled}A7oaHBRuuZq"));
        check(&shorter, &filled);
    }
}
