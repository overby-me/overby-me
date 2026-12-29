use core::ffi::c_void;

use crate::efi::*;
use crate::firmware::Protocol;

pub type EFI_SECURITY_FILE_AUTHENTICATION_STATE = unsafe extern "efiapi" fn(
    this: *const EFI_SECURITY_ARCH_PROTOCOL,
    authentication_status: u32,
    file: *const c_void,
) -> EFI_STATUS;

pub type EFI_SECURITY2_FILE_AUTHENTICATION = unsafe extern "efiapi" fn(
    this: *const EFI_SECURITY2_ARCH_PROTOCOL,
    device_path: *const c_void,
    file_buffer: *mut c_void,
    file_size: usize,
    boot_policy: BOOLEAN,
) -> EFI_STATUS;

#[repr(C)]
pub struct EFI_SECURITY_ARCH_PROTOCOL {
    pub FileAuthenticationState: EFI_SECURITY_FILE_AUTHENTICATION_STATE,
}

// SAFETY: from the Platform Initialization specification.
unsafe impl Protocol for EFI_SECURITY_ARCH_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0xa46423e3,
        0x4617,
        0x49f1,
        [0xb9, 0xff, 0xd1, 0xbf, 0xa9, 0x11, 0x58, 0x39],
    );
}

#[repr(C)]
pub struct EFI_SECURITY2_ARCH_PROTOCOL {
    pub FileAuthentication: EFI_SECURITY2_FILE_AUTHENTICATION,
}

// SAFETY: from the Platform Initialization specification.
unsafe impl Protocol for EFI_SECURITY2_ARCH_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x94ab2f58,
        0x1438,
        0x4ef1,
        [0x91, 0x52, 0x18, 0x94, 0x1a, 0x3a, 0x0e, 0x68],
    );
}
