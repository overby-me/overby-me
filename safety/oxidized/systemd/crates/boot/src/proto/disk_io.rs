use core::ffi::c_void;

use crate::efi::*;
use crate::firmware::{Interface, Protocol};

#[repr(C)]
pub struct EFI_DISK_IO_PROTOCOL {
    pub Revision: u64,
    pub ReadDisk: unsafe extern "efiapi" fn(
        this: *mut Self,
        media_id: u32,
        offset: u64,
        buffer_size: usize,
        buffer: *mut c_void,
    ) -> EFI_STATUS,
    pub WriteDisk: Unused,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_DISK_IO_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xce345171,
        0xba0b,
        0x11d2,
        [0x8e, 0x4f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    );
}

impl Interface<EFI_DISK_IO_PROTOCOL> {
    /// Fills all of `buffer`.
    pub fn read_disk(self, media_id: u32, offset: u64, buffer: &mut [u8]) -> Result {
        // SAFETY: the buffer has this size.
        unsafe {
            (self.ReadDisk)(
                self.as_ptr(),
                media_id,
                offset,
                buffer.len(),
                buffer.as_mut_ptr().cast(),
            )
        }
        .ok()
    }
}
