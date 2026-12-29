use crate::efi::*;
use crate::firmware::Protocol;

pub const EFI_MEMORY_RP: u64 = 0x2000;
pub const EFI_MEMORY_XP: u64 = 0x4000;
pub const EFI_MEMORY_RO: u64 = 0x20000;

type Change = unsafe extern "efiapi" fn(
    this: *mut EFI_MEMORY_ATTRIBUTE_PROTOCOL,
    base: EFI_PHYSICAL_ADDRESS,
    length: u64,
    attributes: u64,
) -> EFI_STATUS;

#[repr(C)]
pub struct EFI_MEMORY_ATTRIBUTE_PROTOCOL {
    pub GetMemoryAttributes: Unused,
    pub SetMemoryAttributes: Change,
    pub ClearMemoryAttributes: Change,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_MEMORY_ATTRIBUTE_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xf4560cf6,
        0x40ec,
        0x4b4a,
        [0xa1, 0x92, 0xbf, 0x1d, 0x57, 0xd0, 0xb1, 0x89],
    );
}
