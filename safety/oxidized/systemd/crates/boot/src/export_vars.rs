//! `src/boot/export-vars.c`: the variables that systemd-boot and the stub have in common.

use crate::device_path_util::device_path_to_str;
use crate::efi_efivars::{LOADER_GUID, efivar_exists, efivar_set_str16};
use crate::efi_string::{CStr16, CString16};
use crate::firmware::{firmware_vendor, version_parts};
use crate::hii::hii_query_keyboard_layout_language;
use crate::measure::tpm_get_active_pcr_banks;
use crate::part_discovery::disk_get_part_uuid;
use crate::proto::loaded_image::LoadedImage;
use crate::runtime::ST;
use crate::url_discovery::disk_get_url;

/// Sets what is not there yet, since the program that was started first knows best.
fn export(name: &CStr16, value: impl FnOnce() -> Option<CString16>) {
    if !efivar_exists(&LOADER_GUID, name)
        && let Some(value) = value()
    {
        let _ = efivar_set_str16(&LOADER_GUID, name, &value, 0);
    }
}

pub fn export_common_variables(loaded_image: LoadedImage) {
    let device = loaded_image.DeviceHandle;
    if !device.is_null() {
        export(u!("LoaderDevicePartUUID"), || disk_get_part_uuid(device));
        export(u!("LoaderDeviceURL"), || disk_get_url(device));
    }

    // Without a boot loader the image was started by the firmware, and is the boot loader itself. Some boot loaders neither set this nor
    // tell where the image is from.
    if let Some(path) = loaded_image.file_path() {
        export(u!("LoaderImageIdentifier"), || {
            device_path_to_str(&path).ok()
        });
    }
    export(u!("LoaderFirmwareInfo"), || {
        let (major, minor) = version_parts(ST().FirmwareRevision);
        Some(concat16!(
            firmware_vendor(),
            format_args!(" {major}.{minor:02}")
        ))
    });
    export(u!("LoaderFirmwareType"), || {
        let (major, minor) = version_parts(ST().Hdr.Revision);
        Some(xasprintf!("UEFI {major}.{minor:02}"))
    });
    export(u!("LoaderTpm2ActivePcrBanks"), || {
        Some(xasprintf!("{:#010x}", tpm_get_active_pcr_banks()))
    });
    // Such as "de-DE", so that the system can use the same for its console.
    export(
        u!("LoaderKeyboardLayout"),
        hii_query_keyboard_layout_language,
    );
}
