//! `src/home/homework-quota.c`

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::btrfs_util::{btrfs_is_subvol_fd, btrfs_qgroup_set_limit_fd, btrfs_quota_enable_fd};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::filesystems::{BTRFS_SUPER_MAGIC, EXT4_SUPER_MAGIC, XFS_SUPER_MAGIC};
use sd_basic::log::LOG_ERR;
use sd_basic::quota_util::{QIF_DQBLKSIZE, qcmd, quotactl_fd_with_fallback};
use sd_basic::stat_util::{is_fs_type, xstatfsat};
use sd_basic::{Errno, Result, log_error_errno, log_full_errno_field, log_info};
use sd_shared::log_error_synthetic;
use sd_userdb::UserRecord;

const QIF_BLIMITS: u32 = 1;

fn open_path(path: &str) -> Result<OwnedFd> {
    open(path, OFlag::O_CLOEXEC | OFlag::O_RDONLY, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))
}

/// What the caller has open, or `path` if that is nothing.
fn borrow<'a>(
    fd: Option<BorrowedFd<'a>>,
    path: &str,
    opened: &'a mut Option<OwnedFd>,
) -> Result<BorrowedFd<'a>> {
    match fd {
        Some(fd) => Ok(fd),
        None => {
            let fd: &OwnedFd = opened.insert(open_path(path)?);
            Ok(fd.as_fd())
        }
    }
}

pub fn home_update_quota_btrfs(h: &UserRecord, fd: Option<BorrowedFd<'_>>, path: &str) -> Result {
    let mut opened = None;
    let fd = borrow(fd, path, &mut opened)?;
    if h.disk_size == u64::MAX {
        return Ok(());
    }

    btrfs_quota_enable_fd(fd, true).map_err(|e| match e {
        Errno::ENOTTY => {
            log_full_errno_field!(LOG_ERR, e, "No btrfs quota support on subvolume {path}.")
        }
        _ => log_full_errno_field!(
            LOG_ERR,
            e,
            "Failed to enable btrfs quota support on {path}."
        ),
    })?;
    btrfs_qgroup_set_limit_fd(fd, 0, h.disk_size)
        .map_err(|e| log_error_errno!(e, "Failed to set disk quota on subvolume {path}"))?;
    log_info!("Set btrfs quota.");
    Ok(())
}

pub fn home_update_quota_classic(h: &UserRecord, fd: Option<BorrowedFd<'_>>, path: &str) -> Result {
    let mut opened = None;
    let fd = borrow(fd, path, &mut opened)?;
    if h.disk_size == u64::MAX {
        return Ok(());
    }

    // SAFETY: a structure of integers.
    let zeroed = || unsafe { std::mem::zeroed::<libc::dqblk>() };
    let mut req = zeroed();
    let blocks = h.disk_size / QIF_DQBLKSIZE;
    match quotactl_fd_with_fallback(fd, qcmd(libc::Q_GETQUOTA, libc::USRQUOTA), h.uid, &mut req) {
        Err(Errno::ESRCH) => req = zeroed(),
        Err(e) if errno_is_not_supported(e) => {
            return Err(log_full_errno_field!(
                LOG_ERR,
                e,
                "No UID quota support on {path}."
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to query disk quota for UID {}",
                h.uid
            ));
        }
        Ok(()) if req.dqb_valid & QIF_BLIMITS != 0 && blocks == req.dqb_bhardlimit => {
            log_info!("Configured quota already matches the intended setting, not updating quota.");
            return Ok(());
        }
        Ok(()) => {}
    }

    req.dqb_valid = QIF_BLIMITS;
    req.dqb_bsoftlimit = blocks;
    req.dqb_bhardlimit = blocks;
    quotactl_fd_with_fallback(fd, qcmd(libc::Q_SETQUOTA, libc::USRQUOTA), h.uid, &mut req)
        .map_err(|e| {
            if e == Errno::ESRCH {
                log_error_synthetic!(Errno::ENOTTY, "UID quota not available on {path}.")
            } else {
                log_error_errno!(e, "Failed to set disk quota for UID {}", h.uid)
            }
        })?;
    log_info!("Updated per-UID quota.");
    Ok(())
}

pub fn home_update_quota_auto(
    h: &UserRecord,
    fd: Option<BorrowedFd<'_>>,
    path: Option<&str>,
) -> Result {
    if h.disk_size == u64::MAX {
        return Ok(());
    }
    let Some(path) = path.or(h.image_path()) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Home record lacks image path."
        ));
    };
    let mut opened = None;
    let fd = borrow(fd, path, &mut opened)?;

    let sfs =
        xstatfsat(fd, "").map_err(|e| log_error_errno!(e, "Failed to statfs() file system"))?;
    if is_fs_type(&sfs, XFS_SUPER_MAGIC) || is_fs_type(&sfs, EXT4_SUPER_MAGIC) {
        return home_update_quota_classic(h, Some(fd), path);
    }
    if is_fs_type(&sfs, BTRFS_SUPER_MAGIC) {
        let subvol = btrfs_is_subvol_fd(fd)
            .map_err(|e| log_error_errno!(e, "Failed to test if {path} is a subvolume"))?;
        if !subvol {
            return Err(log_error_synthetic!(
                Errno::ENOTTY,
                "Directory {path} is not a subvolume, cannot apply quota."
            ));
        }
        return home_update_quota_btrfs(h, Some(fd), path);
    }
    Err(log_error_synthetic!(
        Errno::ENOTTY,
        "Type of directory {path} not known, cannot apply quota."
    ))
}
