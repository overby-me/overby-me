//! `src/boot/addon.c`: carries sections for a unified kernel image. Nobody runs it, the stub of the image reads it.

#![no_std]
#![no_main]

use boot::config::GIT_VERSION;
use boot::efi::{EFI_HANDLE, EFI_STATUS, EFI_UNSUPPORTED};

// Tells what this is.
boot::section!(
    ".sdmagic",
    &["#### LoaderInfo: systemd-addon ", GIT_VERSION, " ####"]
);

#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(_image: EFI_HANDLE, _system_table: *const u8) -> EFI_STATUS {
    EFI_UNSUPPORTED
}
