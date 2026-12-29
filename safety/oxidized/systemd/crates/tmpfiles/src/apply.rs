//! Creating inodes, and changing their owner, mode, attributes and labels.
//!
//! Directories in the path may belong to somebody we do not trust, so each path is resolved once,
//! refusing symlinks one unprivileged user has another one follow, and then only the descriptor is used.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;

use nix::fcntl::{AT_FDCWD, OFlag, openat};
use nix::sys::stat::{Mode, SFlag, fstat, mknodat};
use sd_basic::acl_util::{Acl, AclPerm, AclTag, AclType, acls_for_file, inode_type_can_acl};
use sd_basic::btrfs_util::{btrfs_is_subvol, btrfs_subvol_auto_qgroup_fd, btrfs_subvol_make};
use sd_basic::chase::{ChaseFlags, chase, chase_fd};
use sd_basic::chattr_util::{ChattrApplyFlags, FS_DIRSYNC_FL, chattr_full, read_attr_fd};
use sd_basic::copy::{CopyFlags, copy_tree_at};
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::{errno_is_ioctl_not_supported, errno_is_not_supported, errno_is_privilege};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fs_util::{
    SymlinkFlags, fchmod_opath, mkfifoat_atomic, mknodat_atomic, readlinkat_malloc,
    symlinkat_atomic_full_label,
};
use sd_basic::io_util::loop_write;
use sd_basic::label_util::{LabelFixFlags, label_fix_full};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::mkdir::mkdirat_label;
use sd_basic::path_util::{
    dot_or_dot_dot, path_extract_directory, path_extract_filename_full, path_is_absolute,
    path_is_normalized, path_join,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_child};
use sd_basic::selinux_util::{mac_selinux_create_file_clear, mac_selinux_create_file_prepare};
use sd_basic::stat_util::FileStat;
use sd_basic::sysctl_util::sysctl_read_int;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::virt::running_in_chroot;
use sd_basic::xattr_util::{fgetxattr_malloc, xsetxattr, xsetxattr_full};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno,
    log_full_errno_field, log_info, log_warning,
};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::Context;
use crate::item::{FCapsUpdate, Item, ItemType};

/// Whether the inode was there before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Creation {
    Normal,
    Existing,
    /// In place of something else.
    Force,
    /// Not known after copying a tree.
    Unknown,
}

impl Creation {
    fn verb(self) -> &'static str {
        match self {
            Self::Normal => "Created",
            Self::Existing => "Found existing",
            Self::Force => "Created replacement",
            Self::Unknown => "(null)",
        }
    }
}

/// `log_action!(c, "Would do", "Doing", "{} something", ...)`: a message about what is only printed
/// with --dry-run. The first argument of the format is one of the two.
macro_rules! log_action {
    ($c:expr, $would:literal, $doing:literal, $($arg:tt)+) => {
        if $c.args.dry_run {
            sd_basic::log_info!("{} {}", $would, format_args!($($arg)+));
        } else {
            sd_basic::log_debug!("{} {}", $doing, format_args!($($arg)+));
        }
    };
}
pub(crate) use log_action;

pub type Action = fn(&Context, &Item, &str, Creation) -> Result;
pub type FdAction = fn(&Context, &Item, BorrowedFd, &str, Option<&FileStat>, Creation) -> Result;

pub fn file_type(st: &FileStat) -> libc::mode_t {
    st.st_mode & libc::S_IFMT
}

/// The kernel's default if we cannot tell is off.
fn hardlinks_protected() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| match sysctl_read_int("fs/protected_hardlinks") {
        Ok(v) => v > 0,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to read fs.protected_hardlinks sysctl, assuming disabled"
            );
            false
        }
    })
}

/// Somebody may have linked the file of somebody else to where we expect his own.
fn hardlink_vulnerable(st: &FileStat) -> bool {
    file_type(st) != libc::S_IFDIR && st.st_nlink > 1 && !hardlinks_protected()
}

fn process_mask_perms(mut mode: libc::mode_t, current: libc::mode_t) -> libc::mode_t {
    for bits in [0o111, 0o222, 0o444] {
        if current & bits == 0 {
            mode &= !bits;
        }
    }
    if current & libc::S_IFMT != libc::S_IFDIR {
        mode &= !0o7000;
    }
    mode
}

/// The information the caller has already, or what the kernel says.
fn stat_or(fd: BorrowedFd, path: &str, st: Option<&FileStat>) -> Result<FileStat> {
    match st {
        Some(st) => Ok(*st),
        None => fstat(fd).map_err(|e| log_error_errno!(e, "fstat({path}) failed")),
    }
}

pub fn fd_set_perms(
    c: &Context,
    i: &Item,
    fd: BorrowedFd,
    path: &str,
    st: Option<&FileStat>,
    creation: Creation,
) -> Result {
    if i.mode_set || i.uid.is_some() || i.gid.is_some() {
        change_perms(c, i, fd, path, &stat_or(fd, path, st)?, creation)?;
    }

    if c.args.dry_run {
        log_debug!("Would relabel \"{path}\"");
        return Ok(());
    }
    log_debug!("Relabelling \"{path}\"");
    label_fix_full(
        fd,
        None,
        Some(path),
        LabelFixFlags::empty(),
        c.label_context.as_ref(),
    )
}

/// The inode that this creates gets the label for the path from the start. If that fails, there is still [`fd_set_perms`].
fn with_label<T>(
    c: &Context,
    path: &str,
    file_type: libc::mode_t,
    create: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _ = mac_selinux_create_file_prepare(path, file_type, c.label_context.as_ref());
    let r = create();
    mac_selinux_create_file_clear();
    r
}

