//! The part of `src/shared/creds-util.c` that looks for the partition that credentials are booted from.

use sd_basic::path_util::path_join;
use sd_basic::{Errno, Result, log_debug, log_error_errno};

use crate::find_esp::{find_esp_and_warn, find_xbootldr_and_warn};

/// Where to put credentials that the stub passes to every kernel: `/loader/credentials/` of the XBOOTLDR partition or
/// the ESP. `None` if there is neither.
pub fn get_global_boot_credentials_path() -> Result<Option<String>> {
    let partition = match find_xbootldr_and_warn(None, None, Some(false)) {
        Err(Errno::ENOKEY) => match find_esp_and_warn(None, None, Some(false)) {
            Err(Errno::ENOKEY) => return Ok(None),
            r => r.map_err(|e| log_error_errno!(e, "Failed to find ESP partition"))?,
        },
        r => r.map_err(|e| log_error_errno!(e, "Failed to find XBOOTLDR partition"))?,
    };
    let path = path_join(&[&partition.path, "loader/credentials"]);
    log_debug!("Determined global boot credentials path as: {path}");
    Ok(Some(path))
}
