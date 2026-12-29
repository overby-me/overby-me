use crate::chase::{ChaseFlags, chase, chase_and_open_parent};
use crate::errno::{errno_is_not_supported, errno_of};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::{AT_FDCWD, fd_get_path, format_proc_fd_path, is_fdcwd};
use crate::fs_util::{access_nofollow, xopenat};
use crate::fstab_util::fstab_test_option;
use crate::glyph_util::{Glyph, glyph};
use crate::libmount_util::{
    MS_LAZYTIME, MS_NOSYMFOLLOW, MountFs, libmount_parse_mountinfo, libmount_parse_mountinfo_file,
    libmount_parse_with_utab, mount_option_apply_flag, mount_options_to_flags,
};
use crate::log::LOG_DEBUG;
use crate::missing_syscall::{
    FSCONFIG_CMD_CREATE, FSMOUNT_CLOEXEC, FSOPEN_CLOEXEC, MOUNT_ATTR_ATIME, MOUNT_ATTR_IDMAP,
    MOUNT_ATTR_NOATIME, MOUNT_ATTR_NODEV, MOUNT_ATTR_NODIRATIME, MOUNT_ATTR_NOEXEC,
    MOUNT_ATTR_NOSUID, MOUNT_ATTR_NOSYMFOLLOW, MOUNT_ATTR_RDONLY, MOUNT_ATTR_RELATIME,
    MOUNT_ATTR_STRICTATIME, MOVE_MOUNT_BENEATH, MOVE_MOUNT_F_EMPTY_PATH, MountAttr,
    OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE, fsconfig_cmd, fsconfig_set, fsmount, fsopen, mount_setattr,
    move_mount, open_tree, open_tree_attr,
};
use crate::mountpoint_util::{
    fstype_is_network, is_mount_point_at, mount_new_api_supported, mount_nofollow,
    mount_propagation_flag_to_string, path_get_mnt_id_at, path_is_mount_point,
};
use crate::namespace_util::{
    NamespaceFds, NamespaceSelection, NamespaceType, is_our_namespace, pidref_namespace_open,
    userns_acquire, userns_shift_range_valid,
};
use crate::path_util::{
    path_compare, path_equal, path_is_absolute, path_join, path_simplify, path_startswith,
};
use crate::pidref::{PidRef, pidref_is_set};
use crate::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_safe_fork_full,
    pidref_wait_for_terminate_and_check, read_errno, report_errno_and_exit,
};
use crate::socket_util::{receive_one_fd, send_one_fd};
use crate::stat_util::{dir_fd_is_root, fd_is_network_fs, inode_type_to_string};
use crate::string_util::{startswith_no_case, strna};
use crate::user_util::UID_MAPPED_ROOT;
use crate::{Errno, Result};
use indexmap::IndexMap;
use nix::fcntl::{OFlag, open, openat};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use nix::sys::stat::{Mode, SFlag, fstat, mknodat};
use std::collections::HashSet;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

const AT_EMPTY_PATH: u32 = libc::AT_EMPTY_PATH as u32;
const AT_RECURSIVE: u32 = 0x8000;
const AT_NO_AUTOMOUNT: u32 = libc::AT_NO_AUTOMOUNT as u32;

/// `CREDENTIALS_TOTAL_SIZE_MAX`
const CREDENTIALS_TOTAL_SIZE_MAX: u64 = 1024 * 1024;
/// `FOREIGN_UID_BASE`
const FOREIGN_UID_BASE: libc::uid_t = 0x7ffe_0000;

fn open_mountinfo() -> Result<File> {
    File::open("/proc/self/mountinfo")
        .map_err(|e| log_debug_errno!(errno_of(&e), "Failed to open /proc/self/mountinfo"))
}

fn parse_mountinfo(f: Option<&File>) -> Result<Vec<MountFs>> {
    f.map_or_else(libmount_parse_mountinfo, libmount_parse_mountinfo_file)
        .map_err(|e| log_debug_errno!(e, "Failed to parse /proc/self/mountinfo"))
}

/// Unmounts everything below the prefix, or everything, again and again until nothing more goes
/// away, since mounts may be stacked, and parents busy until their children are gone. What is above
/// or below a path in `keep` stays. Returns how many mounts are gone.
///
/// With `MNT_DETACH` children disappear along with their parent, after which their paths may lead
/// somewhere else entirely. So paths are only used while they still refer to the mount they were
/// listed for, and once something was unmounted any doubt means starting over with a new list.
pub fn umount_recursive_full<T: AsRef<str>>(
    prefix: Option<&str>,
    flags: MntFlags,
    keep: &[T],
) -> Result<usize> {
    // Pinned, in case /proc/ goes away meanwhile.
    let f = open_mountinfo()?;
    let mut n = 0;
    loop {
        let mut again = false;
        for fs in parse_mountinfo(Some(&f))?.iter().rev() {
            let path = &fs.target;
            if prefix.is_some_and(|prefix| path_startswith(path, prefix).is_none()) {
                continue;
            }
            let related = |k: &T| {
                path_startswith(path, k.as_ref()).is_some()
                    || path_startswith(k.as_ref(), path).is_some()
            };
            if keep.iter().any(related) {
                log_debug!("Not unmounting {path}, referenced by keep list.");
                continue;
            }

            let r = fs.id_matches_path();
            if r != Ok(true) && again {
                break;
            }
            // If we cannot tell it might still work.
            if r == Ok(false) {
                continue;
            }
            if let Err(e) = umount2(path.as_str(), flags | MntFlags::UMOUNT_NOFOLLOW) {
                log_debug_errno!(e, "Failed to umount {path}, ignoring");
                if again {
                    break;
                }
                continue;
            }
            again = true;
            n += 1;
        }
        if !again {
            return Ok(n);
        }
    }
}

pub fn umount_recursive(prefix: &str, flags: MntFlags) -> Result<usize> {
    umount_recursive_full::<&str>(Some(prefix), flags, &[])
}

const FLAGS_TO_ATTRS: [(MsFlags, u64); 9] = [
    (MsFlags::MS_RDONLY, MOUNT_ATTR_RDONLY),
    (MsFlags::MS_NOSUID, MOUNT_ATTR_NOSUID),
    (MsFlags::MS_NODEV, MOUNT_ATTR_NODEV),
    (MsFlags::MS_NOEXEC, MOUNT_ATTR_NOEXEC),
    (MS_NOSYMFOLLOW, MOUNT_ATTR_NOSYMFOLLOW),
    (MsFlags::MS_RELATIME, MOUNT_ATTR_RELATIME),
    (MsFlags::MS_NOATIME, MOUNT_ATTR_NOATIME),
    (MsFlags::MS_STRICTATIME, MOUNT_ATTR_STRICTATIME),
    (MsFlags::MS_NODIRATIME, MOUNT_ATTR_NODIRATIME),
];