fn change_perms(
    c: &Context,
    i: &Item,
    fd: BorrowedFd,
    path: &str,
    st: &FileStat,
    creation: Creation,
) -> Result {
    if hardlink_vulnerable(st) {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Refusing to set permissions on hardlinked file {path} while the fs.protected_hardlinks sysctl is turned off."
        ));
    }

    let applies = |only_create: bool| creation != Creation::Existing || !only_create;
    let new_uid = i
        .uid
        .filter(|u| applies(u.only_create))
        .map_or(st.st_uid, |u| u.value);
    let new_gid = i
        .gid
        .filter(|g| applies(g.only_create))
        .map_or(st.st_gid, |g| g.value);
    let do_chown = new_uid != st.st_uid || new_gid != st.st_gid;

    let new_mode = if i.mode_set && applies(i.mode_only_create) {
        if i.mask_perms {
            process_mask_perms(i.mode, st.st_mode)
        } else {
            i.mode
        }
    } else {
        st.st_mode & 0o7777
    };
    let differs = |mode: libc::mode_t| (mode ^ st.st_mode) & 0o7777 != 0;
    let do_chmod = differs(new_mode);
    let symlink = file_type(st) == libc::S_IFLNK;
    let chmod =
        |mode| fchmod_opath(fd, mode).map_err(|e| log_error_errno!(e, "fchmod() of {path} failed"));

    if do_chmod && do_chown {
        // With only the bits that old and new mode have in common, neither the old owner gets more than
        // the old mode allows, nor the new one more than the new mode.
        let m = new_mode & st.st_mode;
        if symlink {
            log_debug!("Skipping temporary mode fix for symlink {path}.");
        } else if !differs(m) {
            log_debug!("\"{path}\" matches temporary mode {m:o} already.");
        } else {
            log_action!(
                c,
                "Would temporarily change",
                "Temporarily changing",
                "\"{path}\" to mode {m:o}"
            );
            if !c.args.dry_run {
                chmod(m)?;
            }
        }
    }

    if do_chown {
        log_action!(
            c,
            "Would change",
            "Changing",
            "\"{path}\" to owner {new_uid}:{new_gid}"
        );
        if !c.args.dry_run {
            let uid = (new_uid != st.st_uid).then_some(new_uid.into());
            let gid = (new_gid != st.st_gid).then_some(new_gid.into());
            nix::unistd::fchownat(fd, "", uid, gid, nix::fcntl::AtFlags::AT_EMPTY_PATH)
                .map_err(|e| log_error_errno!(e, "fchownat() of {path} failed"))?;
        }
    }

    // Also after changing the owner, since the kernel drops some bits then.
    if do_chmod || do_chown {
        if symlink {
            log_debug!("Skipping mode fix for symlink {path}.");
        } else {
            log_action!(
                c,
                "Would change",
                "Changing",
                "\"{path}\" to mode {new_mode:o}"
            );
            if !c.args.dry_run {
                chmod(new_mode)?;
            }
        }
    }
    Ok(())
}

pub fn path_open_parent_safe(c: &Context, path: &str, allow_failure: bool) -> Result<OwnedFd> {
    let (level, ignoring) = if allow_failure {
        (LOG_INFO, ", ignoring")
    } else {
        (LOG_ERR, "")
    };
    if !path_is_normalized(path) {
        return Err(log_full_synthetic!(
            level,
            Errno::EINVAL,
            "Failed to open parent of '{path}': path not normalized{ignoring}."
        ));
    }
    let dn = path_extract_directory(path).map_err(|e| {
        log_full_errno!(
            level,
            e,
            "Unable to determine parent directory of '{path}'{ignoring}"
        )
    })?;
    let flags = if allow_failure {
        ChaseFlags::SAFE
    } else {
        ChaseFlags::SAFE | ChaseFlags::WARN
    };
    chase_fd(&dn, c.args.root.as_deref(), flags).map_err(|e| match e {
        // An unsafe symlink, which ChaseFlags::WARN covers.
        Errno::ENOLINK => e,
        _ => log_full_errno!(level, e, "Failed to open path '{dn}'{ignoring}"),
    })
}

/// Does not follow the last component.
fn path_open_safe(c: &Context, path: &str) -> Result<OwnedFd> {
    if !path_is_normalized(path) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to open invalid path '{path}'."
        ));
    }
    let flags = ChaseFlags::SAFE | ChaseFlags::WARN | ChaseFlags::NOFOLLOW;
    chase_fd(path, c.args.root.as_deref(), flags).map_err(|e| match e {
        Errno::ENOLINK => e,
        Errno::ENOENT => log_debug_errno!(e, "Failed to open path {path}, ignoring"),
        _ => log_error_errno!(e, "Failed to open path {path}"),
    })
}

/// Applies the action to a path that may not exist.
fn path_do(c: &Context, i: &Item, path: &str, creation: Creation, action: FdAction) -> Result {
    match path_open_safe(c, path) {
        Ok(fd) => action(c, i, fd.as_fd(), path, None, creation),
        Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn path_set_perms(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    path_do(c, i, path, creation, fd_set_perms)
}

pub fn path_set_xattrs(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    path_do(c, i, path, creation, fd_set_xattrs)
}

pub fn path_set_acls(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    path_do(c, i, path, creation, fd_set_acls)
}

pub fn path_set_caps(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    if i.fcaps.is_none() {
        return Ok(());
    }
    path_do(c, i, path, creation, fd_set_caps)
}

pub fn path_set_attribute(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    if i.attributes.is_none_or(|a| a.mask == 0) {
        return Ok(());
    }
    path_do(c, i, path, creation, fd_set_attribute)
}

pub fn fd_set_xattrs(
    c: &Context,
    i: &Item,
    fd: BorrowedFd,
    path: &str,
    _: Option<&FileStat>,
    _: Creation,
) -> Result {
    for (name, value) in &i.xattrs {
        log_action!(
            c,
            "Would set",
            "Setting",
            "extended attribute '{name}={value}' on {path}"
        );
        if !c.args.dry_run {
            xsetxattr(fd, "", libc::AT_EMPTY_PATH, name, value).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to set extended attribute {name}={value} on '{path}'"
                )
            })?;
        }
    }
    Ok(())
}

