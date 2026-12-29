//! `src/boot/stub.c`: what a unified kernel image begins with. All of it is in [`boot::stub`].

#![no_std]
#![no_main]

use boot::config::GIT_VERSION;
use boot::efi::{EFI_HANDLE, EFI_STATUS, EFI_SYSTEM_TABLE};

// What tools recognize the program by.
boot::section!(
    ".sdmagic",
    &["#### LoaderInfo: systemd-stub ", GIT_VERSION, " ####"]
);
// Tools like ukify add the lines of the kernel.
boot::section!(".sbat", boot::sbat::SBAT_STUB_SECTION_TEXT, padded);

/// # Safety
///
/// Only the firmware calls it.
#[unsafe(no_mangle)]
pub unsafe extern "efiapi" fn efi_main(
    image: EFI_HANDLE,
    system_table: *mut EFI_SYSTEM_TABLE,
) -> EFI_STATUS {
    // SAFETY: they are from the firmware.
    unsafe { boot::runtime::efi_main(image, system_table, boot::stub::run) }
}