fn ms_flags_to_mount_attr(a: MsFlags) -> u64 {
    FLAGS_TO_ATTRS
        .iter()
        .filter(|(flag, _)| a.contains(*flag))
        .fold(0, |f, (_, attr)| f | attr)
}

/// The kernel wants the old kind of atime cleared before another one is set.
fn ms_flags_to_mount_attr_clr(a: MsFlags) -> u64 {
    let atime = MsFlags::MS_RELATIME | MsFlags::MS_NOATIME | MsFlags::MS_STRICTATIME;
    if a.intersects(atime) {
        MOUNT_ATTR_ATIME
    } else {
        0
    }
}

static SKIP_MOUNT_SET_ATTR: AtomicBool = AtomicBool::new(false);

/// Changes the flags with `mount_setattr()`. False if that does not work, which has many reasons
/// besides an old kernel, e.g. that the path is not a mount point.
fn remount_with_setattr(
    path: &str,
    new_flags: MsFlags,
    flags_mask: MsFlags,
    at_flags: u32,
) -> bool {
    let convertible = FLAGS_TO_ATTRS
        .iter()
        .fold(MsFlags::empty(), |f, (flag, _)| f | *flag);
    if SKIP_MOUNT_SET_ATTR.load(Ordering::Relaxed) || !(flags_mask - convertible).is_empty() {
        return false;
    }
    let attr = MountAttr {
        attr_set: ms_flags_to_mount_attr(new_flags & flags_mask),
        attr_clr: ms_flags_to_mount_attr(flags_mask - new_flags),
        ..Default::default()
    };
    match mount_setattr(
        AT_FDCWD,
        path,
        libc::AT_SYMLINK_NOFOLLOW as u32 | at_flags,
        &attr,
    ) {
        Ok(()) => true,
        Err(e) => {
            log_debug_errno!(
                e,
                "mount_setattr() failed, falling back to classic remounting"
            );
            if errno_is_not_supported(e) {
                SKIP_MOUNT_SET_ATTR.store(true, Ordering::Relaxed);
            }
            false
        }
    }
}

/// `MS_RELATIME` is the default anyway, and asking for it in a user namespace is an error.
fn remount_bind(path: &str, flags: MsFlags, new_flags: MsFlags, flags_mask: MsFlags) -> Result {
    // Not `& !mask`, as the complement drops flags nix does not know, such as MS_NOSYMFOLLOW.
    let flags = (flags - flags_mask) | MsFlags::MS_BIND | MsFlags::MS_REMOUNT | new_flags;
    mount_nofollow(None, path, None, flags - MsFlags::MS_RELATIME, None)
}

/// Whether changing the flags would make no difference.
fn same_flags(flags: MsFlags, new_flags: MsFlags, flags_mask: MsFlags) -> bool {
    (((flags ^ new_flags) & flags_mask) - MsFlags::MS_RELATIME).is_empty()
}

/// Changes the flags of the mount at `prefix`, which is made a mount if it is none, and of all
/// mounts below it, except for those below a path in `deny_list`. Failure only counts for the
/// topmost mount. Mounts that appear meanwhile may be missed.
///
/// `proc_self_mountinfo` is for those who cannot open that file themselves.
pub fn bind_remount_recursive_with_mountinfo<T: AsRef<str>>(
    prefix: &str,
    new_flags: MsFlags,
    flags_mask: MsFlags,
    deny_list: &[T],
    proc_self_mountinfo: Option<&File>,
) -> Result {
    if deny_list.is_empty() && remount_with_setattr(prefix, new_flags, flags_mask, AT_RECURSIVE) {
        return Ok(());
    }

    let opened;
    let f = match proc_self_mountinfo {
        Some(f) => f,
        None => {
            opened = File::open("/proc/self/mountinfo").map_err(|e| errno_of(&e))?;
            &opened
        }
    };
    let top = path_simplify(prefix);
    let mut done: HashSet<String> = HashSet::new();
    for _ in 0..32 {
        // If mounts are stacked the last one counts, since we cannot get at the others.
        let mut todo: IndexMap<String, MsFlags> = IndexMap::new();
        let mut top_autofs = false;
        for fs in parse_mountinfo(Some(f))? {
            let path = path_simplify(&fs.target);
            if path_startswith(&path, prefix).is_none() {
                continue;
            }
            // Those that were triggered have another entry, and we do not want to trigger others.
            if fs.fstype == "autofs" {
                top_autofs = top_autofs || path == top;
                continue;
            }
            if done.contains(&path) {
                continue;
            }
            let denied = |i: &T| {
                let i = i.as_ref();
                !path_equal(i, prefix)
                    && path_startswith(i, prefix).is_some()
                    && path_startswith(&path, i).is_some()
            };
            if path != top && deny_list.iter().any(denied) {
                continue;
            }
            todo.insert(path, mount_options_to_flags(&fs.vfs_options));
        }

        if !done.contains(&top) && !top_autofs && !todo.contains_key(&top) {
            // Make it a mount, and look again, since it now has flags.
            mount_nofollow(
                Some(prefix),
                prefix,
                None,
                MsFlags::MS_BIND | MsFlags::MS_REC,
                None,
            )?;
            continue;
        }
        if todo.is_empty() {
            return Ok(());
        }

        for (x, flags) in todo {
            let r = remount_bind(&x, flags, new_flags, flags_mask);
            if let Err(e) = r {
                match path_is_mount_point(&x) {
                    // Removed, or hidden below a later mount.
                    Ok(false) | Err(Errno::ENOENT) => {
                        log_debug_errno!(
                            e,
                            "Mount point '{x}' to remount is not a mount point anymore, ignoring remount failure"
                        );
                        done.insert(x);
                        continue;
                    }
                    Err(q) => {
                        log_debug_errno!(
                            q,
                            "Failed to determine whether '{x}' is a mount point or not, ignoring"
                        );
                    }
                    Ok(true) => {}
                }
                if same_flags(flags, new_flags, flags_mask) {
                    log_debug_errno!(
                        e,
                        "Couldn't remount '{x}', but the flags already match what we want, hence ignoring"
                    );
                } else if x == top {
                    return Err(e);
                } else {
                    // There are just too many reasons for this with NFS, FUSE and autofs.
                    log_debug_errno!(
                        e,
                        "Couldn't remount submount '{x}' for unexpected reason, ignoring"
                    );
                }
            }
            done.insert(x);
        }
    }
    Err(Errno::EBUSY)
}

