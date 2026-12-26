//! `src/shared/coredump-util.c`

use crate::errno::{Errno, Result};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fileio::{WriteStringFileFlags, write_string_file};
use crate::parse_util::safe_atoux64;
use crate::process_util::prctl_safe;
use crate::virt::in_container;

string_table! {
    /// What goes into a core dump, by the number of the bit in /proc/self/coredump_filter.
    pub enum CoredumpFilter {
        PrivateAnonymous = "private-anonymous",
        SharedAnonymous = "shared-anonymous",
        PrivateFileBacked = "private-file-backed",
        SharedFileBacked = "shared-file-backed",
        ElfHeaders = "elf-headers",
        PrivateHuge = "private-huge",
        SharedHuge = "shared-huge",
        PrivateDax = "private-dax",
        SharedDax = "shared-dax",
    }
}

pub const COREDUMP_FILTER_MASK_DEFAULT: u64 = 1 << CoredumpFilter::PrivateAnonymous as u32
    | 1 << CoredumpFilter::SharedAnonymous as u32
    | 1 << CoredumpFilter::ElfHeaders as u32
    | 1 << CoredumpFilter::PrivateHuge as u32;

/// The kernel refuses `u64::MAX`.
pub const COREDUMP_FILTER_MASK_ALL: u64 = u32::MAX as u64;

/// The values of PR_SET_DUMPABLE and the fs.suid_dumpable sysctl.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum SuidDumpMode {
    Disable = 0,
    User = 1,
    Safe = 2,
}

pub fn set_dumpable(mode: SuidDumpMode) -> Result {
    prctl_safe(libc::PR_SET_DUMPABLE, mode as u64, 0, 0, 0).map(drop)
}

/// A list of names, "default", "all" and hexadecimal masks.
pub fn coredump_filter_mask_from_string(s: &str) -> Result<u64> {
    let mut m = 0;
    let mut p = Some(s);
    while let Some(n) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        match (n.as_str(), CoredumpFilter::from_string(&n)) {
            ("default", _) => m |= COREDUMP_FILTER_MASK_DEFAULT,
            ("all", _) => m = COREDUMP_FILTER_MASK_ALL,
            (_, Some(v)) => m |= 1 << v as u32,
            _ => m |= safe_atoux64(&n)?,
        }
    }
    Ok(m)
}

/// The credentials a process was started with, from its auxiliary vector. What was found before an
/// error is kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Auxv {
    pub at_secure: Option<bool>,
    pub uid: Option<libc::uid_t>,
    pub euid: Option<libc::uid_t>,
    pub gid: Option<libc::gid_t>,
    pub egid: Option<libc::gid_t>,
}

pub const ELFCLASS32: u8 = 1;
pub const ELFCLASS64: u8 = 2;

pub fn parse_auxv(log_level: i32, elf_class: u8, auxv: &[u8], ret: &mut Auxv) -> Result {
    let word = match elf_class {
        ELFCLASS64 => 8,
        ELFCLASS32 => 4,
        _ => {
            crate::log_full!(log_level, "Unknown ELF class {elf_class}.");
            return Err(Errno::EPROTONOSUPPORT);
        }
    };
    if !auxv.len().is_multiple_of(2 * word) {
        crate::log_full!(
            log_level,
            "Incomplete auxv structure ({} bytes).",
            auxv.len()
        );
        return Err(Errno::EIO);
    }

    let load = |b: &[u8]| match b.try_into() {
        Ok(b) => u64::from_ne_bytes(b),
        Err(_) => u32::from_ne_bytes([b[0], b[1], b[2], b[3]]).into(),
    };
    for pair in auxv.chunks_exact(2 * word) {
        let (key, val) = (load(&pair[..word]), load(&pair[word..]));
        match key {
            libc::AT_SECURE => ret.at_secure = Some(val != 0),
            libc::AT_UID => ret.uid = Some(val as u32),
            libc::AT_EUID => ret.euid = Some(val as u32),
            libc::AT_GID => ret.gid = Some(val as u32),
            libc::AT_EGID => ret.egid = Some(val as u32),
            libc::AT_NULL if val == 0 => return Ok(()),
            libc::AT_NULL => break,
            _ => {}
        }
    }
    crate::log_full!(
        log_level,
        "AT_NULL terminator not found, cannot parse auxv structure."
    );
    Err(Errno::ENODATA)
}

pub fn set_coredump_filter(value: u64) -> Result {
    write_string_file(
        "/proc/self/coredump_filter",
        &format!("0x{value:x}"),
        WriteStringFileFlags::VERIFY_ON_FAILURE | WriteStringFileFlags::DISABLE_BUFFER,
    )
}

/// Turns them off until systemd-coredump is set up, except in a container, where the pattern is
/// that of the host.
pub fn disable_coredumps() {
    if in_container() {
        return;
    }
    if let Err(e) = write_string_file(
        "/proc/sys/kernel/core_pattern",
        "|/bin/false",
        WriteStringFileFlags::DISABLE_BUFFER,
    ) {
        crate::log_debug_errno!(e, "Failed to turn off coredumps, ignoring");
    }
}

#[cfg(test)]
#[path = "tests/coredump_util.rs"]
mod tests;
