use core::ffi::c_void;

use crate::efi::*;
use crate::firmware::Protocol;

/// `EFI_LOAD_FILE2_PROTOCOL` has the same functions, and another GUID.
#[repr(C)]
pub struct EFI_LOAD_FILE_PROTOCOL {
    pub LoadFile: unsafe extern "efiapi" fn(
        this: *mut Self,
        file_path: *const c_void,
        boot_policy: BOOLEAN,
        buffer_size: *mut usize,
        buffer: *mut c_void,
    ) -> EFI_STATUS,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_LOAD_FILE_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x56ec3091,
        0x954c,
        0x11d2,
        [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    );
}

#[repr(transparent)]
pub struct EFI_LOAD_FILE2_PROTOCOL(pub EFI_LOAD_FILE_PROTOCOL);

// SAFETY: from the specification.
unsafe impl Protocol for EFI_LOAD_FILE2_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x4006c0c1,
        0xfcb3,
        0x403e,
        [0x99, 0x6d, 0x4a, 0x6c, 0x87, 0x24, 0xe0, 0x6d],
    );
}
