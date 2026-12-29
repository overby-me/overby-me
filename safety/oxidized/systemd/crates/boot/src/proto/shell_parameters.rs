use alloc::vec::Vec;

use crate::efi::*;
use crate::efi_string::{CStr16, CString16};
use crate::firmware::{Interface, Protocol};

#[repr(C)]
pub struct EFI_SHELL_PARAMETERS_PROTOCOL {
    pub Argv: *const *const u16,
    pub Argc: usize,
    pub StdIn: Unused,
    pub StdOut: Unused,
    pub StdErr: Unused,
}

// SAFETY: from the specification of the UEFI shell.
unsafe impl Protocol for EFI_SHELL_PARAMETERS_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x752f3136,
        0x4e16,
        0x4fdc,
        [0xa2, 0x2a, 0xe5, 0xf4, 0x68, 0x12, 0xf4, 0xca],
    );
}

impl Interface<EFI_SHELL_PARAMETERS_PROTOCOL> {
    /// The name of the program comes first.
    pub fn arguments(self) -> Vec<CString16> {
        (0..if self.Argv.is_null() { 0 } else { self.Argc })
            .map(|i| {
                // SAFETY: there are `Argc` of them.
                let p = unsafe { self.Argv.add(i) };
                // SAFETY: as above.
                let argument = unsafe { p.read() };
                // SAFETY: each is a string.
                unsafe { CStr16::from_ptr(argument) }.to_cstring16()
            })
            .collect()
    }
}
