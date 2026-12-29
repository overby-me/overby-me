//! `src/shared/binfmt-util.c`

use std::os::fd::AsFd;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;

use crate::errno::{errno_is_fs_write_refused, errno_is_privilege};
use crate::fileio::{WriteStringFileFlags, write_string_file};
use crate::filesystems::BINFMTFS_MAGIC;
use crate::fs_util::access_fd;
use crate::stat_util::fd_is_fs_type;
use crate::{Errno, Result};

pub fn binfmt_mounted_and_writable() -> Result<bool> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
    let fd = match open("/proc/sys/fs/binfmt_misc", flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(false),
        // The kernel says ELOOP if this would be an automount, but /proc is a read-only bind mount.
        Err(e) if e == Errno::ELOOP || errno_is_privilege(e) => {
            log_debug_errno!(e, "Failed to open /proc/sys/fs/binfmt_misc, ignoring");
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    if !fd_is_fs_type(fd.as_fd(), BINFMTFS_MAGIC)? {
        return Ok(false);
    }
    match access_fd(fd.as_fd(), libc::W_OK) {
        Ok(()) => Ok(true),
        Err(e) if errno_is_fs_write_refused(e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Forgets all formats, so that none of them pins a file on a file system that is to be unmounted.
///
/// It might still be an automount, which this does not trigger.
pub fn disable_binfmt() -> Result {
    match binfmt_mounted_and_writable() {
        Ok(true) => {}
        Ok(false) => {
            log_debug!("binfmt_misc is not mounted in read-write mode, not detaching entries.");
            return Ok(());
        }
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Failed to determine whether binfmt_misc is mounted"
            ));
        }
    }
    write_string_file(
        "/proc/sys/fs/binfmt_misc/status",
        "-1",
        WriteStringFileFlags::DISABLE_BUFFER,
    )
    .map_err(|e| log_warning_errno!(e, "Failed to unregister binfmt_misc entries"))?;
    log_debug!("Unregistered all remaining binfmt_misc entries.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/test/test-binfmt-util.c`: whatever there is, looking at it is no error.
    #[test]
    fn mounted_and_writable() {
        assert!(binfmt_mounted_and_writable().is_ok());
    }
}
