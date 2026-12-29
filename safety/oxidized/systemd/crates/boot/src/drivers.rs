//! `src/boot/drivers.c`: drivers for file systems and the like, from \EFI\systemd\drivers.

use core::ptr;

use crate::config::EFI_MACHINE_TYPE_NAME;
use crate::device_path_util::make_file_device_path;
use crate::efi::*;
use crate::efi_string::{CStr16, endswith_no_case};
use crate::firmware::{load_image, locate_all_handles, start_image};
use crate::proto::file_io::{File, FileInfo};
use crate::proto::loaded_image::LoadedImage;
use crate::runtime::BS;
use crate::util::{open_directory, readdir};

fn load_one_driver(parent_image: EFI_HANDLE, loaded_image: LoadedImage, fname: &CStr16) -> Result {
    let spath = concat16!("\\EFI\\systemd\\drivers\\", fname);
    let path = make_file_device_path(loaded_image.DeviceHandle, &spath)
        .map_err(|err| log_error_status!(err, "Error making file device path"))?;
    let image = load_image(false, parent_image, &path, None)
        .map_err(|err| log_error_status!(err, "Failed to load image {fname}"))?;
    let loaded = LoadedImage::of(image.handle())
        .map_err(|err| log_error_status!(err, "Failed to find protocol in driver image {fname}"))?;
    if ![EfiBootServicesCode, EfiRuntimeServicesCode].contains(&loaded.ImageCodeType) {
        return Err(log_error_synthetic!(
            EFI_INVALID_PARAMETER,
            "Image {fname} is not a driver, refusing."
        ));
    }

    start_image(image.handle()).ok().inspect_err(|err| {
        // A driver that has only something to initialize ends like this, so that it is unloaded.
        if *err != EFI_ABORTED {
            log_error_status!(*err, "Failed to start image {fname}");
        }
    })?;
    image.leak();
    Ok(())
}

/// Lets all drivers look for their devices again.
pub fn reconnect_all_drivers() -> Result {
    let handles = match locate_all_handles() {
        Err(EFI_NOT_FOUND) => return Ok(()),
        r => r.map_err(|err| log_error_status!(err, "Failed to get list of handles"))?,
    };
    for handle in handles {
        // Some handles are bogus or become so by this, and some must not be connected. There is nothing to do about it.
        // SAFETY: the firmware checks the handle.
        unsafe { (BS().ConnectController)(handle, ptr::null(), ptr::null(), true.into()) };
    }
    Ok(())
}

pub fn load_drivers(
    parent_image: EFI_HANDLE,
    loaded_image: LoadedImage,
    root_dir: &File,
) -> Result {
    let drivers_dir = match open_directory(root_dir, u!("\\EFI\\systemd\\drivers")) {
        Err(EFI_NOT_FOUND) => return Ok(()),
        r => r.map_err(|err| log_error_status!(err, "Failed to open \\EFI\\systemd\\drivers"))?,
    };

    let mut any = false;
    let mut dirent = FileInfo::new();
    while readdir(&drivers_dir, &mut dirent)
        .map_err(|err| log_error_status!(err, "Failed to read extra directory of loaded image"))?
    {
        let name = dirent.FileName();
        if name.first() != Some(&b'.'.into())
            && !dirent.is_directory()
            && endswith_no_case(name, u!(EFI_MACHINE_TYPE_NAME, ".efi")).is_some()
        {
            any |= load_one_driver(parent_image, loaded_image, name).is_ok();
        }
    }
    if any {
        // It logs itself.
        let _ = reconnect_all_drivers();
    }
    Ok(())
}
