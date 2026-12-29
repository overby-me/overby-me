//! Upstream's `src/boot`: the parts of systemd-boot and of the stubs for unified kernel images, one module for each C file.
//!
//! In UEFI there is no operating system and no libc, only `core` and `alloc`. Compiled for Linux this is an ordinary library, so that what
//! does not talk to the firmware has unit tests. The programs are in `crates/boot-efi`.

#![cfg_attr(target_os = "uefi", no_std)]
#![allow(
    non_camel_case_types,
    non_snake_case,
    reason = "the names are those of the UEFI specification"
)]

extern crate alloc;

pub mod efi;
#[cfg(target_os = "uefi")]
pub mod runtime;
