use crate::efi::*;
use crate::firmware::Protocol;

pub type EFI_CONSOLE_CONTROL_SCREEN_MODE = u32;
pub const EfiConsoleControlScreenText: EFI_CONSOLE_CONTROL_SCREEN_MODE = 0;
pub const EfiConsoleControlScreenGraphics: EFI_CONSOLE_CONTROL_SCREEN_MODE = 1;

#[repr(C)]
pub struct EFI_CONSOLE_CONTROL_PROTOCOL {
    pub GetMode: unsafe extern "efiapi" fn(
        this: *mut Self,
        mode: *mut EFI_CONSOLE_CONTROL_SCREEN_MODE,
        uga_exists: *mut BOOLEAN,
        std_in_locked: *mut BOOLEAN,
    ) -> EFI_STATUS,
    pub SetMode: unsafe extern "efiapi" fn(
        this: *mut Self,
        mode: EFI_CONSOLE_CONTROL_SCREEN_MODE,
    ) -> EFI_STATUS,
    pub LockStdIn: Unused,
}

// SAFETY: what EDK and Apple have for this GUID.
unsafe impl Protocol for EFI_CONSOLE_CONTROL_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xf42f7782,
        0x12e,
        0x4c12,
        [0x99, 0x56, 0x49, 0xf9, 0x43, 0x4, 0xf7, 0x21],
    );
}
