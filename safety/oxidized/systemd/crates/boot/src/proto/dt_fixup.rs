use core::ffi::c_void;

use crate::efi::*;
use crate::firmware::Protocol;

pub const EFI_DTB_TABLE_GUID: EFI_GUID = EFI_GUID::new(
    0xb1b621d5,
    0xf19c,
    0x41a5,
    [0x83, 0x0b, 0xd9, 0x15, 0x2c, 0x69, 0xaa, 0xe0],
);

/// Add nodes and update properties
pub const EFI_DT_APPLY_FIXUPS: u32 = 1;
/// Reserve memory according to the /reserved-memory node and the memory reservation block
pub const EFI_DT_RESERVE_MEMORY: u32 = 2;

#[repr(C)]
pub struct EFI_DT_FIXUP_PROTOCOL {
    pub Revision: u64,
    pub Fixup: unsafe extern "efiapi" fn(
        this: *mut Self,
        fdt: *mut c_void,
        buffer_size: *mut usize,
        flags: u32,
    ) -> EFI_STATUS,
}

// SAFETY: from https://github.com/U-Boot-EFI/EFI_DT_FIXUP_PROTOCOL
unsafe impl Protocol for EFI_DT_FIXUP_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xe617d64c,
        0xfe08,
        0x46da,
        [0xf4, 0xdc, 0xbb, 0xd5, 0x87, 0x0c, 0x73, 0x00],
    );
}
