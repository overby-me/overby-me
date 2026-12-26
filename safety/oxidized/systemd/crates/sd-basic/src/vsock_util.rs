use crate::errno::errno_of;
use crate::{Errno, Result};
use std::os::fd::AsRawFd;

/// `IOCTL_VM_SOCKETS_GET_LOCAL_CID`
const GET_LOCAL_CID: libc::c_ulong = 0x7b9;

fn query_local_cid() -> Result<u32> {
    let fd = std::fs::File::open("/dev/vsock")
        .map_err(|e| log_debug_errno!(errno_of(&e), "Failed to open /dev/vsock"))?;
    let mut cid = 0u32;
    // SAFETY: writes an unsigned int.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), GET_LOCAL_CID as _, &raw mut cid) })
        .map_err(|e| log_debug_errno!(e, "Failed to query local AF_VSOCK CID"))?;
    log_debug!("Local AF_VSOCK CID: {cid}");
    Ok(cid)
}

/// Whether `AF_VSOCK` is available at all, `vsock_get_local_cid(NULL)`.
pub fn vsock_check_available() -> Result {
    query_local_cid().map(drop)
}

/// The CID under which others reach this machine. `EADDRNOTAVAIL` for the special ones, as nobody can use these for
/// that. `accepts_any` tells whether this is a machine where `VMADDR_CID_ANY` works nevertheless.
pub fn vsock_get_local_cid_full(accepts_any: impl FnOnce() -> bool) -> Result<u32> {
    let cid = query_local_cid()?;
    if matches!(cid, libc::VMADDR_CID_LOCAL | libc::VMADDR_CID_HOST)
        || (cid == libc::VMADDR_CID_ANY && !accepts_any())
    {
        log_debug!("IOCTL_VM_SOCKETS_GET_LOCAL_CID returned special value ({cid}), ignoring.");
        return Err(Errno::EADDRNOTAVAIL);
    }
    Ok(cid)
}

/// The same without asking the hardware database about `VMADDR_CID_ANY`, which `sd_hwdb::vsock_util` does.
pub fn vsock_get_local_cid() -> Result<u32> {
    vsock_get_local_cid_full(|| false)
}
