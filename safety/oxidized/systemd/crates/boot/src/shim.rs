//! `src/boot/shim.c`: shim, which is signed by Microsoft and trusts what the owner of the machine does.

use core::ffi::c_void;

use crate::device_path_util::DevicePath;
use crate::efi::*;
use crate::efi_efivars::efivar_set_raw;
use crate::firmware::{Image, Protocol, load_image, locate_protocol};
use crate::secure_boot::{install_security_override, uninstall_security_override};
use crate::util::load_file_from_simple_filesystem;

/// These are functions for the ABI of Linux. More follow.
#[repr(C)]
struct ShimLock {
    #[cfg(target_arch = "x86_64")]
    shim_verify: unsafe extern "sysv64" fn(buffer: *const c_void, size: u32) -> EFI_STATUS,
    #[cfg(not(target_arch = "x86_64"))]
    shim_verify: unsafe extern "C" fn(buffer: *const c_void, size: u32) -> EFI_STATUS,
}

// SAFETY: from shim.h.
unsafe impl Protocol for ShimLock {
    const GUID: EFI_GUID = SHIM_LOCK_GUID;
}

/// `SHIM_IMAGE_LOADER`, of which only the existence matters.
struct ShimImageLoader;

// SAFETY: nothing of it is used.
unsafe impl Protocol for ShimImageLoader {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x1f492041,
        0xfadb,
        0x4e59,
        [0x9e, 0x57, 0x7c, 0xaf, 0xe7, 0x3a, 0x55, 0xab],
    );
}

pub fn shim_loaded() -> bool {
    locate_protocol::<ShimLock>().is_ok()
}

/// Whether shim is version 16 or newer. Then `LoadImage()` is its own, and nothing special is to be done.
pub fn shim_loader_available() -> bool {
    locate_protocol::<ShimImageLoader>().is_ok()
}

unsafe fn shim_validate(
    _ctx: *const c_void,
    device_path: *const c_void,
    file_buffer: Option<&[u8]>,
) -> bool {
    let owned;
    let file = match file_buffer {
        Some(file) => file,
        None => {
            // SAFETY: the firmware has passed it.
            let path = unsafe { DevicePath::from_ptr(device_path) };
            match path.map(load_file_from_simple_filesystem) {
                Some(Ok(file)) => {
                    owned = file;
                    &owned
                }
                _ => return false,
            }
        }
    };
    let Ok(shim_lock) = locate_protocol::<ShimLock>() else {
        return false;
    };
    let Ok(size) = u32::try_from(file.len()) else {
        return false;
    };
    // SAFETY: there are as many bytes.
    unsafe { (shim_lock.shim_verify)(file.as_ptr().cast(), size) == EFI_SUCCESS }
}

/// `LoadImage()` that asks shim whether to trust the image, if there is one and the firmware does not.
pub fn shim_load_image(
    parent: EFI_HANDLE,
    device_path: &DevicePath,
    boot_policy: bool,
) -> Result<Image> {
    let have_shim = shim_loaded() && !shim_loader_available();
    if have_shim {
        // SAFETY: the function takes no context.
        unsafe { install_security_override(shim_validate, core::ptr::null()) };
    }
    // Some firmware of AMI has trouble with files on optical drives, unless one reads them oneself. If that does not work it may try.
    let source = load_file_from_simple_filesystem(device_path).ok();
    let image = load_image(boot_policy, parent, device_path, source.as_deref());
    if have_shim {
        uninstall_security_override();
    }
    image
}

/// Asks shim (15.8 or newer) to stay after we have started an image, so that the stub can use it for addons.
pub fn shim_retain_protocol() {
    if !shim_loader_available() && shim_loaded() {
        let _ = efivar_set_raw(&SHIM_LOCK_GUID, u!("ShimRetainProtocol"), &[1], 0);
    }
}
