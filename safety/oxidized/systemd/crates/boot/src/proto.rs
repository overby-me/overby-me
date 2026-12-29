//! `src/boot/proto/`: the protocols, one module for each header. Where one is used at several places, its functions are methods here.

pub mod block_io;
pub mod cc_measurement;
pub mod console_control;
pub mod device_path;
pub mod disk_io;
pub mod dt_fixup;
pub mod edid_discovered;
pub mod file_io;
pub mod graphics_output;
pub mod hii_database;
pub mod load_file;
pub mod loaded_image;
pub mod memory_attribute;
pub mod pci_io;
pub mod rng;
pub mod security_arch;
pub mod shell_parameters;
pub mod simple_text_io;
pub mod tcg;
