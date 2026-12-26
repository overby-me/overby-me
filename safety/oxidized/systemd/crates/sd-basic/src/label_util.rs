use crate::Result;
use crate::btrfs_util::btrfs_subvol_make;
use crate::fd_util::AT_FDCWD;
use crate::smack_util::{mac_smack_fix, mac_smack_fix_full, mac_smack_init};
use nix::sys::stat::{Mode, SFlag, mknodat};
use nix::unistd::symlinkat;
use std::os::fd::BorrowedFd;
use std::sync::{PoisonError, RwLock};

/// Called around the creation of inodes, so that they get their security label. The path is
/// relative to the descriptor, or empty if that is the inode itself.
#[derive(Clone, Copy)]
pub struct LabelOps {
    pub pre: Option<fn(dir_fd: BorrowedFd, path: &str, mode: libc::mode_t) -> Result>,
    pub post: Option<fn(dir_fd: BorrowedFd, path: &str, created: bool) -> Result>,
}

static LABEL_OPS: RwLock<Option<LabelOps>> = RwLock::new(None);

/// `EBUSY` if there are some already.
pub fn label_ops_set(ops: LabelOps) -> Result {
    let mut current = LABEL_OPS.write().unwrap_or_else(PoisonError::into_inner);
    if current.is_some() {
        return Err(crate::Errno::EBUSY);
    }
    *current = Some(ops);
    Ok(())
}

pub fn label_ops_reset() {
    *LABEL_OPS.write().unwrap_or_else(PoisonError::into_inner) = None;
}

fn label_ops() -> Option<LabelOps> {
    *LABEL_OPS.read().unwrap_or_else(PoisonError::into_inner)
}

pub fn label_ops_pre(dir_fd: BorrowedFd, path: &str, mode: libc::mode_t) -> Result {
    label_ops()
        .and_then(|ops| ops.pre)
        .map_or(Ok(()), |pre| pre(dir_fd, path, mode))
}

pub fn label_ops_post(dir_fd: BorrowedFd, path: &str, created: bool) -> Result {
    label_ops()
        .and_then(|ops| ops.post)
        .map_or(Ok(()), |post| post(dir_fd, path, created))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct LabelFixFlags: u32 {
        const IGNORE_ENOENT = 1 << 0;
        const IGNORE_EROFS = 1 << 1;
    }
}

/// Gives an inode the label the policy has for `label_path`, by default its own path. Without
/// `inode_path` the inode is the one of the descriptor.
///
/// Smack is the only module we know, as SELinux is not compiled in upstream either.
pub fn label_fix_full(
    atfd: BorrowedFd,
    inode_path: Option<&str>,
    label_path: Option<&str>,
    flags: LabelFixFlags,
) -> Result {
    mac_smack_fix_full(atfd, inode_path, label_path, flags)
}

pub fn label_fix(path: &str, flags: LabelFixFlags) -> Result {
    label_fix_full(AT_FDCWD, Some(path), Some(path), flags)
}

pub fn symlink_label(old_path: &str, new_path: &str) -> Result {
    symlinkat(old_path, AT_FDCWD, new_path)?;
    mac_smack_fix(new_path, LabelFixFlags::empty())
}

/// `mode` includes the type.
pub fn mknodat_label(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    dev: libc::dev_t,
) -> Result {
    let kind = SFlag::from_bits_truncate(mode & libc::S_IFMT);
    mknodat(
        dir_fd,
        path,
        kind,
        Mode::from_bits_truncate(mode & !libc::S_IFMT),
        dev,
    )?;
    mac_smack_fix_full(dir_fd, Some(path), None, LabelFixFlags::empty())
}

pub fn mknod_label(path: &str, mode: libc::mode_t, dev: libc::dev_t) -> Result {
    mknodat_label(AT_FDCWD, path, mode, dev)
}

pub fn btrfs_subvol_make_label(path: &str) -> Result {
    btrfs_subvol_make(AT_FDCWD, path)?;
    mac_smack_fix(path, LabelFixFlags::empty())
}

pub fn mac_init() -> Result {
    mac_smack_init()
}

/// Without loading the policy of SELinux, which would be slow.
pub fn mac_init_lazy() -> Result {
    mac_smack_init()
}
