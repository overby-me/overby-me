//! Device paths are bytes here, see [`crate::device_path_util::DevicePath`].

use crate::efi::*;
use crate::firmware::Protocol;

pub const EFI_DEVICE_PATH_PROTOCOL_GUID: EFI_GUID = EFI_GUID::new(
    0x09576e91,
    0x6d3f,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

pub const HARDWARE_DEVICE_PATH: u8 = 0x01;
pub const ACPI_DEVICE_PATH: u8 = 0x02;
pub const MESSAGING_DEVICE_PATH: u8 = 0x03;
pub const MEDIA_DEVICE_PATH: u8 = 0x04;
pub const END_DEVICE_PATH_TYPE: u8 = 0x7f;

pub const END_INSTANCE_DEVICE_PATH_SUBTYPE: u8 = 0x01;
pub const END_ENTIRE_DEVICE_PATH_SUBTYPE: u8 = 0xff;
pub const HW_MEMMAP_DP: u8 = 0x03;
pub const ACPI_DP: u8 = 0x01;
pub const MEDIA_HARDDRIVE_DP: u8 = 0x01;
pub const MEDIA_CDROM_DP: u8 = 0x02;
pub const MEDIA_VENDOR_DP: u8 = 0x03;
pub const MEDIA_FILEPATH_DP: u8 = 0x04;
pub const MEDIA_PIWG_FW_VOL_DP: u8 = 0x07;
pub const MSG_URI_DP: u8 = 24;

/// Type, subtype and length: every node begins with these.
pub const NODE_HEADER_SIZE: usize = 4;

/// Three letters of the vendor, compressed, and the product.
pub const fn EISA_PNP_ID(id: u32) -> u32 {
    id << 16 | 0x41d0
}

pub const MBR_TYPE_EFI_PARTITION_TABLE_HEADER: u8 = 0x02;
pub const SIGNATURE_TYPE_GUID: u8 = 0x02;

#[repr(C)]
pub struct EFI_DEVICE_PATH_TO_TEXT_PROTOCOL {
    pub ConvertDeviceNodeToText: Unused,
    /// The string is from the pool.
    pub ConvertDevicePathToText: unsafe extern "efiapi" fn(
        device_path: *const core::ffi::c_void,
        display_only: BOOLEAN,
        allow_shortcuts: BOOLEAN,
    ) -> *mut u16,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_DEVICE_PATH_TO_TEXT_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x8b843e20,
        0x8132,
        0x4852,
        [0x90, 0xcc, 0x55, 0x1a, 0x4e, 0x4a, 0x7f, 0x1c],
    );
}
