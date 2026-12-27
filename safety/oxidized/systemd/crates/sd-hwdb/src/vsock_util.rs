//! `src/shared/vsock-util.c`, the part of it that needs the hardware database.

use std::sync::OnceLock;

use sd_basic::fileio::read_full_virtual_file;
use sd_basic::parse_util::parse_boolean;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use crate::Hwdb;

fn smbios_get_accepts_any() -> Result<bool> {
    let modalias = match read_full_virtual_file("/sys/devices/virtual/dmi/id/modalias") {
        Ok(modalias) => modalias,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => return Err(log_debug_errno!(e, "Failed to read DMI modalias")),
    };
    let modalias = modalias.split(|c| *c == b'\n').next().unwrap_or_default();

    let mut hwdb = Hwdb::new().map_err(|e| log_debug_errno!(e, "Failed to open hwdb"))?;
    let value = match hwdb.get(modalias, "VSOCK_ACCEPT_VMADDR_CID_ANY") {
        Ok(value) => String::from_utf8_lossy(value),
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(e, "Failed to get VSOCK_ACCEPT_VMADDR_CID_ANY, ignoring");
            }
            return Ok(false);
        }
    };
    log_debug!("VSOCK_ACCEPT_VMADDR_CID_ANY: {value}");
    Ok(parse_boolean(&value).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to parse VSOCK_ACCEPT_VMADDR_CID_ANY, ignoring");
        false
    }))
}

/// The CID under which others reach this machine, `EADDRNOTAVAIL` if it only has one that nobody can use for that.
pub fn vsock_get_local_cid() -> Result<u32> {
    static ACCEPTS_ANY: OnceLock<bool> = OnceLock::new();
    sd_basic::vsock_util::vsock_get_local_cid_full(|| {
        if let Some(b) = ACCEPTS_ANY.get() {
            return *b;
        }
        smbios_get_accepts_any().is_ok_and(|b| *ACCEPTS_ANY.get_or_init(|| b))
    })
}
