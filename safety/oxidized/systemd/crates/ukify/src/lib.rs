//! `src/ukify/ukify.py`: builds unified kernel images, which are a kernel, its initrd, its command line and more in one file for EFI, signs
//! them, and shows what is in them.
//!
//! Upstream's program is in Python, and this one does what it does, down to the bytes of the images: see [`python`] and [`pe`]. What goes
//! wrong ends in an [`Error`], whose text is the last line of Python's traceback.
//!
//! It is a library for the plugin of kernel-install, which calls it with settings of its own.

#[macro_use(print, println, eprintln)]
extern crate sd_basic;

mod config;
mod env_file;
mod error;
mod finalize;
mod genkey;
mod help;
mod hwids;
mod inspect;
mod items;
mod json;
mod kernel;
mod measure;
mod options;
mod pe;
pub mod python;
mod section;
mod sign;
mod splash;
mod summary;
mod tempfile;
mod tools;
mod uki;

pub use config::sets_cmdline;
pub use error::{Error, Kind, Result};
pub use genkey::{check_cert_and_keys_nonexistent, generate_keys};
pub use inspect::inspect_sections;
pub use options::{Namespace, Source, Verb};
pub use summary::summary;
pub use uki::make_uki;
