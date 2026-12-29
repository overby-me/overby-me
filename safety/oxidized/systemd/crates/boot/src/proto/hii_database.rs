use core::ffi::c_void;

use crate::efi::*;
use crate::firmware::Protocol;

#[repr(C)]
pub struct EFI_HII_DATABASE_PROTOCOL {
    pub NewPackageList: Unused,
    pub RemovePackageList: Unused,
    pub UpdatePackageList: Unused,
    pub ListPackageLists: Unused,
    pub ExportPackageLists: Unused,
    pub RegisterPackageNotify: Unused,
    pub UnregisterPackageNotify: Unused,
    pub FindKeyboardLayouts: Unused,
    pub GetKeyboardLayout: unsafe extern "efiapi" fn(
        this: *mut Self,
        key_guid: *const EFI_GUID,
        keyboard_layout_length: *mut u16,
        keyboard_layout: *mut c_void,
    ) -> EFI_STATUS,
    pub SetKeyboardLayout: Unused,
    pub GetPackageListHandle: Unused,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_HII_DATABASE_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xef9fc172,
        0xa1b2,
        0x4693,
        [0xb3, 0x27, 0x6d, 0x32, 0xfc, 0x41, 0x60, 0x42],
    );
}