pub fn bind_remount_recursive<T: AsRef<str>>(
    prefix: &str,
    new_flags: MsFlags,
    flags_mask: MsFlags,
    deny_list: &[T],
) -> Result {
    bind_remount_recursive_with_mountinfo(prefix, new_flags, flags_mask, deny_list, None)
}

/// Without looking at mounts below the path, which has to be a mount point: `EINVAL`.
pub fn bind_remount_one_with_mountinfo(
    path: &str,
    new_flags: MsFlags,
    flags_mask: MsFlags,
    proc_self_mountinfo: &File,
) -> Result {
    if remount_with_setattr(path, new_flags, flags_mask, 0) {
        return Ok(());
    }
    let mounts = libmount_parse_mountinfo_file(proc_self_mountinfo)?;
    let Some(fs) = mounts.iter().find(|fs| path_equal(&fs.target, path)) else {
        access_nofollow(path, libc::F_OK)?;
        return Err(Errno::EINVAL);
    };
    let flags = mount_options_to_flags(&fs.vfs_options);
    if let Err(e) = remount_bind(path, flags, new_flags, flags_mask) {
        if !same_flags(flags, new_flags, flags_mask) {
            return Err(e);
        }
        log_debug_errno!(
            e,
            "Failed to remount '{path}' but flags already match what we want, ignoring"
        );
    }
    Ok(())
}

pub fn bind_remount_one(path: &str, new_flags: MsFlags, flags_mask: MsFlags) -> Result {
    bind_remount_one_with_mountinfo(path, new_flags, flags_mask, &open_mountinfo()?)
}

fn mount_switch_root_pivot(path: &str) -> Result {
    // This tucks the new root under the old one.
    nix::unistd::pivot_root(".", ".")
        .map_err(|e| log_debug_errno!(e, "Failed to pivot root to new rootfs '{path}'"))?;
    // The topmost mount at our working directory, which still is the old root.
    umount2(".", MntFlags::MNT_DETACH)
        .map_err(|e| log_debug_errno!(e, "Failed to unmount old rootfs"))
}

fn mount_switch_root_move(path: &str) -> Result {
    mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>)
        .map_err(|e| log_debug_errno!(e, "Failed to move new rootfs '{path}'"))?;
    nix::unistd::chroot(".")
        .map_err(|e| log_debug_errno!(e, "Failed to chroot to new rootfs '{path}'"))
}

/// Makes the directory our root and working directory. Without flags for the propagation it stays
/// as it is.
pub fn mount_switch_root_full(
    path: &str,
    mount_propagation_flag: MsFlags,
    force_ms_move: bool,
) -> Result {
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd_newroot = open(path, flags, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open new rootfs '{path}'"))?;
    let is_current_root = dir_fd_is_root(fd_newroot.as_fd()).map_err(|e| {
        log_debug_errno!(e, "Failed to determine if target dir is our root already")
    })?;
    nix::unistd::fchdir(&fd_newroot)
        .map_err(|e| log_debug_errno!(e, "Failed to chdir into new rootfs '{path}'"))?;

    if !is_current_root {
        let mut move_it = force_ms_move;
        if !move_it && let Err(e) = mount_switch_root_pivot(path) {
            // The kernel refuses that for the initramfs, for example.
            log_debug_errno!(
                e,
                "Failed to pivot into new rootfs '{path}', will try to use MS_MOVE instead"
            );
            move_it = true;
        }
        if move_it {
            mount_switch_root_move(path).map_err(|e| {
                log_debug_errno!(e, "Failed to switch to new rootfs '{path}' with MS_MOVE")
            })?;
        }
    }
    log_debug!("Successfully switched root to '{path}'.");

    if mount_propagation_flag.is_empty() {
        return Ok(());
    }
    mount(
        None::<&str>,
        ".",
        None::<&str>,
        mount_propagation_flag | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|e| {
        let kind = strna(mount_propagation_flag_to_string(mount_propagation_flag));
        log_debug_errno!(e, "Failed to turn new rootfs '{path}' into {kind} mount")
    })
}

pub fn mount_switch_root(path: &str, mount_propagation_flag: MsFlags) -> Result {
    mount_switch_root_full(path, mount_propagation_flag, false)
}

/// Removes all mounts that are stacked there. Returns whether there were any.
pub fn repeat_unmount(path: &str, flags: MntFlags) -> Result<bool> {
    let mut done = false;
    loop {
        match umount2(path, flags) {
            Ok(()) => done = true,
            Err(Errno::EINVAL) => return Ok(done),
            Err(e) => return Err(e),
        }
    }
}

/// The inode of this type nobody can access, which PID 1 creates in the top-level runtime directory,
/// i.e. /run/ or `$XDG_RUNTIME_DIR`. Without privileges there may be no device nodes, in which case a
/// socket has to do, since the kernel allows to mount that over any other file.
pub fn mode_to_inaccessible_node(runtime_dir: Option<&str>, mode: libc::mode_t) -> Result<String> {
    let kind = mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        return Err(Errno::EINVAL);
    }
    let node = |name| path_join(&[runtime_dir.unwrap_or("/run"), "systemd/inaccessible", name]);
    let missing =
        |d: &str| nix::unistd::access(d, nix::unistd::AccessFlags::F_OK) == Err(Errno::ENOENT);

    let mut d = node(inode_type_to_string(mode).ok_or(Errno::EINVAL)?);
    if kind == libc::S_IFBLK && missing(&d) {
        d = node("chr");
    }
    if matches!(kind, libc::S_IFBLK | libc::S_IFCHR) && missing(&d) {
        d = node("sock");
    }
    Ok(d)
}

