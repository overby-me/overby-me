//! `src/boot/efi.h`: what the firmware offers, as in the UEFI specification.

use core::ffi::c_void;

/// The highest bit makes it an error.
pub type EFI_STATUS = usize;
pub type EFI_HANDLE = *mut c_void;

const fn error(n: usize) -> EFI_STATUS {
    1 << (usize::BITS - 1) | n
}

pub const EFI_SUCCESS: EFI_STATUS = 0;
pub const EFI_UNSUPPORTED: EFI_STATUS = error(3);

pub type EFI_MEMORY_TYPE = u32;
/// `EfiLoaderData`
pub const EFI_LOADER_DATA: EFI_MEMORY_TYPE = 2;

#[repr(C)]
pub struct EFI_TABLE_HEADER {
    pub Signature: u64,
    pub Revision: u32,
    pub HeaderSize: u32,
    pub CRC32: u32,
    pub Reserved: u32,
}

#[repr(C)]
pub struct EFI_BOOT_SERVICES {
    pub Hdr: EFI_TABLE_HEADER,
    /// `RaiseTPL` to `GetMemoryMap`
    pub todo: [usize; 5],
    pub AllocatePool: unsafe extern "efiapi" fn(
        pool_type: EFI_MEMORY_TYPE,
        size: usize,
        buffer: *mut *mut c_void,
    ) -> EFI_STATUS,
    pub FreePool: unsafe extern "efiapi" fn(buffer: *mut c_void) -> EFI_STATUS,
}

#[repr(C)]
pub struct EFI_SYSTEM_TABLE {
    pub Hdr: EFI_TABLE_HEADER,
    pub FirmwareVendor: *const u16,
    pub FirmwareRevision: u32,
    pub ConsoleInHandle: EFI_HANDLE,
    pub ConIn: *mut c_void,
    pub ConsoleOutHandle: EFI_HANDLE,
    pub ConOut: *mut c_void,
    pub StandardErrorHandle: EFI_HANDLE,
    pub StdErr: *mut c_void,
    pub RuntimeServices: *mut c_void,
    pub BootServices: *mut EFI_BOOT_SERVICES,
}