/// The entries with an X applied to a particular file, together with the others.
fn parse_acl_cond_exec(
    fd: BorrowedFd,
    st: &FileStat,
    cond_exec: &Acl,
    access: Option<&Acl>,
    append: bool,
) -> Result<Acl> {
    let executable = |a: &Acl, relevant: fn(AclTag, bool) -> bool| {
        a.entries
            .iter()
            .any(|e| relevant(e.tag, append) && e.perm.contains(AclPerm::EXECUTE))
    };
    let has_exec = if file_type(st) == libc::S_IFDIR {
        true
    } else {
        let old = Acl::get_at(fd, AclType::Access)?;
        // Without appending the entries for users and groups are going to be replaced.
        executable(&old, |tag, append| {
            tag != AclTag::Mask && (append || !matches!(tag, AclTag::User | AclTag::Group))
        }) || access.is_some_and(|a| executable(a, |_, _| true))
    };

    let mut parsed = access.cloned().unwrap_or(Acl {
        entries: Vec::new(),
    });
    for mut e in cond_exec.entries.iter().copied() {
        if !has_exec {
            e.perm -= AclPerm::EXECUTE;
        }
        parsed.entries.push(e);
    }
    if !append {
        parsed.calc_mask_if_needed();
    }
    Ok(parsed)
}

enum AclError {
    Errno(Errno),
    /// The user was told already.
    Logged(Errno),
}

impl From<Errno> for AclError {
    fn from(e: Errno) -> Self {
        Self::Errno(e)
    }
}

fn path_set_acl(
    c: &Context,
    fd: BorrowedFd,
    pretty: &str,
    type_: AclType,
    acl: &Acl,
    modify: bool,
) -> std::result::Result<(), AclError> {
    let mut acl = acl.clone();
    if modify {
        acl = acls_for_file(fd, type_, &acl)?;
        acl.calc_mask_if_needed();
    }
    // Setting the first list may have changed the mode.
    acl.add_base_if_needed(fstat(fd)?.st_mode);

    let t = acl.to_text();
    let name = if type_ == AclType::Access {
        "access"
    } else {
        "default"
    };
    log_action!(c, "Would set", "Setting", "{name} ACL {t} on {pretty}");
    if c.args.dry_run {
        return Ok(());
    }
    acl.set_at(fd, type_).map_err(|e| {
        if errno_is_not_supported(e) {
            return AclError::Errno(e);
        }
        if e == Errno::EINVAL && running_in_chroot() == Ok(true) {
            log_warning!(
                "Setting {name} ACL \"{t}\" on {pretty} failed. A chroot environment was detected, ignoring."
            );
            return AclError::Errno(Errno::EOPNOTSUPP);
        }
        AclError::Logged(log_error_errno!(e, "Setting {name} ACL \"{t}\" on {pretty} failed"))
    })
}

pub fn fd_set_acls(
    c: &Context,
    i: &Item,
    fd: BorrowedFd,
    path: &str,
    st: Option<&FileStat>,
    _: Creation,
) -> Result {
    let st = &stat_or(fd, path, st)?;
    if hardlink_vulnerable(st) {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Refusing to set ACLs on hardlinked file {path} while the fs.protected_hardlinks sysctl is turned off."
        ));
    }
    if !inode_type_can_acl(st.st_mode) {
        log_debug!("Skipping ACL fix for '{path}' (inode type does not support ACLs).");
        return Ok(());
    }

    let set = |type_, acl: &Acl| path_set_acl(c, fd, path, type_, acl, i.append_or_force);
    let mut r = Ok(());
    if let Some(cond_exec) = &i.acl.access_exec {
        let acl = parse_acl_cond_exec(fd, st, cond_exec, i.acl.access.as_ref(), i.append_or_force)
            .map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to parse conditionalized execute bit for \"{path}\""
                )
            })?;
        r = set(AclType::Access, &acl);
    } else if let Some(acl) = &i.acl.access {
        r = set(AclType::Access, acl);
    }
    if r.is_ok()
        && file_type(st) == libc::S_IFDIR
        && let Some(acl) = &i.acl.default
    {
        r = set(AclType::Default, acl);
    }

    match r {
        Ok(()) => Ok(()),
        Err(AclError::Errno(e)) if errno_is_not_supported(e) => {
            log_full_errno_field!(LOG_DEBUG, e, "ACLs not supported by file system at {path}");
            Ok(())
        }
        Err(AclError::Logged(e)) => Err(e),
        Err(AclError::Errno(e)) => Err(log_error_errno!(e, "ACL operation on \"{path}\" failed")),
    }
}

const VFS_CAP_U32: usize = 2;
const VFS_CAP_REVISION_MASK: u32 = 0xFF00_0000;
const VFS_CAP_REVISION_3: u32 = 0x0300_0000;
const VFS_CAP_FLAGS_EFFECTIVE: u32 = 0x1;

/// `struct vfs_ns_cap_data`, all of it little endian.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VfsNsCapData {
    magic_etc: u32,
    permitted: [u32; VFS_CAP_U32],
    inheritable: [u32; VFS_CAP_U32],
    rootid: u32,
}

