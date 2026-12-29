//! `src/boot/measure-smbios.c`

use crate::efi_efivars::{LOADER_GUID, efivar_exists, efivar_set_uint64_str16};
use crate::efi_string::CStr16;
use crate::measure::{runtime_measurement_available, tpm_log_tagged_event};
use crate::smbios::{Structure, TYPE1_WAKE_UP_TYPE_OFFSET, smbios_foreach};
use crate::tpm2_pcr::*;

/// Whether something was measured, or None if that failed.
fn measure_smbios_raw(data: &[u8], event_id: u32, description: &CStr16) -> Option<bool> {
    tpm_log_tagged_event(TPM2_PCR_PLATFORM_CONFIG, data, event_id, description)
        .map_err(|err| log_error_status!(err, "Unable to measure SMBIOS structure ({description})"))
        .ok()
}

fn measure_smbios_type1(structure: Structure<'_>) -> Option<bool> {
    // How the machine was turned on is different from time to time, so that is zero. Old structures do not have it.
    let mut copy = structure.bytes().to_vec();
    if structure.length() > TYPE1_WAKE_UP_TYPE_OFFSET {
        copy[TYPE1_WAKE_UP_TYPE_OFFSET] = 0;
    }
    measure_smbios_raw(&copy, SMBIOS_TYPE1_EVENT_TAG_ID, u!("smbios:type1"))
}

/// Measures what SMBIOS says about the system, the baseboard and OEM strings into PCR 1, and tells the system so.
pub fn measure_smbios() {
    let name = u!("LoaderPcrSMBIOS");
    // Only once, if both systemd-boot and the stub run.
    if !runtime_measurement_available() || efivar_exists(&LOADER_GUID, name) {
        return;
    }

    let (mut measured, mut failed) = (false, false);
    smbios_foreach(|structure| {
        let raw = |id, description| measure_smbios_raw(structure.bytes(), id, description);
        let r = match structure.kind() {
            1 => measure_smbios_type1(structure),
            2 => raw(SMBIOS_TYPE2_EVENT_TAG_ID, u!("smbios:type2")),
            11 => raw(SMBIOS_TYPE11_EVENT_TAG_ID, u!("smbios:type11")),
            _ => Some(false),
        };
        measured |= r == Some(true);
        failed |= r.is_none();
        true
    });

    if measured && !failed {
        let _ = efivar_set_uint64_str16(&LOADER_GUID, name, TPM2_PCR_PLATFORM_CONFIG.into(), 0);
    }
}
