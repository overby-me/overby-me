use crate::efi::*;
use crate::firmware::Protocol;

#[repr(C)]
pub struct EFI_EDID_DISCOVERED_PROTOCOL {
    pub SizeOfEdid: u32,
    pub Edid: *const u8,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_EDID_DISCOVERED_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x1c0c34f6,
        0xd380,
        0x41fa,
        [0xa0, 0x49, 0x8a, 0xd0, 0x6c, 0x1a, 0x66, 0xaa],
    );
}