pub fn mount_flags_to_string(mut flags: MsFlags) -> String {
    use MsFlags as M;
    let map = [
        (M::MS_RDONLY, "MS_RDONLY"),
        (M::MS_NOSUID, "MS_NOSUID"),
        (M::MS_NODEV, "MS_NODEV"),
        (M::MS_NOEXEC, "MS_NOEXEC"),
        (M::MS_SYNCHRONOUS, "MS_SYNCHRONOUS"),
        (M::MS_REMOUNT, "MS_REMOUNT"),
        (M::MS_MANDLOCK, "MS_MANDLOCK"),
        (M::MS_DIRSYNC, "MS_DIRSYNC"),
        (MS_NOSYMFOLLOW, "MS_NOSYMFOLLOW"),
        (M::MS_NOATIME, "MS_NOATIME"),
        (M::MS_NODIRATIME, "MS_NODIRATIME"),
        (M::MS_BIND, "MS_BIND"),
        (M::MS_MOVE, "MS_MOVE"),
        (M::MS_REC, "MS_REC"),
        (M::MS_SILENT, "MS_SILENT"),
        (M::MS_POSIXACL, "MS_POSIXACL"),
        (M::MS_UNBINDABLE, "MS_UNBINDABLE"),
        (M::MS_PRIVATE, "MS_PRIVATE"),
        (M::MS_SLAVE, "MS_SLAVE"),
        (M::MS_SHARED, "MS_SHARED"),
        (M::MS_RELATIME, "MS_RELATIME"),
        (M::from_bits_retain(1 << 22), "MS_KERNMOUNT"),
        (M::MS_I_VERSION, "MS_I_VERSION"),
        (M::MS_STRICTATIME, "MS_STRICTATIME"),
        (MS_LAZYTIME, "MS_LAZYTIME"),
    ];
    let mut l = Vec::new();
    for (flag, name) in map {
        if flags.contains(flag) {
            l.push(name.to_owned());
            flags.remove(flag);
        }
    }
    if l.is_empty() || !flags.is_empty() {
        l.push(format!("{:x}", flags.bits()));
    }
    l.join("|")
}

/// `mount()` with flags among the options, that logs what it does, and failure with the level given.
pub fn mount_verbose_full(
    error_log_level: i32,
    what: Option<&str>,
    target: &str,
    fstype: Option<&str>,
    flags: MsFlags,
    options: Option<&str>,
    follow_symlink: bool,
) -> Result {
    let (f, o) = mount_option_mangle(options, flags).map_err(|e| {
        log_full_errno!(
            error_log_level,
            e,
            "Failed to mangle mount options {}",
            options.unwrap_or("")
        )
    })?;
    let o = o.as_deref();
    let fl = format!("{} \"{}\"", mount_flags_to_string(f), o.unwrap_or(""));
    let propagation =
        MsFlags::MS_SHARED | MsFlags::MS_PRIVATE | MsFlags::MS_SLAVE | MsFlags::MS_UNBINDABLE;
    if f.contains(MsFlags::MS_REMOUNT | MsFlags::MS_BIND) {
        log_debug!("Changing mount flags {target} ({fl})...");
    } else if f.contains(MsFlags::MS_REMOUNT) {
        log_debug!("Remounting superblock {target} ({fl})...");
    } else if f.intersects(propagation) {
        log_debug!("Changing mount propagation {target} ({fl})");
    } else if f.contains(MsFlags::MS_BIND) {
        log_debug!("Bind-mounting {} on {target} ({fl})...", strna(what));
    } else if f.contains(MsFlags::MS_MOVE) {
        log_debug!(
            "Moving mount {} {} {target} ({fl})...",
            strna(what),
            glyph(Glyph::ArrowRight)
        );
    } else {
        log_debug!(
            "Mounting {} ({}) on {target} ({fl})...",
            strna(what),
            strna(fstype)
        );
    }

    let r = if follow_symlink {
        mount(what, target, fstype, f, o)
    } else {
        mount_nofollow(what, target, fstype, f, o)
    };
    r.map_err(|e| {
        log_full_errno!(
            error_log_level,
            e,
            "Failed to mount {} (type {}) on {target} ({fl})",
            strna(what),
            strna(fstype)
        )
    })
}

pub fn mount_follow_verbose(
    error_log_level: i32,
    what: Option<&str>,
    target: &str,
    fstype: Option<&str>,
    flags: MsFlags,
    options: Option<&str>,
) -> Result {
    mount_verbose_full(error_log_level, what, target, fstype, flags, options, true)
}

pub fn mount_nofollow_verbose(
    error_log_level: i32,
    what: Option<&str>,
    target: &str,
    fstype: Option<&str>,
    flags: MsFlags,
    options: Option<&str>,
) -> Result {
    mount_verbose_full(error_log_level, what, target, fstype, flags, options, false)
}

pub fn umount_verbose(error_log_level: i32, target: &str, flags: MntFlags) -> Result {
    log_debug!("Unmounting '{target}'...");
    umount2(target, flags)
        .map_err(|e| log_full_errno!(error_log_level, e, "Failed to unmount '{target}'"))
}

/// Relative to a descriptor, which implies `MNT_DETACH`, since the inode has to be pinned for this.
pub fn umountat_detach_verbose(error_log_level: i32, fd: BorrowedFd, target: &str) -> Result {
    let flags = MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW;
    if is_fdcwd(fd) && target.is_empty() {
        return umount_verbose(error_log_level, ".", flags);
    }
    if is_fdcwd(fd) || path_is_absolute(target) {
        return umount_verbose(error_log_level, target, flags);
    }

    let joined = path_join(&[&fd_get_path(fd).unwrap_or_else(|_| "<fd>".into()), target]);
    log_debug!("Unmounting '{joined}'...");
    let inode_fd;
    let mut mnt_fd = fd;
    if !target.is_empty() {
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        inode_fd = openat(fd, target, flags, Mode::empty())
            .map_err(|e| log_full_errno!(error_log_level, e, "Failed to pin '{joined}'"))?;
        mnt_fd = inode_fd.as_fd();
    }
    umount2(format_proc_fd_path(mnt_fd).as_str(), MntFlags::MNT_DETACH)
        .map_err(|e| log_full_errno!(error_log_level, e, "Failed to unmount '{joined}'"))
}

/// Replaces the mount at `dest` atomically, if there is one and the kernel knows how to mount
/// beneath it, which it does since 6.5.
pub fn mount_exchange_graceful(fsmount_fd: BorrowedFd, dest: &str, mount_beneath: bool) -> Result {
    let attach = |flags| {
        move_mount(
            fsmount_fd,
            "",
            AT_FDCWD,
            dest,
            MOVE_MOUNT_F_EMPTY_PATH | flags,
        )
    };
    if mount_beneath {
        match attach(MOVE_MOUNT_BENEATH) {
            Ok(()) => {
                return umount_verbose(
                    LOG_DEBUG,
                    dest,
                    MntFlags::UMOUNT_NOFOLLOW | MntFlags::MNT_DETACH,
                );
            }
            Err(e @ Errno::EINVAL) => {
                log_debug_errno!(
                    e,
                    "Cannot mount beneath '{dest}', falling back to overmount"
                );
            }
            r => return r,
        }
    }
    attach(0)
}

