//! `src/shared/kernel-image.c`

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::OFlag;
use sd_basic::env_file::parse_env_data;
use sd_basic::fs_util::xopenat;
use sd_basic::{Errno, Result, log_debug_errno, string_table};

use crate::pe_binary::{
    SectionHeader, pe_is_addon, pe_is_uki, pe_load_headers_and_sections, pe_read_section_data,
    pe_read_section_text_by_name, pe_section_table_find,
};

const PE_SECTION_READ_MAX: usize = 16 * 1024;

string_table! {
    pub enum KernelImageType {
        Unknown = "unknown",
        Uki = "uki",
        Addon = "addon",
        Pe = "pe",
    }
}

#[derive(Clone, Debug)]
pub struct KernelImage {
    pub kind: KernelImageType,
    pub cmdline: Option<String>,
    pub uname: Option<String>,
    /// The name of the operating system, for UKIs.
    pub pretty_name: Option<String>,
}

fn uki_read_pretty_name(fd: BorrowedFd<'_>, sections: &[SectionHeader]) -> Result<Option<String>> {
    let Some(section) = pe_section_table_find(sections, ".osrel") else {
        return Ok(None);
    };
    let osrel = pe_read_section_data(fd, section, PE_SECTION_READ_MAX)
        .map_err(|e| log_debug_errno!(e, "Failed to read .osrel section"))?;
    let [pname, name] = parse_env_data(&osrel, ".osrel", ["PRETTY_NAME", "NAME"])
        .map_err(|e| log_debug_errno!(e, "Failed to parse embedded os-release file"))?;

    // The default according to os-release(5)
    let given = [pname, name].into_iter().flatten().find(|n| !n.is_empty());
    Ok(Some(given.unwrap_or_else(|| "Linux".to_owned())))
}

/// Without a `filename` it is about the descriptor itself. A file that is no PE file is of unknown type.
pub fn inspect_kernel(dir_fd: BorrowedFd<'_>, filename: &str) -> Result<KernelImage> {
    let name = if filename.is_empty() { "n/a" } else { filename };
    let fd = xopenat(dir_fd, filename, OFlag::O_RDONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to open kernel image file '{name}'"))?;
    let fd = fd.as_fd();

    let unnamed = |kind| KernelImage {
        kind,
        cmdline: None,
        uname: None,
        pretty_name: None,
    };
    let (pe_header, sections) = match pe_load_headers_and_sections(fd) {
        Err(Errno::EBADMSG) => return Ok(unnamed(KernelImageType::Unknown)),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to parse kernel image file '{name}'"))?,
    };
    let kind = if pe_is_uki(&pe_header, &sections) {
        KernelImageType::Uki
    } else if pe_is_addon(&pe_header, &sections) {
        KernelImageType::Addon
    } else {
        return Ok(unnamed(KernelImageType::Pe));
    };

    let text = |name| match pe_read_section_text_by_name(fd, &sections, name, PE_SECTION_READ_MAX) {
        Err(Errno::ENXIO) => Ok(None),
        r => r.map(Some),
    };
    Ok(KernelImage {
        kind,
        cmdline: text(".cmdline")?,
        uname: text(".uname")?,
        pretty_name: match kind {
            KernelImageType::Uki => uki_read_pretty_name(fd, &sections)?,
            _ => None,
        },
    })
}
