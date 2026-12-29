use crate::efi::*;
use crate::firmware::Protocol;

pub type EFI_GRAPHICS_OUTPUT_BLT_OPERATION = u32;
pub const EfiBltVideoFill: EFI_GRAPHICS_OUTPUT_BLT_OPERATION = 0;
pub const EfiBltVideoToBltBuffer: EFI_GRAPHICS_OUTPUT_BLT_OPERATION = 1;
pub const EfiBltBufferToVideo: EFI_GRAPHICS_OUTPUT_BLT_OPERATION = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EFI_GRAPHICS_OUTPUT_BLT_PIXEL {
    pub Blue: u8,
    pub Green: u8,
    pub Red: u8,
    pub Reserved: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EFI_GRAPHICS_OUTPUT_MODE_INFORMATION {
    pub Version: u32,
    pub HorizontalResolution: u32,
    pub VerticalResolution: u32,
    pub PixelFormat: u32,
    pub PixelInformation: [u32; 4],
    pub PixelsPerScanLine: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE {
    pub MaxMode: u32,
    pub Mode: u32,
    pub Info: *const EFI_GRAPHICS_OUTPUT_MODE_INFORMATION,
    pub SizeOfInfo: usize,
    pub FrameBufferBase: EFI_PHYSICAL_ADDRESS,
    pub FrameBufferSize: usize,
}

#[repr(C)]
pub struct EFI_GRAPHICS_OUTPUT_PROTOCOL {
    pub QueryMode: Unused,
    pub SetMode: Unused,
    /// `delta` is the number of bytes of a line in the buffer, 0 if the rectangle is as wide as that.
    pub Blt: unsafe extern "efiapi" fn(
        this: *mut Self,
        blt_buffer: *mut EFI_GRAPHICS_OUTPUT_BLT_PIXEL,
        blt_operation: EFI_GRAPHICS_OUTPUT_BLT_OPERATION,
        source_x: usize,
        source_y: usize,
        destination_x: usize,
        destination_y: usize,
        width: usize,
        height: usize,
        delta: usize,
    ) -> EFI_STATUS,
    pub Mode: *const EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_GRAPHICS_OUTPUT_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x9042a9de,
        0x23dc,
        0x4a38,
        [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a],
    );
}