/// Splits mount options into flags, which are added to those given, and what is left for the file
/// system, if anything is. Options that start with `x-` are for userspace and dropped.
pub fn mount_option_mangle(
    options: Option<&str>,
    mount_flags: MsFlags,
) -> Result<(MsFlags, Option<String>)> {
    let mut flags = mount_flags;
    let mut rest: Vec<String> = Vec::new();
    let mut p = options;
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::KEEP_QUOTE)? {
        if !mount_option_apply_flag(&word, &mut flags) && startswith_no_case(&word, "x-").is_none()
        {
            rest.push(word);
        }
    }
    Ok((flags, (!rest.is_empty()).then(|| rest.join(","))))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct MountInNamespaceFlags: u32 {
        const READ_ONLY = 1 << 0;
        const MAKE_FILE_OR_DIRECTORY = 1 << 1;
    }
}

/// Bind mounts something of ours into the mount namespace of another process. `EINVAL` if that is
/// our own. Needs the mount API of Linux 5.12.
pub fn bind_mount_in_namespace(
    target: &PidRef,
    src: &str,
    dest: &str,
    flags: MountInNamespaceFlags,
) -> Result {
    if !pidref_is_set(target) {
        return Err(Errno::ESRCH);
    }
    let which = NamespaceSelection::PIDNS | NamespaceSelection::MNTNS | NamespaceSelection::ROOT;
    let ns = pidref_namespace_open(target, which).map_err(|e| {
        log_debug_errno!(e, "Failed to retrieve FDs of the target process' namespace")
    })?;
    let mntns = ns.mntns.as_ref().ok_or(Errno::EBADF)?;
    if is_our_namespace(mntns.as_fd(), NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to determine if mount namespaces are equal"))?
    {
        log_debug!("Failed to activate bind mount in target, not running in a mount namespace.");
        return Err(Errno::EINVAL);
    }

    let chased = chase(src, None, ChaseFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to resolve source path '{src}'"))?;
    let chased_path = chased.path.clone();
    let chased_fd = chased.into_fd()?;
    log_debug!("Chased source path '{src}': {chased_path}");
    let st = fstat(&chased_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to stat() resolved source path '{src}'"))?;
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        log_debug!("Source path '{src}' can't be a symbolic link.");
        return Err(Errno::ELOOP);
    }
    if !mount_new_api_supported() {
        return Err(Errno::EOPNOTSUPP);
    }

    let tree_flags =
        OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | libc::AT_SYMLINK_NOFOLLOW as u32 | AT_EMPTY_PATH;
    let new_mount_fd = open_tree(chased_fd.as_fd(), "", tree_flags)
        .map_err(|e| log_debug_errno!(e, "Failed to open mount source '{chased_path}'"))?;
    if flags.contains(MountInNamespaceFlags::READ_ONLY) {
        let attr = MountAttr {
            attr_set: MOUNT_ATTR_RDONLY,
            ..Default::default()
        };
        mount_setattr(new_mount_fd.as_fd(), "", AT_EMPTY_PATH, &attr).map_err(|e| {
            log_debug_errno!(e, "Failed to set mount for '{chased_path}' to read only")
        })?;
    }

    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;
    let namespaces: NamespaceFds = ns.borrow();
    let fork_flags =
        ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGTERM | ForkFlags::DEATHSIG_SIGKILL;
    let child = match namespace_fork("(sd-bindmnt)", "(sd-bindmnt-inner)", fork_flags, namespaces)
        .map_err(|e| {
        log_debug_errno!(e, "Failed to fork off mount helper into namespace")
    })? {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            let r = attach_in_namespace(new_mount_fd.as_fd(), dest, st.st_mode, flags);
            report_errno_and_exit(errno_write.as_fd(), r)
        }
    };
    drop(errno_write);
    let r = pidref_wait_for_terminate_and_check(Some("(sd-bindmnt)"), &child, WaitFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to wait for child"))?;
    if r != libc::EXIT_SUCCESS {
        return Err(match read_errno(errno_read.as_fd()) {
            Err(e) if e != Errno::EIO => log_debug_errno!(e, "Failed to mount into namespace"),
            _ => {
                log_debug!("Child failed.");
                Errno::EPROTO
            }
        });
    }
    Ok(())
}

fn attach_in_namespace(
    new_mount_fd: BorrowedFd,
    dest: &str,
    mode: libc::mode_t,
    flags: MountInNamespaceFlags,
) -> Result {
    let make = flags.contains(MountInNamespaceFlags::MAKE_FILE_OR_DIRECTORY);
    let chase_flags = if make {
        ChaseFlags::MKDIR_0755
    } else {
        ChaseFlags::empty()
    };
    let (dest_name, dest_fd) = chase_and_open_parent(dest, None, chase_flags)?;
    if make {
        let _ = make_mount_point_inode_from_mode(dest_fd.as_fd(), &dest_name, mode, 0o700);
    }
    mount_exchange_graceful(new_mount_fd, dest, true)
}

/// Bind mounts the path onto itself unless it is a mount point. Returns whether it had to.
pub fn make_mount_point(path: &str) -> Result<bool> {
    if path_is_mount_point(path)
        .map_err(|e| log_debug_errno!(e, "Failed to determine whether '{path}' is a mount point"))?
    {
        return Ok(false);
    }
    mount_nofollow_verbose(
        LOG_DEBUG,
        Some(path),
        path,
        None,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None,
    )?;
    Ok(true)
}

pub fn fd_make_mount_point(fd: BorrowedFd) -> Result<bool> {
    if is_mount_point_at(fd, "", 0).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine whether file descriptor is a mount point"
        )
    })? {
        return Ok(false);
    }
    let path = format_proc_fd_path(fd);
    mount_follow_verbose(
        LOG_DEBUG,
        Some(&path),
        &path,
        None,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None,
    )?;
    Ok(true)
}

