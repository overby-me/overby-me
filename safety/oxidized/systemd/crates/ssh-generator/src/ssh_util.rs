//! `src/ssh-generator/ssh-util.c`

use std::os::fd::OwnedFd;

use sd_basic::errno::{errno_is_device_absent, errno_is_not_supported};
use sd_basic::socket_util::socket;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_hwdb::vsock_util::vsock_get_local_cid;

/// `None` if the kernel does not know `AF_VSOCK`.
pub fn vsock_open_or_warn() -> Result<Option<OwnedFd>> {
    match socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) {
        Ok(fd) => Ok(Some(fd)),
        Err(e) if errno_is_not_supported(e) => {
            log_debug_errno!(e, "AF_VSOCK is not available, ignoring");
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Unable to test if AF_VSOCK is available"
        )),
    }
}

/// `None` if there is no address under which others can reach us.
pub fn vsock_get_local_cid_or_warn() -> Result<Option<u32>> {
    match vsock_get_local_cid() {
        Ok(cid) => Ok(Some(cid)),
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(
                e,
                "/dev/vsock is not available (even though AF_VSOCK is), ignoring"
            );
            Ok(None)
        }
        Err(Errno::EADDRNOTAVAIL) => Ok(None),
        Err(e) => Err(log_error_errno!(e, "Failed to query host's AF_VSOCK CID")),
    }
}
