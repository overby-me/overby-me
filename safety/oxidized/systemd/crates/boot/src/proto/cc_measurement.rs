//! What confidential virtual machines have instead of a TPM. The event log has the format of TCG2.

use crate::efi::*;
use crate::firmware::Protocol;

pub const EFI_CC_EVENT_HEADER_VERSION: u16 = 1;
pub const EFI_CC_EVENT_LOG_FORMAT_TCG_2: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EFI_CC_BOOT_SERVICE_CAPABILITY {
    pub Size: u8,
    pub StructureVersion: [u8; 2],
    pub ProtocolVersion: [u8; 2],
    pub HashAlgorithmBitmap: u32,
    pub SupportedEventLogs: u32,
    pub CcType: [u8; 2],
}

#[repr(C)]
pub struct EFI_CC_MEASUREMENT_PROTOCOL {
    pub GetCapability: unsafe extern "efiapi" fn(
        this: *mut Self,
        capability: *mut EFI_CC_BOOT_SERVICE_CAPABILITY,
    ) -> EFI_STATUS,
    pub GetEventLog: Unused,
    pub HashLogExtendEvent: unsafe extern "efiapi" fn(
        this: *mut Self,
        flags: u64,
        data: EFI_PHYSICAL_ADDRESS,
        data_len: u64,
        event: *const u8,
    ) -> EFI_STATUS,
    pub MapPcrToMrIndex: unsafe extern "efiapi" fn(
        this: *mut Self,
        pcr_index: u32,
        mr_index: *mut u32,
    ) -> EFI_STATUS,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_CC_MEASUREMENT_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x96751a3d,
        0x72f4,
        0x41a6,
        [0xa7, 0x94, 0xed, 0x5d, 0x0e, 0x67, 0xae, 0x6b],
    );
}