/// Clones a mount that is not attached anywhere, also if it belongs to another mount namespace,
/// which older kernels only allow after attaching it in a namespace of our own. That uses up the
/// original, so if it is to be cloned again it is replaced with another clone.
pub fn mount_fd_clone(
    mount_fd: BorrowedFd,
    recursive: bool,
    replacement_fd: Option<&mut OwnedFd>,
) -> Result<OwnedFd> {
    let flags = OPEN_TREE_CLONE
        | OPEN_TREE_CLOEXEC
        | AT_EMPTY_PATH
        | if recursive { AT_RECURSIVE } else { 0 };
    match open_tree(mount_fd, "", flags) {
        Err(Errno::EINVAL) => {}
        r => return r,
    }

    let (receiver, sender) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to create socket pair"))?;
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to open pipe"))?;
    let n_clones = if replacement_fd.is_some() { 2 } else { 1 };

    let mut except: [RawFd; 3] = [
        mount_fd.as_raw_fd(),
        sender.as_raw_fd(),
        errno_write.as_raw_fd(),
    ];
    let fork_flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGKILL
        | ForkFlags::REOPEN_LOG
        | ForkFlags::WAIT
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    match pidref_safe_fork_full("(sd-clonemnt)", None, &mut except, fork_flags) {
        Err(e) => {
            drop(errno_write);
            return Err(match read_errno(errno_read.as_fd()) {
                Err(q) if q != Errno::EIO => q,
                _ => e,
            });
        }
        Ok(ForkResult::Child(_)) => {
            let r = (|| {
                move_mount(mount_fd, "", AT_FDCWD, "/", MOVE_MOUNT_F_EMPTY_PATH).map_err(|e| {
                    log_debug_errno!(e, "Failed to move mount file descriptor to '/'")
                })?;
                for _ in 0..n_clones {
                    let cloned = open_tree(mount_fd, "", flags).map_err(|e| {
                        log_debug_errno!(e, "Failed to clone mount file descriptor")
                    })?;
                    send_one_fd(sender.as_fd(), cloned.as_fd(), 0)?;
                }
                Ok(())
            })();
            report_errno_and_exit(errno_write.as_fd(), r)
        }
        Ok(ForkResult::Parent(_)) => {}
    }
    drop(sender);

    let fd = receive_one_fd(receiver.as_fd(), 0)?;
    if let Some(replacement_fd) = replacement_fd {
        *replacement_fd = receive_one_fd(receiver.as_fd(), 0)?;
    }
    Ok(fd)
}

/// Which users are mapped in an ID-mapped mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemountIdmapping {
    None,
    /// Also maps `UID_MAPPED_ROOT` in the file system to root in the mount, so that root of the host
    /// can add inodes, which should be given to somebody else soon. This has implications for
    /// security, hence it has to be asked for.
    HostRoot,
    /// The same, from the foreign UID range instead of the one that starts at 0.
    ForeignWithHostRoot,
    /// Only maps the owner of the directory to root in the container.
    HostOwner,
    /// Only maps the owner of the directory to the owner of the directory it is mounted on.
    HostOwnerToTargetOwner,
}

/// A user namespace with the mapping, the same for UIDs and GIDs.
pub fn make_userns(
    uid_shift: libc::uid_t,
    uid_range: libc::uid_t,
    source_owner: libc::uid_t,
    dest_owner: libc::uid_t,
    idmapping: RemountIdmapping,
) -> Result<OwnedFd> {
    use RemountIdmapping as R;
    if !userns_shift_range_valid(uid_shift, uid_range) {
        log_debug!("Invalid UID range for user namespace.");
        return Err(Errno::EINVAL);
    }
    let line = match idmapping {
        R::None => format!("0 {uid_shift} {uid_range}\n"),
        // The container itself does not map this UID, so that files root forgot to give away belong
        // to nobody there.
        R::HostRoot => format!("0 {uid_shift} {uid_range}\n{UID_MAPPED_ROOT} 0 1\n"),
        R::ForeignWithHostRoot => format!("{FOREIGN_UID_BASE} {uid_shift} {uid_range}\n"),
        R::HostOwner => format!("{source_owner} {uid_shift} 1\n"),
        R::HostOwnerToTargetOwner => format!("{source_owner} {dest_owner} 1\n"),
    };
    userns_acquire(&line, &line, true)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire new userns"))
}

pub fn open_tree_attr_with_fallback(
    dir_fd: BorrowedFd,
    path: &str,
    flags: u32,
    attr: &MountAttr,
) -> Result<OwnedFd> {
    let flags = flags | if path.is_empty() { AT_EMPTY_PATH } else { 0 };
    match open_tree_attr(dir_fd, path, flags, attr) {
        Err(e) if errno_is_not_supported(e) => {}
        r => {
            return r
                .map_err(|e| log_debug_errno!(e, "Failed to open tree and set mount attributes"));
        }
    }
    if attr.attr_clr & MOUNT_ATTR_IDMAP != 0 {
        log_debug!("Cannot clear idmap from mount without open_tree_attr()");
        return Err(Errno::EOPNOTSUPP);
    }
    let fd =
        open_tree(dir_fd, path, flags).map_err(|e| log_debug_errno!(e, "Failed to open tree"))?;
    mount_setattr(fd.as_fd(), "", AT_EMPTY_PATH | (flags & AT_RECURSIVE), attr)
        .map_err(|e| log_debug_errno!(e, "Failed to change mount attributes"))?;
    Ok(fd)
}

/// Clears the ID mapping of a clone if the kernel knows how to.
pub fn open_tree_try_drop_idmap(dir_fd: BorrowedFd, path: &str, flags: u32) -> Result<OwnedFd> {
    let attr = MountAttr {
        attr_clr: MOUNT_ATTR_IDMAP,
        ..Default::default()
    };
    match open_tree_attr_with_fallback(dir_fd, path, flags, &attr) {
        Ok(fd) => {
            log_debug!("Successfully acquired mount fd with cleared idmap.");
            Ok(fd)
        }
        Err(e) if !errno_is_not_supported(e) => Err(log_debug_errno!(
            e,
            "Failed to clear idmap of directory with open_tree_attr()"
        )),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to clear idmap with open_tree_attr(), retrying open_tree() without clearing idmap"
            );
            let flags = flags | if path.is_empty() { AT_EMPTY_PATH } else { 0 };
            let fd = open_tree(dir_fd, path, flags).map_err(|e| {
                log_debug_errno!(e, "Both open_tree() and open_tree_attr() failed, giving up")
            })?;
            log_debug!("open_tree() without clearing idmap worked.");
            Ok(fd)
        }
    }
}