impl VfsNsCapData {
    fn from_xattr(path: &str, data: &[u8]) -> Result<Self> {
        let invalid = |message| {
            log_debug!("Capabilities of '{path}' are not valid.");
            Err(log_error_synthetic!(Errno::EINVAL, "{message}"))
        };
        let mut words = [0u32; 6];
        for (word, bytes) in words.iter_mut().zip(data.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        if data.len() < 4 {
            return invalid("Extended attributes for capabilities are too small");
        }
        let size = match (words[0] & VFS_CAP_REVISION_MASK) >> 24 {
            1 => 12,
            2 => 20,
            3 => 24,
            _ => return invalid("Unknown type of file capabilities"),
        };
        if data.len() != size {
            return invalid("Size of file capabilities does not match its type");
        }
        Ok(Self {
            magic_etc: words[0],
            permitted: [words[1], words[3]],
            inheritable: [words[2], words[4]],
            rootid: words[5],
        })
    }

    fn to_xattr(self) -> Vec<u8> {
        let (p, i) = (self.permitted, self.inheritable);
        [self.magic_etc, p[0], i[0], p[1], i[1], self.rootid]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect()
    }

    /// Changes the sets of `original`. There is only one bit for the effective set in the end, so
    /// it has to be empty or the same as the others together.
    fn update(original: Option<Self>, set: &FCapsUpdate) -> Result<Self> {
        let mut effective = [0u32; VFS_CAP_U32];
        let mut val = Self {
            magic_etc: VFS_CAP_REVISION_3,
            ..Default::default()
        };
        if let Some(o) = original {
            if o.magic_etc & VFS_CAP_FLAGS_EFFECTIVE != 0 {
                for n in 0..VFS_CAP_U32 {
                    effective[n] = o.permitted[n] | o.inheritable[n];
                }
            }
            val = Self {
                magic_etc: VFS_CAP_REVISION_3,
                ..o
            };
        }
        for n in 0..VFS_CAP_U32 {
            for (word, patch) in [
                (&mut val.inheritable[n], &set.inheritable),
                (&mut val.permitted[n], &set.permitted),
                (&mut effective[n], &set.effective),
            ] {
                *word &= !(patch.mask >> (32 * n)) as u32;
                *word |= (patch.set >> (32 * n)) as u32;
            }
        }
        if effective != [0; VFS_CAP_U32] {
            val.magic_etc |= VFS_CAP_FLAGS_EFFECTIVE;
            if (0..VFS_CAP_U32).any(|n| val.permitted[n] | val.inheritable[n] != effective[n]) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Inconsistent effective bits"
                ));
            }
        }
        if let Some(rootuid) = set.rootuid {
            val.rootid = rootuid;
        }
        Ok(val)
    }
}

pub fn fd_set_caps(
    c: &Context,
    i: &Item,
    fd: BorrowedFd,
    path: &str,
    _: Option<&FileStat>,
    _: Creation,
) -> Result {
    let Some(set) = &i.fcaps else { return Ok(()) };
    let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to fstat({path})"))?;
    if hardlink_vulnerable(&st) {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Refusing to set file capabilities on hardlinked file {path} while the fs.protected_hardlinks sysctl is turned off."
        ));
    }
    if file_type(&st) != libc::S_IFREG {
        log_debug!(
            "Skipping file capabilities for '{path}' (inode type does not support file capabilities)."
        );
        return Ok(());
    }

    const XATTR: &str = "security.capability";
    let mut original = None;
    if i.append_or_force {
        match fgetxattr_malloc(fd, XATTR) {
            Ok(data) => original = Some(VfsNsCapData::from_xattr(path, &data)?),
            Err(Errno::ENODATA) => log_debug!("No capabilities found for '{path}'"),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read capabilities of '{path}'"
                ));
            }
        }
    }
    let val = VfsNsCapData::update(original, set)?;

    log_action!(
        c,
        "Would try to set",
        "Trying to set",
        "capabilities on {path}"
    );
    if !c.args.dry_run {
        xsetxattr_full(fd, "", libc::AT_EMPTY_PATH, XATTR, &val.to_xattr(), 0)
            .map_err(|e| log_error_errno!(e, "Failed to setcap '{path}'"))?;
    }
    Ok(())
}

pub fn fd_set_attribute(
    c: &Context,
    i: &Item,
    fd: BorrowedFd,
    path: &str,
    st: Option<&FileStat>,
    _: Creation,
) -> Result {
    let Some(a) = i.attributes.filter(|a| a.mask != 0) else {
        return Ok(());
    };
    let st = stat_or(fd, path, st)?;

    // The ioctl would go to the driver of a device node.
    if !matches!(file_type(&st), libc::S_IFREG | libc::S_IFDIR) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Setting file flags is only supported on regular files and directories, cannot set on '{path}'."
        ));
    }

    let mut f = a.value & a.mask;
    if file_type(&st) != libc::S_IFDIR {
        f &= !FS_DIRSYNC_FL;
    }
    log_action!(
        c,
        "Would try to set",
        "Trying to set",
        "file attributes 0x{:08x} on {path}",
        f & a.mask
    );
    if c.args.dry_run {
        return Ok(());
    }

    let fd = fd_reopen(fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOATIME)
        .map_err(|e| log_error_errno!(e, "Failed to reopen '{path}'"))?;
    let previous = read_attr_fd(fd.as_fd()).unwrap_or(0);
    match chattr_full(
        fd.as_fd(),
        "",
        f,
        a.mask,
        ChattrApplyFlags::FALLBACK_BITWISE,
    ) {
        Ok(_) => {}
        Err(Errno::ENOANO) => log_warning!(
            "Cannot set file attributes for '{path}', maybe due to incompatibility in specified attributes, \
             previous=0x{previous:08x}, current=0x{:08x}, expected=0x{:08x}, ignoring.",
            read_attr_fd(fd.as_fd()).unwrap_or(0),
            (previous & !a.mask) | (f & a.mask)
        ),
        Err(e) => {
            let level = if errno_is_ioctl_not_supported(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(
                level,
                e,
                "Cannot set file attributes for '{path}', value=0x{:08x}, mask=0x{:08x}, ignoring",
                a.value,
                a.mask
            );
        }
    }
    Ok(())
}

fn write_argument_data(c: &Context, i: &Item, fd: BorrowedFd, path: &str) -> Result {
    let data = i.data();
    if data.is_empty() {
        return Ok(());
    }
    log_action!(c, "Would write", "Writing", "to \"{path}\"");
    if !c.args.dry_run {
        loop_write(fd, data).map_err(|e| log_error_errno!(e, "Failed to write file \"{path}\""))?;
    }
    Ok(())
}

/// The name in the directory. `what` completes the message for a path that ends in a slash.
pub fn filename(path: &str, what: &str) -> Result<String> {
    let (bn, is_directory) = path_extract_filename_full(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{path}'"))?;
    if is_directory && !what.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EISDIR,
            "Cannot open path '{path}' for {what}, is a directory."
        ));
    }
    Ok(bn)
}

fn open_at(dir_fd: BorrowedFd, name: &str, flags: OFlag, mode: libc::mode_t) -> Result<OwnedFd> {
    openat(
        dir_fd,
        name,
        flags | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(mode),
    )
}

