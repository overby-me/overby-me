//! `src/boot/boot.c`. Not ported yet: an empty program, so that the build can be tried.

#![no_std]
#![no_main]

use boot::config::GIT_VERSION;
use boot::efi::{EFI_HANDLE, EFI_STATUS, EFI_SYSTEM_TABLE, EFI_UNSUPPORTED};

// What tools recognize the program by.
boot::section!(".sdmagic", boot::sbat::SD_MAGIC_PARTS);
// With this it can be put into \EFI\Linux\ and is an entry like a kernel, for tests.
boot::section!(
    ".osrel",
    &[
        "ID=systemd-boot\nVERSION=\"",
        GIT_VERSION,
        "\"\nNAME=\"systemd-boot ",
        GIT_VERSION,
        "\"\n",
    ]
);
boot::section!(".sbat", boot::sbat::SBAT_BOOT_SECTION_TEXT);

fn run(_image: EFI_HANDLE) -> boot::efi::Result {
    Err(EFI_UNSUPPORTED)
}

/// # Safety
///
/// Only the firmware calls it.
#[unsafe(no_mangle)]
pub unsafe extern "efiapi" fn efi_main(
    image: EFI_HANDLE,
    system_table: *mut EFI_SYSTEM_TABLE,
) -> EFI_STATUS {
    // SAFETY: they are from the firmware.
    unsafe { boot::runtime::efi_main(image, system_table, run) }
}