/// Replaces the mounts by ID-mapped ones. Mounts have to be listed before those inside of them.
pub fn remount_idmap_fd<T: AsRef<str>>(
    paths: &[T],
    userns_fd: BorrowedFd,
    extra_mount_attr_set: u64,
) -> Result {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP | extra_mount_attr_set,
        userns_fd: userns_fd.as_raw_fd() as u64,
        ..Default::default()
    };
    let mount_fds = paths
        .iter()
        .map(|p| {
            open_tree_attr_with_fallback(
                AT_FDCWD,
                p.as_ref(),
                OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC,
                &attr,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    for path in paths.iter().rev() {
        umount_verbose(LOG_DEBUG, path.as_ref(), MntFlags::UMOUNT_NOFOLLOW)?;
    }
    for (path, fd) in paths.iter().zip(&mount_fds) {
        let path = path.as_ref();
        log_debug!("Mounting idmapped fs to '{path}'");
        move_mount(fd.as_fd(), "", AT_FDCWD, path, MOVE_MOUNT_F_EMPTY_PATH)
            .map_err(|e| log_debug_errno!(e, "Failed to attach UID mapped mount to '{path}'"))?;
    }
    Ok(())
}

pub fn remount_idmap<T: AsRef<str>>(
    paths: &[T],
    uid_shift: libc::uid_t,
    uid_range: libc::uid_t,
    source_owner: libc::uid_t,
    dest_owner: libc::uid_t,
    idmapping: RemountIdmapping,
) -> Result {
    let userns_fd = make_userns(uid_shift, uid_range, source_owner, dest_owner, idmapping)?;
    remount_idmap_fd(paths, userns_fd.as_fd(), 0)
}

#[derive(Debug)]
pub struct SubMount {
    pub path: String,
    /// A clone, together with the mounts inside of it.
    pub mount_fd: OwnedFd,
}

/// Clones of the mounts below the prefix, but not of the one at the prefix itself.
pub fn get_sub_mounts(prefix: &str) -> Result<Vec<SubMount>> {
    static MOUNT_ATTR_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
    // Automount points are cloned as such: triggering them may take long during boot, if PID 1 has
    // to mount them, and it may even be us who keeps it busy.
    let flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | AT_RECURSIVE | AT_NO_AUTOMOUNT;

    let mut mounts = Vec::new();
    for fs in parse_mountinfo(None)? {
        let path = fs.target.as_str();
        if path_startswith(path, prefix).is_none_or(str::is_empty)
            || fs.id_matches_path() != Ok(true)
        {
            continue;
        }

        // Decoupled from the original, so that unmounting that does not take these along.
        let mut r = Err(Errno::EOPNOTSUPP);
        if !MOUNT_ATTR_UNSUPPORTED.load(Ordering::Relaxed) {
            let attr = MountAttr {
                propagation: MsFlags::MS_PRIVATE.bits(),
                ..Default::default()
            };
            r = open_tree_attr_with_fallback(AT_FDCWD, path, flags, &attr);
            if let Err(e) = r
                && errno_is_not_supported(e)
            {
                log_debug_errno!(
                    e,
                    "mount_setattr() not supported, falling back to plain open_tree() without MS_PRIVATE"
                );
                MOUNT_ATTR_UNSUPPORTED.store(true, Ordering::Relaxed);
            }
        }
        if MOUNT_ATTR_UNSUPPORTED.load(Ordering::Relaxed) {
            r = open_tree(AT_FDCWD, path, flags);
        }
        match r {
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to open subtree of mounted filesystem '{path}'"
                ));
            }
            Ok(mount_fd) => mounts.push(SubMount {
                path: path.into(),
                mount_fd,
            }),
        }
    }

    // The clones are recursive.
    mounts.sort_by(|a, b| path_compare(&a.path, &b.path));
    let mut outer: Option<String> = None;
    mounts.retain(|m| {
        if outer
            .as_ref()
            .is_some_and(|o| path_startswith(&m.path, o).is_some())
        {
            return false;
        }
        outer = Some(m.path.clone());
        true
    });
    Ok(mounts)
}

/// Mounts what is mounted below `source` below `target` as well, except where there already is a
/// mount. Tries all, and returns the first error.
pub fn bind_mount_submounts(source: &str, target: &str) -> Result {
    let mut ret = Ok(());
    for m in get_sub_mounts(source)? {
        let Some(suffix) = path_startswith(&m.path, source) else {
            continue;
        };
        let t = path_join(&[target, suffix]);
        match path_is_mount_point(&t) {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to detect if '{t}' already is a mount point, ignoring"
                );
            }
            Ok(true) => log_debug!(
                "Not bind mounting '{suffix}' from '{source}' to '{target}', since there's already a mountpoint."
            ),
            Ok(false) => {
                ret = ret.and(move_mount(
                    m.mount_fd.as_fd(),
                    "",
                    AT_FDCWD,
                    &t,
                    MOVE_MOUNT_F_EMPTY_PATH,
                ));
            }
        }
    }
    ret
}

/// Creates a directory or a file, depending on what is going to be mounted there.
pub fn make_mount_point_inode_from_mode(
    dir_fd: BorrowedFd,
    dest: &str,
    source_mode: libc::mode_t,
    target_mode: libc::mode_t,
) -> Result {
    if source_mode & libc::S_IFMT == libc::S_IFDIR {
        crate::mkdir::mkdirat_label(dir_fd, dest, target_mode & 0o7777, None)
    } else {
        mknodat(
            dir_fd,
            dest,
            SFlag::S_IFREG,
            Mode::from_bits_truncate(target_mode & 0o7666),
            0,
        )
    }
}

pub fn make_mount_point_inode_from_path(
    source: &str,
    dest: &str,
    access_mode: libc::mode_t,
) -> Result {
    let st = nix::sys::stat::stat(source)?;
    make_mount_point_inode_from_mode(AT_FDCWD, dest, st.st_mode, access_mode)
}

pub fn trigger_automount_at(dir_fd: BorrowedFd, path: &str) {
    // Something has to be looked up inside of it, whether it exists or not.
    let nested = path_join(&[path, "a"]);
    let _ = nix::unistd::faccessat(
        dir_fd,
        nested.as_str(),
        nix::unistd::AccessFlags::F_OK,
        nix::fcntl::AtFlags::empty(),
    );
}

pub fn credentials_fs_mount_flags(ro: bool) -> MsFlags {
    let flags = MsFlags::MS_NODEV | MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MS_NOSYMFOLLOW;
    if ro {
        flags | MsFlags::MS_RDONLY
    } else {
        flags
    }
}