fn pin(dir_fd: BorrowedFd, name: &str) -> Result<OwnedFd> {
    open_at(dir_fd, name, OFlag::O_NOFOLLOW | OFlag::O_PATH, 0)
}

const WRITE_FLAGS: OFlag = OFlag::O_NONBLOCK
    .union(OFlag::O_WRONLY)
    .union(OFlag::O_NOCTTY);

pub fn write_one_file(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    let bn = filename(path, "writing")?;
    let dir_fd = path_open_parent_safe(c, path, i.allow_failure)?;

    // Follows symlinks, and with --dry-run the descriptor cannot be used to write by mistake.
    let mut flags = WRITE_FLAGS;
    flags.set(OFlag::O_APPEND, i.append_or_force);
    flags.set(OFlag::O_PATH, c.args.dry_run);
    let fd = match open_at(dir_fd.as_fd(), &bn, flags, i.mode) {
        Ok(fd) => fd,
        Err(e @ Errno::ENOENT) => {
            log_debug_errno!(e, "Not writing missing file \"{path}\"");
            return Ok(());
        }
        Err(e) if i.allow_failure => {
            return Err(log_debug_errno!(
                e,
                "Failed to open file \"{path}\", ignoring"
            ));
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open file \"{path}\"")),
    };

    write_argument_data(c, i, fd.as_fd(), path)?;
    fd_set_perms(c, i, fd.as_fd(), path, None, creation)
}

pub fn create_file(c: &Context, i: &Item, path: &str) -> Result {
    let bn = filename(path, "writing")?;
    if c.args.dry_run {
        // The directory may not exist, so do not even try to open it.
        log_info!("Would create file {path}");
        return Ok(());
    }
    let dir_fd = path_open_parent_safe(c, path, i.allow_failure)?;

    let fd = {
        let _umask = UmaskGuard::new(0);
        let flags = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | WRITE_FLAGS;
        with_label(c, path, libc::S_IFREG, || {
            open_at(dir_fd.as_fd(), &bn, flags, i.mode)
        })
    };
    match fd {
        Ok(fd) => {
            write_argument_data(c, i, fd.as_fd(), path)?;
            fd_set_perms(c, i, fd.as_fd(), path, None, Creation::Normal)
        }
        // Even on a read-only file system. That is only a problem if we have to change something.
        Err(Errno::EEXIST) => {
            let fd = pin(dir_fd.as_fd(), &bn)
                .map_err(|e| log_error_errno!(e, "Failed to reopen file {path}"))?;
            let st = stat_regular(fd.as_fd(), path)?;
            fd_set_perms(c, i, fd.as_fd(), path, Some(&st), Creation::Existing)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to create file {path}")),
    }
}

fn stat_regular(fd: BorrowedFd, path: &str) -> Result<FileStat> {
    let st = fstat(fd).map_err(|e| log_error_errno!(e, "stat({path}) failed"))?;
    if file_type(&st) != libc::S_IFREG {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "{path} exists and is not a regular file."
        ));
    }
    Ok(st)
}

