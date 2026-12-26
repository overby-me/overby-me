use crate::errno::errno_is_not_supported;
use crate::fd_util::{AT_FDCWD, fd_reopen_condition, is_fdcwd};
use crate::fs_util::xopenat;
use crate::log::{LOG_DEBUG, LOG_WARNING};
use crate::recurse_dir::{RecurseDirEvent, RecurseDirFlags, RecurseDirResult, recurse_dir_at};
use crate::string_util::empty_to_na;
use crate::{Errno, Result};
use nix::fcntl::OFlag;
use nix::sys::stat::fstat;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

pub const FS_SECRM_FL: u32 = 0x0000_0001;
pub const FS_UNRM_FL: u32 = 0x0000_0002;
pub const FS_COMPR_FL: u32 = 0x0000_0004;
pub const FS_SYNC_FL: u32 = 0x0000_0008;
pub const FS_IMMUTABLE_FL: u32 = 0x0000_0010;
pub const FS_APPEND_FL: u32 = 0x0000_0020;
pub const FS_NODUMP_FL: u32 = 0x0000_0040;
pub const FS_NOATIME_FL: u32 = 0x0000_0080;
pub const FS_NOCOMP_FL: u32 = 0x0000_0400;
pub const FS_JOURNAL_DATA_FL: u32 = 0x0000_4000;
pub const FS_NOTAIL_FL: u32 = 0x0000_8000;
pub const FS_DIRSYNC_FL: u32 = 0x0001_0000;
pub const FS_TOPDIR_FL: u32 = 0x0002_0000;
pub const FS_EXTENT_FL: u32 = 0x0008_0000;
pub const FS_NOCOW_FL: u32 = 0x0080_0000;
pub const FS_PROJINHERIT_FL: u32 = 0x2000_0000;

/// What to apply to a new file before writing to it. `FS_NOCOW_FL` for example has no effect
/// afterwards, others, like `FS_IMMUTABLE_FL`, have to wait.
pub const CHATTR_EARLY_FL: u32 =
    FS_NOATIME_FL | FS_COMPR_FL | FS_NOCOW_FL | FS_NOCOMP_FL | FS_PROJINHERIT_FL;

pub const CHATTR_ALL_FL: u32 = FS_NOATIME_FL
    | FS_SYNC_FL
    | FS_DIRSYNC_FL
    | FS_APPEND_FL
    | FS_COMPR_FL
    | FS_NODUMP_FL
    | FS_EXTENT_FL
    | FS_IMMUTABLE_FL
    | FS_JOURNAL_DATA_FL
    | FS_SECRM_FL
    | FS_UNRM_FL
    | FS_NOTAIL_FL
    | FS_TOPDIR_FL
    | FS_NOCOW_FL
    | FS_PROJINHERIT_FL;

/// For secrets on disk: erased on removal, not dumped, not cached, not copied around.
pub const CHATTR_SECRET_FLAGS: u32 = FS_SECRM_FL | FS_NODUMP_FL | FS_SYNC_FL | FS_NOCOW_FL;

