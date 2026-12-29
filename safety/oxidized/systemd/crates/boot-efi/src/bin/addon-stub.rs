//! `src/boot/addon.c`: carries sections for a unified kernel image. Nobody runs it, the stub of the image reads it.

#![no_std]
#![no_main]

use boot::efi::{EFI_HANDLE, EFI_STATUS, EFI_UNSUPPORTED};

/// Tells what this is.
#[used]
#[unsafe(link_section = ".sdmagic")]
static MAGIC: [u8; 41] = *b"#### LoaderInfo: systemd-addon 262.2 ####";

#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(_image: EFI_HANDLE, _system_table: *const u8) -> EFI_STATUS {
    EFI_UNSUPPORTED
}
