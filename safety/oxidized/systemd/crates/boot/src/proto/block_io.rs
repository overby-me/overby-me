use crate::efi::*;
use crate::firmware::{Interface, Protocol};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EFI_BLOCK_IO_MEDIA {
    pub MediaId: u32,
    pub RemovableMedia: BOOLEAN,
    pub MediaPresent: BOOLEAN,
    pub LogicalPartition: BOOLEAN,
    pub ReadOnly: BOOLEAN,
    pub WriteCaching: BOOLEAN,
    pub BlockSize: u32,
    pub IoAlign: u32,
    pub LastBlock: EFI_LBA,
}

#[repr(C)]
pub struct EFI_BLOCK_IO_PROTOCOL {
    pub Revision: u64,
    pub Media: *const EFI_BLOCK_IO_MEDIA,
    pub Reset: Unused,
    pub ReadBlocks: Unused,
    pub WriteBlocks: Unused,
    pub FlushBlocks: Unused,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_BLOCK_IO_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x964e5b21,
        0x6459,
        0x11d2,
        [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    );
}

impl Interface<EFI_BLOCK_IO_PROTOCOL> {
    pub fn media(self) -> EFI_BLOCK_IO_MEDIA {
        // SAFETY: the specification says that it is always there.
        unsafe { self.Media.read() }
    }
}
