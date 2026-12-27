//! The hardware database: properties for devices, looked up by modalias.

mod hwdb_internal;
pub mod hwdb_util;
mod sd_hwdb;
mod strbuf;
pub mod vsock_util;

pub use hwdb_internal::{HWDB_BIN_PATHS, UDEVLIBEXECDIR};
pub use sd_hwdb::Hwdb;
