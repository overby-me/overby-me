use core::ffi::c_void;

use crate::efi::*;
use crate::firmware::Protocol;

pub const EfiPciIoWidthUint16: u32 = 1;

pub const PCI_VENDOR_ID_REDHAT: u16 = 0x1af4;
pub const PCI_DEVICE_ID_VIRTIO_CONSOLE: u16 = 0x1003;

/// More fields follow.
#[repr(C)]
pub struct EFI_PCI_IO_PROTOCOL {
    pub PollMem: Unused,
    pub PollIo: Unused,
    pub Mem: [Unused; 2],
    pub Io: [Unused; 2],
    /// From the configuration space
    pub PciRead: unsafe extern "efiapi" fn(
        this: *mut Self,
        width: u32,
        offset: u32,
        count: usize,
        buffer: *mut c_void,
    ) -> EFI_STATUS,
    pub PciWrite: Unused,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_PCI_IO_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x4cf5b200,
        0x68b8,
        0x4ca5,
        [0x9e, 0xec, 0xb2, 0x3e, 0x3f, 0x50, 0x02, 0x9a],
    );
}
