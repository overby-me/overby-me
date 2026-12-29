//! Not ported yet: an empty program, so that the build can be tried.

#![no_std]
#![no_main]

use boot::config::GIT_VERSION;
use boot::efi::{EFI_HANDLE, EFI_STATUS, EFI_UNSUPPORTED};

// What tools recognize the program by.
boot::section!(
    ".sdmagic",
    &["#### LoaderInfo: systemd-stub ", GIT_VERSION, " ####"]
);
// Tools like ukify add the lines of the kernel.
boot::section!(".sbat", boot::sbat::SBAT_STUB_SECTION_TEXT, padded);

#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(_image: EFI_HANDLE, _system_table: *const u8) -> EFI_STATUS {
    EFI_UNSUPPORTED
}