/// A file system for credentials that only we can access from the start, and that ideally is not
/// swapped out: tmpfs with "noswap", which needs Linux 6.3, else ramfs, else tmpfs without it.
/// Returns the mount and the file system.
pub fn fsmount_credentials_fs() -> Result<(OwnedFd, OwnedFd)> {
    let mut fs_fd = fsopen("tmpfs", FSOPEN_CLOEXEC)?;
    fsconfig_set(fs_fd.as_fd(), "nr_inodes", Some("1024"))?;
    fsconfig_set(
        fs_fd.as_fd(),
        "size",
        Some(&CREDENTIALS_TOTAL_SIZE_MAX.to_string()),
    )?;
    match fsconfig_set(fs_fd.as_fd(), "noswap", None) {
        Err(Errno::EINVAL) => {
            if let Ok(ramfs_fd) = fsopen("ramfs", FSOPEN_CLOEXEC) {
                fs_fd = ramfs_fd;
            }
        }
        r => r?,
    }
    fsconfig_set(fs_fd.as_fd(), "mode", Some("0700"))?;
    fsconfig_cmd(fs_fd.as_fd(), FSCONFIG_CMD_CREATE)?;

    let mount_attrs = ms_flags_to_mount_attr(credentials_fs_mount_flags(false));
    let mfd = match fsmount(fs_fd.as_fd(), FSMOUNT_CLOEXEC, mount_attrs) {
        // Linux before 5.14 does not have this one here.
        Err(Errno::EINVAL) => fsmount(
            fs_fd.as_fd(),
            FSMOUNT_CLOEXEC,
            mount_attrs & !MOUNT_ATTR_NOSYMFOLLOW,
        )?,
        r => r?,
    };
    Ok((mfd, fs_fd))
}

pub fn mount_credentials_fs(path: &str) -> Result {
    let (mfd, _) = fsmount_credentials_fs()?;
    move_mount(mfd.as_fd(), "", AT_FDCWD, path, MOVE_MOUNT_F_EMPTY_PATH)
}

/// Creates a mount that is not attached anywhere, ID-mapped if there is a user namespace.
pub fn make_fsmount(
    error_log_level: i32,
    what: &str,
    fstype: &str,
    flags: MsFlags,
    options: Option<&str>,
    userns_fd: Option<BorrowedFd>,
) -> Result<OwnedFd> {
    let l = error_log_level;
    let (f, o) = mount_option_mangle(options, flags).map_err(|e| {
        log_full_errno!(
            l,
            e,
            "Failed to mangle mount options {}",
            options.unwrap_or("")
        )
    })?;
    let o = o.unwrap_or_default();
    log_debug!(
        "Creating mount fd for {what} ({fstype}) ({} \"{o}\")...",
        mount_flags_to_string(f)
    );

    let fs_fd = fsopen(fstype, FSOPEN_CLOEXEC)
        .map_err(|e| log_full_errno!(l, e, "Failed to open superblock for \"{fstype}\""))?;
    let fs_fd = fs_fd.as_fd();
    fsconfig_set(fs_fd, "source", Some(what)).map_err(|e| {
        log_full_errno!(
            l,
            e,
            "Failed to set mount source for \"{fstype}\" to \"{what}\""
        )
    })?;
    if f.contains(MsFlags::MS_RDONLY) {
        fsconfig_set(fs_fd, "ro", None).map_err(|e| {
            log_full_errno!(l, e, "Failed to set read only mount flag for \"{fstype}\"")
        })?;
    }
    let mut p = Some(o.as_str());
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::KEEP_QUOTE)
        .map_err(|e| log_full_errno!(l, e, "Failed to parse mount option string \"{o}\""))?
    {
        match word.split_once('=') {
            Some((key, value)) => fsconfig_set(fs_fd, key, Some(value)).map_err(|e| {
                log_full_errno!(
                    l,
                    e,
                    "Failed to set mount option \"{word}\" for \"{fstype}\""
                )
            })?,
            None => fsconfig_set(fs_fd, &word, None).map_err(|e| {
                log_full_errno!(l, e, "Failed to set mount flag \"{word}\" for \"{fstype}\"")
            })?,
        }
    }
    fsconfig_cmd(fs_fd, FSCONFIG_CMD_CREATE).map_err(|e| {
        log_full_errno!(
            l,
            e,
            "Failed to realize fs fd for \"{what}\" (\"{fstype}\")"
        )
    })?;
    let mnt_fd = fsmount(fs_fd, FSMOUNT_CLOEXEC, 0).map_err(|e| {
        log_full_errno!(
            l,
            e,
            "Failed to create mount fd for \"{what}\" (\"{fstype}\")"
        )
    })?;

    let ma = MountAttr {
        attr_clr: ms_flags_to_mount_attr_clr(f),
        attr_set: ms_flags_to_mount_attr(f)
            | if userns_fd.is_some() {
                MOUNT_ATTR_IDMAP
            } else {
                0
            },
        userns_fd: userns_fd.map_or(0, |fd| fd.as_raw_fd() as u64),
        ..Default::default()
    };
    if ma.attr_set != 0 {
        mount_setattr(mnt_fd.as_fd(), "", AT_EMPTY_PATH | AT_RECURSIVE, &ma).map_err(|e| {
            log_full_errno!(
                l,
                e,
                "Failed to set mount flags for \"{what}\" (\"{fstype}\")"
            )
        })?;
    }
    Ok(mnt_fd)
}

fn find_mount(
    dir_fd: BorrowedFd,
    path: &str,
    parse: fn() -> Result<Vec<MountFs>>,
) -> Result<MountFs> {
    let mnt_id = path_get_mnt_id_at(dir_fd, path)
        .map_err(|e| log_debug_errno!(e, "Failed to get mount ID"))?;
    parse()
        .map_err(|e| log_debug_errno!(e, "Failed to parse /proc/self/mountinfo"))?
        .into_iter()
        .find(|fs| fs.id == mnt_id)
        .ok_or_else(|| {
            log_debug!("Cannot find mount ID {mnt_id} from /proc/self/mountinfo.");
            Errno::ESTALE
        })
}

/// The mount the path is on, without the options that only userspace knows about.
pub fn path_get_mount_info_at(dir_fd: BorrowedFd, path: &str) -> Result<MountFs> {
    find_mount(dir_fd, path, libmount_parse_mountinfo)
}

pub fn path_get_mount_info(path: &str) -> Result<MountFs> {
    path_get_mount_info_at(AT_FDCWD, path)
}

/// Also looks at the name of the file system and the `_netdev` option.
pub fn path_is_network_fs_harder_at(dir_fd: BorrowedFd, path: &str) -> Result<bool> {
    let fd = xopenat(
        dir_fd,
        path,
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
    )?;
    if fd_is_network_fs(fd.as_fd())? {
        return Ok(true);
    }
    let fs = find_mount(fd.as_fd(), "", libmount_parse_with_utab)?;
    Ok(fstype_is_network(&fs.fstype) || fstab_test_option(Some(&fs.options()), &["_netdev"]))
}

pub fn path_is_network_fs_harder(path: &str) -> Result<bool> {
    path_is_network_fs_harder_at(AT_FDCWD, path)
}

#[cfg(test)]
#[path = "tests/mount_util.rs"]
mod tests;
