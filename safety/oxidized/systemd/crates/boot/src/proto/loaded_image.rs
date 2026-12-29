use alloc::borrow::ToOwned;
use core::ffi::c_void;

use crate::device_path_util::{DevicePath, DevicePathBuf};
use crate::efi::*;
use crate::firmware::{Interface, Protocol, handle_protocol};

pub type EFI_IMAGE_ENTRY_POINT =
    unsafe extern "efiapi" fn(image: EFI_HANDLE, system_table: *mut EFI_SYSTEM_TABLE) -> EFI_STATUS;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EFI_LOADED_IMAGE_PROTOCOL {
    pub Revision: u32,
    pub ParentHandle: EFI_HANDLE,
    pub SystemTable: *mut EFI_SYSTEM_TABLE,
    pub DeviceHandle: EFI_HANDLE,
    pub FilePath: *const c_void,
    pub Reserved: Unused,
    pub LoadOptionsSize: u32,
    pub LoadOptions: *const c_void,
    pub ImageBase: *mut u8,
    pub ImageSize: u64,
    pub ImageCodeType: EFI_MEMORY_TYPE,
    pub ImageDataType: EFI_MEMORY_TYPE,
    pub Unload: Unused,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_LOADED_IMAGE_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x5b1b31a1,
        0x9562,
        0x11d2,
        [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    );
}

/// What the firmware knows about an image, ourselves or one that we have loaded.
pub type LoadedImage = Interface<EFI_LOADED_IMAGE_PROTOCOL>;

impl LoadedImage {
    pub fn of(image: EFI_HANDLE) -> Result<Self> {
        handle_protocol(image)
    }

    /// The path of the file on its device. Some boot loaders do not say.
    pub fn file_path(self) -> Option<DevicePathBuf> {
        // SAFETY: that is what the specification has there.
        unsafe { DevicePath::from_ptr(self.FilePath) }.map(ToOwned::to_owned)
    }

    /// The image as it was loaded: every offset in it is relative to `ImageBase`.
    ///
    /// Do not write to it as long as this is used. For our own program that includes its variables, thus only look at what tools have added.
    pub fn image(self) -> &'static [u8] {
        let size = usize::try_from(self.ImageSize).unwrap_or(0);
        if self.ImageBase.is_null() || size == 0 {
            return &[];
        }
        // SAFETY: the firmware has loaded it there, and it stays as long as the image is loaded.
        unsafe { core::slice::from_raw_parts(self.ImageBase, size) }
    }

    /// The bytes that whoever started the image has for it. This can be anything.
    pub fn load_options(self) -> &'static [u8] {
        let size = self.LoadOptionsSize as usize;
        if self.LoadOptions.is_null() || size == 0 {
            return &[];
        }
        // SAFETY: this is what the specification says about the two fields.
        unsafe { core::slice::from_raw_parts(self.LoadOptions.cast(), size) }
    }

    /// # Safety
    ///
    /// `options` and its size have to be there as long as the image is.
    pub unsafe fn set_load_options(self, options: &crate::efi_string::CStr16) {
        let (p, size) = (options.as_ptr(), u32::try_from(options.size()).unwrap_or(0));
        self.change(|i| {
            i.LoadOptions = p.cast();
            i.LoadOptionsSize = size;
        });
    }

    pub fn set_device_handle(self, device: EFI_HANDLE) {
        self.change(|i| i.DeviceHandle = device);
    }

    /// The firmware lets the one who starts an image, and the image itself, change what it says about it.
    pub fn change(self, f: impl FnOnce(&mut EFI_LOADED_IMAGE_PROTOCOL)) {
        // SAFETY: the interface is there, and nobody else looks at it meanwhile.
        f(unsafe { &mut *self.as_ptr() });
    }
}