pub fn truncate_file(c: &Context, i: &Item, path: &str) -> Result {
    let bn = filename(path, "truncation")?;
    let dir_fd = path_open_parent_safe(c, path, i.allow_failure)?;
    if c.args.dry_run {
        log_info!("Would truncate {path}");
        return Ok(());
    }

    // Without O_TRUNC, whose effect on something else than a regular file is not specified.
    let flags = OFlag::O_NOFOLLOW | WRITE_FLAGS;
    let mut creation = Creation::Existing;
    let mut fd = open_at(dir_fd.as_fd(), &bn, flags, i.mode);
    if matches!(fd, Err(Errno::ENOENT)) {
        creation = Creation::Normal;
        let _umask = UmaskGuard::new(0);
        fd = with_label(c, path, libc::S_IFREG, || {
            open_at(dir_fd.as_fd(), &bn, flags | OFlag::O_CREAT, i.mode)
        });
    }

    let mut erofs = false;
    let fd = match fd {
        Ok(fd) => fd,
        // Fine as long as the file is empty and has the right mode and owner.
        Err(Errno::EROFS) => {
            erofs = true;
            creation = Creation::Existing;
            pin(dir_fd.as_fd(), &bn).map_err(|e| match e {
                Errno::ENOENT => {
                    log_error_synthetic!(
                        Errno::EROFS,
                        "Cannot create file {path} on a read-only file system."
                    )
                }
                _ => log_error_errno!(e, "Failed to reopen file {path}"),
            })?
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open/create file {path}")),
    };

    let mut st = Some(stat_regular(fd.as_fd(), path)?);
    if st.is_some_and(|st| st.st_size > 0) {
        nix::unistd::ftruncate(&fd, 0).map_err(|e| {
            log_error_errno!(
                if erofs { Errno::EROFS } else { e },
                "Failed to truncate file {path}"
            )
        })?;
        st = None;
    }
    log_debug!("\"{path}\" has been created.");

    if i.has_argument() {
        write_argument_data(c, i, fd.as_fd(), path)?;
    }
    fd_set_perms(c, i, fd.as_fd(), path, st.as_ref(), creation)
}

pub fn copy_files(c: &Context, i: &Item) -> Result {
    let (from, path) = (i.arg(), i.path.as_str());
    log_action!(c, "Would copy", "Copying", "tree \"{from}\" to \"{path}\"");
    if c.args.dry_run {
        return Ok(());
    }

    let bn = filename(path, "")?;
    let dfd = path_open_parent_safe(c, path, i.allow_failure)?;
    let merge = if i.append_or_force {
        CopyFlags::MERGE
    } else {
        CopyFlags::MERGE_EMPTY
    };
    let r = copy_tree_at(
        AT_FDCWD,
        from,
        dfd.as_fd(),
        &bn,
        i.uid.map(|u| u.value),
        i.gid.map(|g| g.value),
        merge | CopyFlags::MAC_CREATE | CopyFlags::HARDLINKS,
    );

    let fd = pin(dfd.as_fd(), &bn);
    // The original error is the more interesting one.
    match (r, &fd) {
        (Err(e), Err(_)) => return Err(log_error_errno!(e, "Failed to copy files to {path}")),
        (Err(e), _) if !matches!(e, Errno::EEXIST | Errno::EROFS) => {
            return Err(log_error_errno!(e, "Failed to copy files to {path}"));
        }
        _ => {}
    }
    let fd = fd.map_err(|e| log_error_errno!(e, "Failed to openat({path})"))?;

    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to fstat({path})"))?;
    let a =
        nix::sys::stat::lstat(from).map_err(|e| log_error_errno!(e, "Failed to lstat({from})"))?;
    if file_type(&st) != file_type(&a) {
        log_debug!("Can't copy to {path}, file exists already and is of different type");
        return Ok(());
    }
    fd_set_perms(c, i, fd.as_fd(), path, Some(&st), Creation::Unknown)
}

/// None if nothing was done, because of --dry-run.
pub fn create_directory_or_subvolume(
    c: &Context,
    path: &str,
    mode: libc::mode_t,
    mut subvol: bool,
    allow_failure: bool,
) -> Result<Option<(OwnedFd, FileStat, Creation)>> {
    let bn = filename(path, "")?;
    let pfd = path_open_parent_safe(c, path, allow_failure)?;

    let mut r = Ok(());
    if subvol {
        // In something that is only a directory tree, like many chroots, do not start with subvolumes.
        subvol = getenv_bool("SYSTEMD_TMPFILES_FORCE_SUBVOL").unwrap_or_else(|e| {
            if e != Errno::ENXIO {
                log_full_errno_field!(
                    LOG_WARNING,
                    e,
                    "Cannot parse value of $SYSTEMD_TMPFILES_FORCE_SUBVOL, ignoring."
                );
            }
            btrfs_is_subvol(c.args.root.as_deref().unwrap_or("/")) == Ok(true)
        });
    }
    if subvol {
        log_action!(c, "Would create", "Creating", "btrfs subvolume {path}");
        if !c.args.dry_run {
            let _umask = UmaskGuard::new(!mode & 0o777);
            r = btrfs_subvol_make(pfd.as_fd(), &bn);
        }
    }
    if !subvol || r.is_err_and(errno_is_not_supported) {
        log_action!(c, "Would create", "Creating", "directory \"{path}\"");
        if !c.args.dry_run {
            let _umask = UmaskGuard::new(0);
            r = mkdirat_label(pfd.as_fd(), &bn, mode, c.label_context.as_ref());
        }
    }
    if c.args.dry_run {
        return Ok(None);
    }
    let creation = if r.is_ok() {
        Creation::Normal
    } else {
        Creation::Existing
    };

    let flags = OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_PATH;
    let fd = open_at(pfd.as_fd(), &bn, flags, 0).map_err(|e| {
        if e == Errno::ENOTDIR {
            return log_error_synthetic!(
                Errno::EEXIST,
                "\"{path}\" already exists and is not a directory."
            );
        }
        match r {
            Err(e) => log_full_errno!(
                if allow_failure { LOG_INFO } else { LOG_ERR },
                e,
                "Failed to create directory or subvolume \"{path}\"{}",
                if allow_failure { ", ignoring" } else { "" }
            ),
            Ok(()) => log_error_errno!(
                e,
                "Failed to open directory/subvolume we just created '{path}'"
            ),
        }
    })?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to fstat({path})"))?;
    log_debug!("{} directory \"{path}\".", creation.verb());
    Ok(Some((fd, st, creation)))
}

pub fn create_directory(c: &Context, i: &Item, path: &str) -> Result {
    if c.args.dry_run {
        log_info!("Would create directory {path}");
        return Ok(());
    }
    match create_directory_or_subvolume(c, path, i.mode, false, i.allow_failure) {
        Ok(Some((fd, st, creation))) => fd_set_perms(c, i, fd.as_fd(), path, Some(&st), creation),
        Ok(None) | Err(Errno::EEXIST) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn create_subvolume(c: &Context, i: &Item, path: &str) -> Result {
    if c.args.dry_run {
        log_info!("Would create subvolume {path}");
        return Ok(());
    }
    let (fd, st, creation) =
        match create_directory_or_subvolume(c, path, i.mode, true, i.allow_failure) {
            Ok(Some(v)) => v,
            Ok(None) | Err(Errno::EEXIST) => return Ok(()),
            Err(e) => return Err(e),
        };

    let mut q = Ok(());
    let new_quota = i.type_ == ItemType::CreateSubvolumeNewQuota;
    if creation == Creation::Normal
        && (new_quota || i.type_ == ItemType::CreateSubvolumeInheritQuota)
    {
        let ignored = |e: Errno, why: &str| {
            log_debug!(
                "Couldn't adjust quota for subvolume \"{}\" ({why}): {}",
                i.path,
                sd_basic::errno::strerror(e)
            );
        };
        match btrfs_subvol_auto_qgroup_fd(fd.as_fd(), 0, new_quota) {
            Err(e @ Errno::ENOTTY) => ignored(e, "unsupported fs or dir not a subvolume"),
            Err(e @ Errno::EROFS) => ignored(e, "fs is read-only"),
            Err(e @ Errno::ENOTCONN) => ignored(e, "quota support is disabled"),
            Err(e) => {
                q = Err(log_error_errno!(
                    e,
                    "Failed to adjust quota for subvolume \"{}\"",
                    i.path
                ))
            }
            Ok(true) => log_debug!("Adjusted quota for subvolume \"{}\".", i.path),
            Ok(false) => {
                log_debug!(
                    "Quota for subvolume \"{}\" already in place, no change made.",
                    i.path
                );
            }
        }
    }
    let r = fd_set_perms(c, i, fd.as_fd(), path, Some(&st), creation);
    q.and(r)
}

pub fn empty_directory(c: &Context, i: &Item, path: &str, creation: Creation) -> Result {
    let fd = match chase_fd(
        path,
        c.args.root.as_deref(),
        ChaseFlags::SAFE | ChaseFlags::WARN,
    ) {
        Ok(fd) => fd,
        Err(e @ Errno::ENOLINK) => return Err(e),
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(LOG_DEBUG, e, "Skipping missing directory: {path}");
            return Ok(());
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open directory '{path}'")),
    };
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to fstat({path})"))?;
    if file_type(&st) != libc::S_IFDIR {
        log_warning!("'{path}' already exists and is not a directory.");
        return Ok(());
    }
    fd_set_perms(c, i, fd.as_fd(), path, Some(&st), creation)
}

/// How `create_node()` makes the inode, and what it says about it.
struct Node<'a> {
    file_type: libc::mode_t,
    /// "device node '/foo'", for errors
    create: String,
    just_created: String,
    wrong_type: &'a str,
    not_a: &'a str,
}

fn make_node(c: &Context, dfd: BorrowedFd, bn: &str, i: &Item, file_type: libc::mode_t) -> Result {
    let perm = Mode::from_bits_truncate(i.mode);
    let kind = SFlag::from_bits_truncate(file_type);
    with_label(c, &i.path, file_type, || {
        mknodat(dfd, bn, kind, perm, i.major_minor)
    })
}

/// Creates the inode, or replaces what is there if asked to. None if there is nothing left to do.
fn create_node(
    c: &Context,
    i: &Item,
    dfd: BorrowedFd,
    bn: &str,
    n: &Node,
) -> Result<Option<(OwnedFd, FileStat, Creation)>> {
    let path = i.path.as_str();
    let r = {
        let _umask = UmaskGuard::new(0);
        make_node(c, dfd, bn, i, n.file_type)
    };
    let device = n.file_type != libc::S_IFIFO;
    let skip = |e: Errno| {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "We lack permissions, possibly because of cgroup configuration; skipping creation of device node '{path}'."
        );
        Ok(None)
    };

    // Whatever the error is, it may be there already.
    let fd = match (pin(dfd, bn), r) {
        (Ok(fd), _) => fd,
        (Err(_), Err(e)) if device && errno_is_privilege(e) => return skip(e),
        (Err(_), Err(e)) => return Err(log_error_errno!(e, "Failed to create {}", n.create)),
        (Err(e), Ok(())) => return Err(log_error_errno!(e, "Failed to open {}", n.just_created)),
    };
    let stat = |fd: &OwnedFd| fstat(fd).map_err(|e| log_error_errno!(e, "Failed to fstat({path})"));
    let st = stat(&fd)?;
    if file_type(&st) == n.file_type {
        let creation = if r.is_ok() {
            Creation::Normal
        } else {
            Creation::Existing
        };
        return Ok(Some((fd, st, creation)));
    }
    if !i.append_or_force {
        log_warning!("\"{path}\" already exists and is not a {}.", n.not_a);
        return Ok(None);
    }
    drop(fd);

    let mut r = {
        let _umask = UmaskGuard::new(0);
        with_label(c, path, n.file_type, || {
            if device {
                mknodat_atomic(dfd, bn, i.mode | n.file_type, i.major_minor)
            } else {
                mkfifoat_atomic(dfd, bn, i.mode)
            }
        })
    };
    if device
        && let Err(e) = r
        && errno_is_privilege(e)
    {
        return skip(e);
    }
    if matches!(r, Err(Errno::EISDIR | Errno::EEXIST | Errno::ENOTEMPTY)) {
        rm_rf_child(dfd, bn, RemoveFlags::PHYSICAL)
            .map_err(|e| log_error_errno!(e, "rm -rf {path} failed"))?;
        r = make_node(c, dfd, bn, i, n.file_type);
    }
    r.map_err(|e| log_error_errno!(e, "Failed to create {}", n.create))?;

    let fd = pin(dfd, bn).map_err(|e| log_error_errno!(e, "Failed to open {}", n.just_created))?;
    let st = stat(&fd)?;
    // Before the owner is changed below.
    if file_type(&st) != n.file_type {
        return Err(log_error_synthetic!(Errno::EBADF, "{}", n.wrong_type));
    }
    Ok(Some((fd, st, Creation::Force)))
}

pub fn create_device(c: &Context, i: &Item, file_type: libc::mode_t) -> Result {
    let path = i.path.as_str();
    let bn = filename(path, "creating device node")?;
    if c.args.dry_run {
        log_info!("Would create device node {path}");
        return Ok(());
    }
    let dfd = path_open_parent_safe(c, path, i.allow_failure)?;
    let node = Node {
        file_type,
        create: format!("device node '{path}'"),
        just_created: format!("device node '{path}' we just created"),
        wrong_type: "Device node we just created is not a device node, refusing.",
        not_a: "device node",
    };
    let Some((fd, st, creation)) = create_node(c, i, dfd.as_fd(), &bn, &node)? else {
        return Ok(());
    };

    log_debug!(
        "{} {} device node \"{path}\" {}:{}.",
        creation.verb(),
        if file_type == libc::S_IFBLK {
            "block"
        } else {
            "char"
        },
        libc::major(i.major_minor),
        libc::minor(i.major_minor)
    );
    fd_set_perms(c, i, fd.as_fd(), path, Some(&st), creation)
}

pub fn create_fifo(c: &Context, i: &Item) -> Result {
    let path = i.path.as_str();
    let bn = filename(path, "creating FIFO")?;
    if c.args.dry_run {
        log_info!("Would create fifo {path}");
        return Ok(());
    }
    let pfd = path_open_parent_safe(c, path, i.allow_failure)?;
    let node = Node {
        file_type: libc::S_IFIFO,
        create: format!("FIFO {path}"),
        just_created: format!("FIFO we just created {path}"),
        wrong_type: "FIFO inode we just created is not a FIFO, refusing.",
        not_a: "FIFO",
    };
    let Some((fd, st, creation)) = create_node(c, i, pfd.as_fd(), &bn, &node)? else {
        return Ok(());
    };
    log_debug!("{} fifo \"{path}\".", creation.verb());
    fd_set_perms(c, i, fd.as_fd(), path, Some(&st), creation)
}

pub fn create_symlink(c: &Context, i: &Item) -> Result {
    let (target, path) = (i.arg(), i.path.as_str());

    if i.ignore_if_target_missing {
        let mut flags = ChaseFlags::SAFE | ChaseFlags::NOFOLLOW;
        let resolved = if path_is_absolute(target) {
            flags |= ChaseFlags::PREFIX_ROOT;
            target.to_string()
        } else {
            let dn = path_extract_directory(path).map_err(|e| {
                log_error_errno!(e, "Failed to extract directory from path '{path}'")
            })?;
            path_join(&[&dn, target])
        };
        match chase(&resolved, c.args.root.as_deref(), flags) {
            Ok(_) => {}
            Err(e @ Errno::ENOENT) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Symlink source path '{target}' does not exist, skipping line."
                );
                return Ok(());
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to check if symlink source path '{target}' exists"
                ));
            }
        }
    }

    let bn = filename(path, "creating symlink")?;
    if c.args.dry_run {
        log_info!("Would create symlink {path} -> {target}");
        return Ok(());
    }
    let pfd = path_open_parent_safe(c, path, i.allow_failure)?;

    let r = with_label(c, path, libc::S_IFLNK, || {
        nix::unistd::symlinkat(target, &pfd, bn.as_str())
    });
    let mut creation = if r.is_ok() {
        Creation::Normal
    } else {
        Creation::Existing
    };
    let mut fd = pin(pfd.as_fd(), &bn).map_err(|e| match r {
        Err(e) => log_error_errno!(e, "Failed to create symlink '{path}'"),
        Ok(()) => log_error_errno!(e, "Failed to open symlink we just created '{path}'"),
    })?;
    let stat = |fd: &OwnedFd| fstat(fd).map_err(|e| log_error_errno!(e, "Failed to fstat({path})"));
    let mut st = stat(&fd)?;

    let good = file_type(&st) == libc::S_IFLNK
        && readlinkat_malloc(fd.as_fd(), "")
            .map_err(|e| log_error_errno!(e, "readlinkat({path}) failed"))?
            == target;
    if !good {
        if !i.append_or_force {
            log_debug!("\"{path}\" is not a symlink or does not point to the correct path.");
            return Ok(());
        }
        drop(fd);

        let replace = || {
            let context = c.label_context.as_ref();
            symlinkat_atomic_full_label(target, pfd.as_fd(), &bn, SymlinkFlags::LABEL, context)
        };
        let mut r = replace();
        if matches!(r, Err(Errno::EISDIR | Errno::EEXIST | Errno::ENOTEMPTY)) {
            rm_rf_child(pfd.as_fd(), &bn, RemoveFlags::PHYSICAL)
                .map_err(|e| log_error_errno!(e, "rm -rf {path} failed"))?;
            r = replace();
        }
        r.map_err(|e| log_error_errno!(e, "symlink({target}, {path}) failed"))?;

        fd = pin(pfd.as_fd(), &bn)
            .map_err(|e| log_error_errno!(e, "Failed to open symlink we just created '{path}'"))?;
        st = stat(&fd)?;
        // Before the owner is changed below.
        if file_type(&st) != libc::S_IFLNK {
            return Err(log_error_synthetic!(
                Errno::EBADF,
                "Symlink we just created is not a symlink, refusing."
            ));
        }
        creation = Creation::Force;
    }

    log_debug!("{} symlink \"{path}\".", creation.verb());
    fd_set_perms(c, i, fd.as_fd(), path, Some(&st), creation)
}

