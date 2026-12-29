use crate::efi::*;
use crate::firmware::Protocol;

pub const EFI_TCG2_EVENT_HEADER_VERSION: u16 = 1;
pub const EV_IPL: u32 = 13;
pub const EV_EVENT_TAG: u32 = 6;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EFI_TCG2_BOOT_SERVICE_CAPABILITY {
    /// How much of this the firmware has filled.
    pub Size: u8,
    pub StructureVersion: [u8; 2],
    /// Major and minor
    pub ProtocolVersion: [u8; 2],
    pub HashAlgorithmBitmap: u32,
    pub SupportedEventLogs: u32,
    pub TPMPresentFlag: BOOLEAN,
    pub MaxCommandSize: u16,
    pub MaxResponseSize: u16,
    pub ManufacturerID: u32,
    pub NumberOfPCRBanks: u32,
    pub ActivePcrBanks: u32,
}

#[repr(C)]
pub struct EFI_TCG2_PROTOCOL {
    pub GetCapability: unsafe extern "efiapi" fn(
        this: *mut Self,
        capability: *mut EFI_TCG2_BOOT_SERVICE_CAPABILITY,
    ) -> EFI_STATUS,
    pub GetEventLog: Unused,
    pub HashLogExtendEvent: unsafe extern "efiapi" fn(
        this: *mut Self,
        flags: u64,
        data: EFI_PHYSICAL_ADDRESS,
        data_len: u64,
        event: *const u8,
    ) -> EFI_STATUS,
    pub SubmitCommand: Unused,
    pub GetActivePcrBanks:
        unsafe extern "efiapi" fn(this: *mut Self, active_pcr_banks: *mut u32) -> EFI_STATUS,
    pub SetActivePcrBanks: Unused,
    pub GetResultOfSetActivePcrBanks: Unused,
}

// SAFETY: from the TCG EFI Protocol Specification.
unsafe impl Protocol for EFI_TCG2_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x607f766c,
        0x7455,
        0x42be,
        [0x93, 0x0b, 0xe4, 0xd7, 0x6d, 0xb2, 0x72, 0x0f],
    );
}
