use core::ptr;

use crate::efi::*;
use crate::firmware::{Interface, Protocol};

#[repr(C)]
pub struct EFI_RNG_PROTOCOL {
    pub GetInfo: Unused,
    pub GetRNG: unsafe extern "efiapi" fn(
        this: *mut Self,
        algorithm: *const EFI_GUID,
        value_length: usize,
        value: *mut u8,
    ) -> EFI_STATUS,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_RNG_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x3152bca5,
        0xeade,
        0x433d,
        [0x86, 0x2e, 0xc0, 0x1c, 0xdc, 0x29, 0x1f, 0x44],
    );
}

impl Interface<EFI_RNG_PROTOCOL> {
    /// With the algorithm that the firmware likes best.
    pub fn get_rng(self, value: &mut [u8]) -> Result {
        // SAFETY: the buffer has this size.
        unsafe { (self.GetRNG)(self.as_ptr(), ptr::null(), value.len(), value.as_mut_ptr()) }.ok()
    }
}
