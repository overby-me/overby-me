//! `src/shared/lsm-util.c`

use crate::fileio::read_one_line_file;
use crate::mountpoint_util::path_is_mount_point;
use crate::{Errno, Result};

/// Whether the kernel uses the security module. `ENOPKG` if securityfs is not mounted, which would
/// tell.
pub fn lsm_supported(name: &str) -> Result<bool> {
    match read_one_line_file("/sys/kernel/security/lsm") {
        Ok(lsm_list) => Ok(lsm_list.split(',').any(|word| word == name)),
        Err(Errno::ENOENT) => match path_is_mount_point("/sys/kernel/security") {
            Ok(true) | Err(Errno::ENOENT) => Ok(false),
            Ok(false) => {
                log_debug!("/sys/kernel/security is not mounted, can't determine LSM status.");
                Err(Errno::ENOPKG)
            }
            Err(e) => Err(log_debug_errno!(
                e,
                "Failed to check if /sys/kernel/security is a mount point"
            )),
        },
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to read /sys/kernel/security/lsm"
        )),
    }
}