const FS_IOC_GETFLAGS: libc::Ioctl = 0x8008_6601;
const FS_IOC_SETFLAGS: libc::Ioctl = 0x4008_6602;
const FS_IOC_FSGETXATTR: libc::Ioctl = 0x801c_581f;
const FS_IOC_FSSETXATTR: libc::Ioctl = 0x401c_5820;
const FS_XFLAG_PROJINHERIT: u32 = 0x0000_0200;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ChattrApplyFlags: u32 {
        const FALLBACK_BITWISE = 1 << 0;
        const WARN_UNSUPPORTED_FLAGS = 1 << 1;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FsXattr {
    xflags: u32,
    extsize: u32,
    nextents: u32,
    projid: u32,
    cowextsize: u32,
    pad: [u8; 8],
}

/// `EINVAL` is what some file systems return for flags or ioctls they do not know.
pub(crate) fn errno_is_ioctl_not_supported(e: Errno) -> bool {
    errno_is_not_supported(e) || e == Errno::EINVAL
}

pub fn inode_type_can_chattr(mode: libc::mode_t) -> bool {
    matches!(mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR)
}

fn get_flags(fd: BorrowedFd) -> Result<u32> {
    // The kernel transfers 32 bits despite the size in the ioctl number.
    let mut attr = 0u32;
    // SAFETY: the variable outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_GETFLAGS, &raw mut attr) })?;
    Ok(attr)
}

fn set_flags(fd: BorrowedFd, attr: u32) -> Result {
    // SAFETY: the variable outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_SETFLAGS, &raw const attr) })
        .map(drop)
}

/// Outcome of [`chattr_full`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chattr {
    pub changed: bool,
    pub previous: u32,
    pub fin: u32,
}

/// Sets the flags in `mask` to `value`. With `FALLBACK_BITWISE`, flags that are not supported are
/// skipped, and the error is `ENOANO` if one could not be set for another reason.
pub fn chattr_full(
    dir_fd: BorrowedFd,
    path: &str,
    value: u32,
    mask: u32,
    flags: ChattrApplyFlags,
) -> Result<Chattr> {
    let mut oflags = OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    oflags.set(OFlag::O_NOFOLLOW, !path.is_empty());
    let fd = xopenat(dir_fd, path, oflags)?;
    let fd = fd.as_fd();
    // On other inodes the ioctl ends up in a driver, where the same number has other meanings.
    if !inode_type_can_chattr(fstat(fd)?.st_mode) {
        return Err(Errno::ENOTTY);
    }

    let old_attr = get_flags(fd)?;
    let new_attr = (old_attr & !mask) | (value & mask);
    if new_attr == old_attr {
        return Ok(Chattr {
            changed: false,
            previous: old_attr,
            fin: old_attr,
        });
    }
    let e = match set_flags(fd, new_attr) {
        // btrfs silently ignores what it cannot set, so look again.
        Ok(()) if get_flags(fd)? == new_attr => {
            return Ok(Chattr {
                changed: true,
                previous: old_attr,
                fin: new_attr,
            });
        }
        Ok(()) => Errno::EINVAL,
        Err(e) => e,
    };
    if !errno_is_ioctl_not_supported(e) || !flags.contains(ChattrApplyFlags::FALLBACK_BITWISE) {
        return Err(e);
    }

    // The flags may be incompatible with each other, or one of them not supported.
    let mut current_attr = old_attr;
    let mut first_error = None;
    for i in 0..32 {
        let one = 1u32 << i;
        if mask & one == 0 {
            continue;
        }
        let new_one = (current_attr & !one) | (value & one);
        if new_one == current_attr {
            continue;
        }
        if let Err(e) = set_flags(fd, new_one) {
            if !errno_is_ioctl_not_supported(e) {
                return Err(e);
            }
            let level = if flags.contains(ChattrApplyFlags::WARN_UNSUPPORTED_FLAGS) {
                LOG_WARNING
            } else {
                LOG_DEBUG
            };
            log_full_errno!(
                level,
                e,
                "Unable to set file attribute 0x{one:x} on {}, ignoring",
                empty_to_na(Some(path))
            );
            first_error.get_or_insert(e);
            continue;
        }
        current_attr = get_flags(fd)?;
    }
    if current_attr == new_attr {
        return Ok(Chattr {
            changed: true,
            previous: old_attr,
            fin: current_attr,
        });
    }
    Err(first_error.unwrap_or(Errno::ENOANO))
}

pub fn chattr_at(dir_fd: BorrowedFd, path: &str, value: u32, mask: u32) -> Result<bool> {
    Ok(chattr_full(dir_fd, path, value, mask, ChattrApplyFlags::empty())?.changed)
}

