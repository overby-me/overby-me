//! `src/boot/sysfail.c`

use crate::efi::*;
use crate::efi_string::CStr16;
use crate::util::find_configuration_table;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysFailType {
    NoFailure,
    FirmwareUpdate,
}

/// Whether the last update of the system firmware did not work.
fn firmware_update_has_failed() -> bool {
    let table = find_configuration_table(&EFI_SYSTEM_RESOURCE_TABLE_GUID)
        .cast::<EFI_SYSTEM_RESOURCE_TABLE>();
    if table.is_null() {
        return false;
    }
    // SAFETY: a table with this GUID has this header.
    let count = unsafe { table.read_unaligned() }.FwResourceCount;
    // SAFETY: the entries follow it.
    let entries = unsafe { table.add(1) }.cast::<EFI_SYSTEM_RESOURCE_ENTRY>();
    (0..count as usize)
        // SAFETY: there are as many.
        .map(|i| unsafe { entries.add(i) })
        // SAFETY: as above.
        .map(|entry| unsafe { entry.read_unaligned() })
        .find(|e| e.FwType == ESRT_FW_TYPE_SYSTEMFIRMWARE)
        .is_some_and(|e| e.LastAttemptStatus != LAST_ATTEMPT_STATUS_SUCCESS)
}

pub fn sysfail_check() -> SysFailType {
    if firmware_update_has_failed() {
        SysFailType::FirmwareUpdate
    } else {
        SysFailType::NoFailure
    }
}

pub fn sysfail_get_error_str(fail_type: SysFailType) -> Option<&'static CStr16> {
    match fail_type {
        SysFailType::NoFailure => None,
        // Upstream's spelling, which the system reads in a variable.
        SysFailType::FirmwareUpdate => Some(u!("firmware-updare-failure")),
    }
}
