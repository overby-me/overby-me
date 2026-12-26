//! `src/shared/quota-util.c`

use std::ffi::CString;
use std::os::fd::{AsRawFd, BorrowedFd};

use crate::blockdev_util::get_block_device_fd;
use crate::chattr_util::{set_proj_id, set_proj_id_recursive};
use crate::devnum_util::device_path_make_major_minor;
use crate::errno::{Errno, Result, errno_is_not_supported, errno_is_privilege};

/// `QIF_DQBLKSIZE`: the unit of the block limits in [`libc::dqblk`].
pub const QIF_DQBLKSIZE: u64 = 1024;
/// `PRJQUOTA`
pub const PRJQUOTA: i32 = 2;

/// `QCMD_FIXED()`
pub const fn qcmd(cmd: i32, kind: i32) -> i32 {
    cmd << 8 | (kind & 0xff)
}

/// quotactl_fd(), or quotactl() for the block device of the file system on kernels before 5.14.
pub fn quotactl_fd_with_fallback(
    fd: BorrowedFd<'_>,
    cmd: i32,
    id: u32,
    addr: &mut libc::dqblk,
) -> Result {
    let addr: *mut libc::dqblk = addr;
    // SAFETY: `addr` points to a dqblk, which is what the commands on the quota of an ID take.
    let r = Errno::result(unsafe {
        libc::syscall(libc::SYS_quotactl_fd, fd.as_raw_fd(), cmd, id, addr)
    });
    match r {
        Err(e) if errno_is_not_supported(e) => {}
        r => return r.map(drop),
    }

    let devnum = get_block_device_fd(fd)?.ok_or(Errno::ENODEV)?;
    let node = CString::new(device_path_make_major_minor(libc::S_IFBLK, devnum)?)
        .map_err(|_e| Errno::EINVAL)?;
    // SAFETY: as above, and the path ends with NUL.
    Errno::result(unsafe { libc::syscall(libc::SYS_quotactl, cmd, node.as_ptr(), id, addr) })
        .map(drop)
}

fn dqblk_new() -> libc::dqblk {
    // SAFETY: all fields are numbers.
    unsafe { std::mem::zeroed() }
}

/// `None` if there are no project quotas, or we may not see them.
pub fn quota_query_proj_id(fd: BorrowedFd<'_>, proj_id: u32) -> Result<Option<libc::dqblk>> {
    let mut req = dqblk_new();
    match quotactl_fd_with_fallback(fd, qcmd(libc::Q_GETQUOTA, PRJQUOTA), proj_id, &mut req) {
        Ok(()) => Ok(Some(req)),
        Err(e) if e == Errno::ESRCH || errno_is_not_supported(e) || errno_is_privilege(e) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Whether anything is accounted or limited, in the answer to `Q_GETQUOTA`.
pub fn quota_dqblk_is_populated(req: &libc::dqblk) -> bool {
    const ALL: u32 = libc::QIF_BLIMITS
        | libc::QIF_SPACE
        | libc::QIF_ILIMITS
        | libc::QIF_INODES
        | libc::QIF_BTIME
        | libc::QIF_ITIME;
    req.dqb_valid & ALL == ALL
        && [
            req.dqb_bhardlimit,
            req.dqb_bsoftlimit,
            req.dqb_ihardlimit,
            req.dqb_isoftlimit,
            req.dqb_curspace,
            req.dqb_curinodes,
            req.dqb_btime,
            req.dqb_itime,
        ]
        .iter()
        .any(|v| *v > 0)
}

/// With `verify_exclusive` returns false, and changes only the top directory, if something else
/// has the project ID already.
pub fn quota_proj_id_set_recursive(
    fd: BorrowedFd<'_>,
    proj_id: u32,
    verify_exclusive: bool,
) -> Result<bool> {
    if verify_exclusive {
        // Only the top directory for now, so that exactly one inode is to be expected.
        set_proj_id(fd, proj_id)?;
        let mut req = dqblk_new();
        quotactl_fd_with_fallback(fd, qcmd(libc::Q_GETQUOTA, PRJQUOTA), proj_id, &mut req)?;
        match req.dqb_curinodes {
            0 => return Err(Errno::ENOTRECOVERABLE),
            1 => {}
            _ => return Ok(false),
        }
    }
    set_proj_id_recursive(fd, proj_id)?;
    Ok(true)
}
