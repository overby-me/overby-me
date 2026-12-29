//! What upstream has in `src/shared` about boot loaders: the Boot Loader Specification, unified kernel images,
//! and finding the EFI system partition.

pub mod boot_entry;
pub mod bootspec;
pub mod creds_util;
pub mod find_esp;
pub mod kernel_config;
pub mod kernel_image;
pub mod pe_binary;
pub mod uki;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
