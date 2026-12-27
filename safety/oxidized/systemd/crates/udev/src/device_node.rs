//! How the programs that identify a device open its node.

use std::os::fd::OwnedFd;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::errno::errno_is_device_absent_or_empty;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::{Result, log_full_errno};

/// None if the device is gone, which is no error.
pub fn open_device_node(path: &str, flags: OFlag) -> Result<Option<OwnedFd>> {
    let e = match open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | flags,
        Mode::empty(),
    ) {
        Ok(fd) => return Ok(Some(fd)),
        Err(e) => e,
    };
    let ignore = errno_is_device_absent_or_empty(e);
    log_full_errno!(
        if ignore { LOG_DEBUG } else { LOG_WARNING },
        e,
        "Failed to open device node '{path}'{}",
        if ignore { ", ignoring" } else { "" }
    );
    if ignore { Ok(None) } else { Err(e) }
}
