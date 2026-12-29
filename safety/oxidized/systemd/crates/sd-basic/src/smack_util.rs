//! Labels of the Smack security module.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fstat};

use crate::errno::errno_is_not_supported;
use crate::fd_util::{AT_FDCWD, fd_get_path};
use crate::fileio::{WriteStringFileFlags, write_string_file};
use crate::label_util::{LabelFixFlags, LabelOps, label_ops_set};
use crate::path_util::{path_is_absolute, path_startswith};
use crate::process_util::procfs_file;
use crate::xattr_util::{getxattr_at_string, xremovexattr, xsetxattr};
use crate::{Errno, Result};

const SMACK_FLOOR_LABEL: &str = "_";
const SMACK_STAR_LABEL: &str = "*";

string_table! {
    pub enum SmackAttr {
        Access = "security.SMACK64",
        Exec = "security.SMACK64EXEC",
        Mmap = "security.SMACK64MMAP",
        Transmute = "security.SMACK64TRANSMUTE",
        Ipin = "security.SMACK64IPIN",
        Ipout = "security.SMACK64IPOUT",
    }
}

pub fn mac_smack_use() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::fs::exists("/sys/fs/smackfs/").unwrap_or(false))
}

/// An empty path refers to the descriptor itself.
pub fn mac_smack_read_at(fd: BorrowedFd, path: &str, attr: SmackAttr) -> Result<Option<String>> {
    if !mac_smack_use() {
        return Ok(None);
    }
    getxattr_at_string(fd, path, attr.as_str(), 0).map(Some)
}

pub fn mac_smack_read(path: &str, attr: SmackAttr) -> Result<Option<String>> {
    mac_smack_read_at(AT_FDCWD, path, attr)
}

pub fn mac_smack_read_fd(fd: BorrowedFd, attr: SmackAttr) -> Result<Option<String>> {
    mac_smack_read_at(fd, "", attr)
}

/// Without a label the attribute is removed.
pub fn mac_smack_apply_at(
    fd: BorrowedFd,
    path: &str,
    attr: SmackAttr,
    label: Option<&str>,
) -> Result {
    if !mac_smack_use() {
        return Ok(());
    }
    match label {
        None => xremovexattr(fd, path, 0, attr.as_str()),
        Some(label) => xsetxattr(fd, path, 0, attr.as_str(), label),
    }
}

pub fn mac_smack_apply(path: &str, attr: SmackAttr, label: Option<&str>) -> Result {
    mac_smack_apply_at(AT_FDCWD, path, attr, label)
}

pub fn mac_smack_apply_fd(fd: BorrowedFd, attr: SmackAttr, label: Option<&str>) -> Result {
    mac_smack_apply_at(fd, "", attr, label)
}

/// 0 is the calling process.
pub fn mac_smack_apply_pid(pid: libc::pid_t, label: &str) -> Result {
    if !mac_smack_use() {
        return Ok(());
    }
    write_string_file(
        &procfs_file(pid, "attr/current"),
        label,
        WriteStringFileFlags::DISABLE_BUFFER,
    )
}

fn smack_fix_fd(fd: BorrowedFd, label_path: &str, flags: LabelFixFlags) -> Result {
    if path_startswith(label_path, "/dev").is_none() {
        return Ok(());
    }
    let label = match fstat(fd)?.st_mode & libc::S_IFMT {
        libc::S_IFDIR | libc::S_IFCHR => SMACK_STAR_LABEL,
        libc::S_IFLNK => SMACK_FLOOR_LABEL,
        _ => return Ok(()),
    };
    match xsetxattr(
        fd,
        "",
        libc::AT_EMPTY_PATH,
        SmackAttr::Access.as_str(),
        label,
    ) {
        Err(e) if errno_is_not_supported(e) => Ok(()),
        Err(Errno::EROFS) if flags.contains(LabelFixFlags::IGNORE_EROFS) => Ok(()),
        Err(e) => Err(log_debug_errno!(
            e,
            "Unable to fix SMACK label of '{label_path}'"
        )),
        Ok(()) => Ok(()),
    }
}

/// See [`crate::label_util::label_fix_full`].
pub fn mac_smack_fix_full(
    atfd: BorrowedFd,
    inode_path: Option<&str>,
    label_path: Option<&str>,
    flags: LabelFixFlags,
) -> Result {
    if !mac_smack_use() {
        return Ok(());
    }

    let opened: OwnedFd;
    let inode_fd = match inode_path {
        None => atfd,
        Some(path) => {
            match openat(
                atfd,
                path,
                OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_PATH,
                Mode::empty(),
            ) {
                Err(Errno::ENOENT) if flags.contains(LabelFixFlags::IGNORE_ENOENT) => return Ok(()),
                r => opened = r?,
            }
            opened.as_fd()
        }
    };
    match label_path.or(inode_path.filter(|p| path_is_absolute(p))) {
        Some(label_path) => smack_fix_fd(inode_fd, label_path, flags),
        None => smack_fix_fd(inode_fd, &fd_get_path(inode_fd)?, flags),
    }
}

pub fn mac_smack_fix(path: &str, flags: LabelFixFlags) -> Result {
    mac_smack_fix_full(AT_FDCWD, Some(path), Some(path), flags)
}

pub fn mac_smack_init() -> Result {
    if !mac_smack_use() {
        return Ok(());
    }
    label_ops_set(LabelOps {
        pre: None,
        post: Some(|dir_fd, path, created, _| {
            if !created {
                return Ok(());
            }
            mac_smack_fix_full(
                dir_fd,
                Some(path).filter(|p| !p.is_empty()),
                None,
                LabelFixFlags::empty(),
            )
        }),
    })
}