/// Applies the action to everything below `path` too. Goes on after an error, the first one counts.
fn item_do(
    c: &Context,
    i: &Item,
    fd: &OwnedFd,
    path: &str,
    creation: Creation,
    action: FdAction,
) -> Result {
    let st = fstat(fd).map_err(|e| log_error_errno!(e, "fstat() on file failed"))?;
    let mut r = action(c, i, fd.as_fd(), path, Some(&st), creation);
    if file_type(&st) != libc::S_IFDIR {
        return r;
    }

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = match fd_reopen(fd.as_fd(), flags).and_then(nix::dir::Dir::from_fd) {
        Ok(d) => d,
        Err(e) => return r.and(Err(log_error_errno!(e, "Failed to opendir() '{path}'"))),
    };
    for de in d.iter() {
        let name = match &de {
            Ok(de) => de.file_name().to_string_lossy(),
            Err(e) => return r.and(Err(*e)),
        };
        if dot_or_dot_dot(&name) {
            continue;
        }
        match pin(fd.as_fd(), &name) {
            Ok(de_fd) => {
                let de_path = path_join(&[path, &name]);
                r = r.and(item_do(c, i, &de_fd, &de_path, Creation::Existing, action));
            }
            Err(Errno::ENOENT) => {}
            Err(e) => r = r.and(Err(log_error_errno!(e, "Failed to open file '{name}'"))),
        }
    }
    r
}

/// The paths that a pattern matches. Reading the directories does not change their access time.
fn glob(i: &Item) -> Result<Vec<String>> {
    let flags = libc::GLOB_NOSORT | libc::GLOB_BRACE;
    match sd_basic::glob_util::safe_glob_full(&i.path, flags, Some(crate::clean::opendir_nomod_c)) {
        Ok(paths) => Ok(paths),
        Err(Errno::ENOENT) => Ok(Vec::new()),
        Err(e) => Err(log_error_errno!(e, "Failed to glob '{}'", i.path)),
    }
}

pub fn glob_item(c: &Context, i: &Item, action: Action) -> Result {
    let mut r = Ok(());
    for path in &glob(i)? {
        r = r.and(action(c, i, path, Creation::Existing));
    }
    r
}

pub fn glob_item_recursively(c: &Context, i: &Item, action: FdAction) -> Result {
    let mut r = Ok(());
    for path in &glob(i)? {
        // As opposed to a normal open(), this does not trigger automounts or drivers.
        let q = path_open_safe(c, path)
            .and_then(|fd| item_do(c, i, &fd, path, Creation::Existing, action));
        r = r.and(q);
    }
    r
}
