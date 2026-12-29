use crate::Result;
use crate::btrfs_util::btrfs_subvol_make;
use crate::fd_util::AT_FDCWD;
use crate::path_util::empty_or_root;
use crate::selinux_util::{
    LabelContext, mac_selinux_create_file_clear, mac_selinux_create_file_prepare,
    mac_selinux_create_file_prepare_at, mac_selinux_fix_full, mac_selinux_init,
    mac_selinux_init_lazy, mac_selinux_label_context_new, mac_selinux_use,
};
use crate::smack_util::{mac_smack_fix, mac_smack_fix_full, mac_smack_init, mac_smack_use};
use nix::sys::stat::{Mode, SFlag, mknodat};
use nix::unistd::symlinkat;
use std::os::fd::BorrowedFd;
use std::sync::{PoisonError, RwLock};

type LabelOpsPre = fn(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result;
type LabelOpsPost = fn(
    dir_fd: BorrowedFd,
    path: &str,
    created: bool,
    label_context: Option<&LabelContext>,
) -> Result;

/// Called around the creation of inodes, so that they get their security label. The path is
/// relative to the descriptor, or empty if that is the inode itself.
#[derive(Clone, Copy)]
pub struct LabelOps {
    pub pre: Option<LabelOpsPre>,
    pub post: Option<LabelOpsPost>,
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

pub fn label_ops_pre(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result {
    label_ops()
        .and_then(|ops| ops.pre)
        .map_or(Ok(()), |pre| pre(dir_fd, path, mode, label_context))
}

pub fn label_ops_post(
    dir_fd: BorrowedFd,
    path: &str,
    created: bool,
    label_context: Option<&LabelContext>,
) -> Result {
    label_ops()
        .and_then(|ops| ops.post)
        .map_or(Ok(()), |post| post(dir_fd, path, created, label_context))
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
pub fn label_fix_full(
    atfd: BorrowedFd,
    inode_path: Option<&str>,
    label_path: Option<&str>,
    flags: LabelFixFlags,
    label_context: Option<&LabelContext>,
) -> Result {
    let r = mac_selinux_fix_full(atfd, inode_path, label_path, flags, label_context);
    let q = mac_smack_fix_full(atfd, inode_path, label_path, flags);
    r.and(q)
}

pub fn label_fix(path: &str, flags: LabelFixFlags) -> Result {
    label_fix_full(AT_FDCWD, Some(path), Some(path), flags, None)
}

pub fn symlink_label(old_path: &str, new_path: &str) -> Result {
    mac_selinux_create_file_prepare(new_path, libc::S_IFLNK, None)?;
    let r = symlinkat(old_path, AT_FDCWD, new_path);
    mac_selinux_create_file_clear();
    r?;
    mac_smack_fix(new_path, LabelFixFlags::empty())
}

/// `mode` includes the type.
pub fn mknodat_label(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    dev: libc::dev_t,
) -> Result {
    mac_selinux_create_file_prepare_at(dir_fd, path, mode, None)?;
    let kind = SFlag::from_bits_truncate(mode & libc::S_IFMT);
    let r = mknodat(
        dir_fd,
        path,
        kind,
        Mode::from_bits_truncate(mode & !libc::S_IFMT),
        dev,
    );
    mac_selinux_create_file_clear();
    r?;
    mac_smack_fix_full(dir_fd, Some(path), None, LabelFixFlags::empty())
}

pub fn mknod_label(path: &str, mode: libc::mode_t, dev: libc::dev_t) -> Result {
    mknodat_label(AT_FDCWD, path, mode, dev)
}

pub fn btrfs_subvol_make_label(path: &str) -> Result {
    mac_selinux_create_file_prepare(path, libc::S_IFDIR, None)?;
    let r = btrfs_subvol_make(AT_FDCWD, path);
    mac_selinux_create_file_clear();
    r?;
    mac_smack_fix(path, LabelFixFlags::empty())
}

/// For files below another root directory, which are to get the labels of the policy in there. `None` if there is none, or if this
/// is the root of the system.
pub fn mac_label_context_new(root: Option<&str>) -> Result<Option<LabelContext>> {
    match root.filter(|_| !empty_or_root(root)) {
        Some(root) => mac_selinux_label_context_new(root),
        None => Ok(None),
    }
}

fn assert_one_module() {
    assert!(
        !(mac_selinux_use() && mac_smack_use()),
        "SELinux and Smack at once"
    );
}

pub fn mac_init() -> Result {
    assert_one_module();
    mac_selinux_init()?;
    mac_smack_init()
}

/// Loads the labels of SELinux, which takes long, only when the first one is needed.
pub fn mac_init_lazy() -> Result {
    assert_one_module();
    mac_selinux_init_lazy();
    mac_smack_init()
}
