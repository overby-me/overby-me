//! The hardware database: properties for devices, looked up by modalias.

mod hwdb_internal;
pub mod hwdb_util;
mod sd_hwdb;
mod strbuf;
pub mod vsock_util;

pub use hwdb_internal::HWDB_BIN_PATHS;
pub use sd_hwdb::Hwdb;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
