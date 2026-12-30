//! What systemd uses of libarchive, translated from its version 3.8.10 (BSD-2-Clause, see `LICENSE-libarchive`).
//!
//! - [`Reader`] reads tar (the old ones, ustar, pax, GNU, Solaris and star, with all their ways to write long names, holes, ACLs and
//!   extended attributes) and cpio (binary, odc, newc, crc, afio), not compressed.
//! - [`Writer`] writes pax, and what the suffix of a file name stands for: tar, also compressed, and zip.
//!
//! The bytes that are written, what is made of a damaged archive, and the texts of errors and warnings are the library's. Not here
//! are its other formats, options, passwords, and names in the archive that nobody asks for (of users and groups).
//!
//! An archive may come from anywhere. What an entry says besides its contents is kept in memory, so all of that has limits, of the
//! library's or, where it has none, see [`limits`], ours.

use std::fmt;

mod acl;
mod charset;
mod composition;
mod entry;
mod input;
mod output;
mod read;
mod read_cpio;
mod read_tar;
mod write;
mod write_pax;
mod write_zip;

pub use acl::{Acl, AclEntry, AclTag, AclType, Permset};
pub use entry::Entry;
pub use read::Reader;
pub use write::{ArchiveFormat, Writer};

/// Where the library would go on until there is no memory left.
pub mod limits {
    /// Parts of one sparse file.
    pub const SPARSE_BLOCKS: usize = 4 << 20;
    /// Names and values of the extended attributes of one entry.
    pub const XATTRS: usize = 64 << 20;
    /// Names of the files of a cpio archive to which further links may come.
    pub const CPIO_LINKS: usize = 256 << 20;
}

/// The text is the library's. Some errors have none there, and are "(null)" as when it is printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Self(s.into())
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Self(s)
    }
}

pub type Result<T = ()> = std::result::Result<T, Error>;

/// Up to the first zero, as strings end in C.
fn until_nul(s: &[u8]) -> &[u8] {
    s.split(|b| *b == 0).next().unwrap_or_default()
}

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
