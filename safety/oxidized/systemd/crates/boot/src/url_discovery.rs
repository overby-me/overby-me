//! `src/boot/url-discovery.c`

use crate::efi::EFI_HANDLE;
use crate::efi_string::{CString16, xstr8_to_16};
use crate::firmware::handle_device_path;
use crate::proto::device_path::{MESSAGING_DEVICE_PATH, MSG_URI_DP};

/// Where a device was downloaded from.
pub fn disk_get_url(handle: EFI_HANDLE) -> Option<CString16> {
    if handle.is_null() {
        return None;
    }
    let dp = handle_device_path(handle).ok()?;
    let uri = dp
        .nodes()
        .find(|n| n.is(MESSAGING_DEVICE_PATH, MSG_URI_DP))?
        .data();
    (!uri.is_empty()).then(|| xstr8_to_16(uri))
}