pub fn chattr_fd(fd: BorrowedFd, value: u32, mask: u32) -> Result<bool> {
    chattr_at(fd, "", value, mask)
}

pub fn chattr_path(path: &str, value: u32, mask: u32) -> Result<bool> {
    chattr_at(AT_FDCWD, path, value, mask)
}

pub fn chattr_secret(fd: BorrowedFd, flags: ChattrApplyFlags) -> Result<bool> {
    let flags = flags | ChattrApplyFlags::FALLBACK_BITWISE;
    Ok(chattr_full(fd, "", CHATTR_SECRET_FLAGS, CHATTR_SECRET_FLAGS, flags)?.changed)
}

const REOPEN_FLAGS: OFlag = OFlag::O_CLOEXEC.union(OFlag::O_NOCTTY);

pub fn read_attr_fd(fd: BorrowedFd) -> Result<u32> {
    if !inode_type_can_chattr(fstat(fd)?.st_mode) {
        return Err(Errno::ENOTTY);
    }
    let reopened = fd_reopen_condition(fd, REOPEN_FLAGS, OFlag::O_PATH)?;
    get_flags(reopened.as_ref().map_or(fd, |fd| fd.as_fd()))
}

pub fn read_attr_at(dir_fd: BorrowedFd, path: &str) -> Result<u32> {
    if path.is_empty() && !is_fdcwd(dir_fd) {
        return read_attr_fd(dir_fd);
    }
    read_attr_fd(xopenat(dir_fd, path, REOPEN_FLAGS | OFlag::O_NOFOLLOW)?.as_fd())
}

fn get_fsxattr(fd: BorrowedFd) -> Result<FsXattr> {
    let mut attrs = FsXattr::default();
    // SAFETY: the structure outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_FSGETXATTR, &raw mut attrs) })?;
    Ok(attrs)
}

/// The extended flags and the project ID.
pub fn read_fs_xattr_fd(fd: BorrowedFd) -> Result<(u32, u32)> {
    let reopened = fd_reopen_condition(fd, REOPEN_FLAGS, OFlag::O_PATH)?;
    let attrs = get_fsxattr(reopened.as_ref().map_or(fd, |fd| fd.as_fd()))?;
    Ok((attrs.xflags, attrs.projid))
}

pub fn set_proj_id(fd: BorrowedFd, proj_id: u32) -> Result {
    let reopened = fd_reopen_condition(fd, REOPEN_FLAGS, OFlag::O_PATH)?;
    let fd = reopened.as_ref().map_or(fd, |fd| fd.as_fd());
    let mut attrs = get_fsxattr(fd)?;
    let is_dir = fstat(fd)?.st_mode & libc::S_IFMT == libc::S_IFDIR;
    if attrs.projid == proj_id && (!is_dir || attrs.xflags & FS_XFLAG_PROJINHERIT != 0) {
        return Ok(());
    }
    attrs.projid = proj_id;
    if is_dir {
        attrs.xflags |= FS_XFLAG_PROJINHERIT;
    }
    // SAFETY: the structure outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_FSSETXATTR, &raw const attrs) })
        .map(drop)
}

pub fn set_proj_id_recursive(fd: BorrowedFd, proj_id: u32) -> Result {
    recurse_dir_at(
        fd,
        None,
        0,
        None,
        RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::TOPLEVEL | RecurseDirFlags::INODE_FD,
        &mut |event, i| {
            if !matches!(event, RecurseDirEvent::Enter | RecurseDirEvent::Entry)
                || i.de
                    .is_some_and(|de| !matches!(de.kind, libc::DT_DIR | libc::DT_REG))
            {
                return Ok(RecurseDirResult::Continue);
            }
            set_proj_id(i.inode_fd.ok_or(Errno::EBADF)?, proj_id)?;
            Ok(RecurseDirResult::Continue)
        },
    )
    .map(drop)
}

#[cfg(test)]
#[path = "tests/chattr_util.rs"]
mod tests;
