//! Upstream's `src/boot`: the parts of systemd-boot and of the stubs for unified kernel images, one module for each C file.
//!
//! In UEFI there is no operating system and no libc, only `core` and `alloc`. Compiled for Linux this is an ordinary library, so that what
//! does not talk to the firmware has unit tests. The programs are in `crates/boot-efi`.
//!
//! How C becomes Rust here:
//!
//! - A function that returns an `EFI_STATUS` returns [`efi::Result`], and what it has as `ret_*` parameters is the `Ok`. The firmware itself
//!   returns an [`efi::EFI_STATUS`], `.ok()?` makes one of the other.
//! - `char16_t *` is [`efi_string::CString16`], `const char16_t *` is [`efi_string::CStr16`], `u"..."` is [`u!`], NULL is `None`.
//!   Strings from files are `&[u8]`.
//! - What C cleans up at the end of a scope has a `Drop`: [`proto::file_io::File`] is closed, [`util::Pages`] are freed,
//!   [`firmware::Image`] is unloaded, [`initrd::RegisteredInitrd`] is taken away from the firmware.
//! - The firmware is called in [`firmware`] and in the modules of [`proto`], everything else is safe code where that is possible.
//! - `assert()` is `assert!()`: a panic says where and stops the computer. It is for mistakes of ours, never for bad input.

#![cfg_attr(target_os = "uefi", no_std)]
#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    reason = "the names are those of the UEFI specification"
)]

extern crate alloc;

#[macro_use]
pub mod efi_string;
#[macro_use]
pub mod efi_log;

pub mod bcd;
#[expect(
    clippy::self_named_module_files,
    reason = "boot.rs stays next to the other files that are named after one of C"
)]
pub mod boot;
pub mod boot_secret;
pub mod bootspec;
pub mod chid;
pub mod config;
pub mod console;
pub mod cpio;
pub mod device_path_util;
pub mod devicetree;
pub mod drivers;
pub mod edid;
pub mod efi;
pub mod efi_efivars;
pub mod efi_firmware;
pub mod export_vars;
pub mod firmware;
pub mod graphics;
pub mod hii;
pub mod initrd;
pub mod line_edit;
pub mod linux;
#[cfg(target_arch = "x86_64")]
pub mod linux_x86;
pub mod measure;
pub mod measure_smbios;
pub mod memory_util;
pub mod part_discovery;
pub mod pe;
#[expect(
    clippy::self_named_module_files,
    reason = "proto.rs stays next to the other files that are named after one of C"
)]
pub mod proto;
pub mod random_seed;
pub mod runtime;
pub mod sbat;
pub mod secure_boot;
pub mod sha1;
pub mod sha256;
pub mod shim;
pub mod smbios;
pub mod splash;
pub mod stub;
pub mod sysfail;
pub mod ticks;
pub mod tpm2_pcr;
pub mod uki;
pub mod url_discovery;
pub mod util;
pub mod vmm;
