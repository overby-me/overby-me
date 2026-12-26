//! `src/shared/smbios11.c`: the vendor strings of the firmware, `-smbios type=11,value=…` in qemu.

use crate::errno::{Errno, Result};
use crate::fd_util::AT_FDCWD;
use crate::fileio::{ReadFullFileFlags, read_full_file_full};
use crate::virt::in_container;

const HEADER_SIZE: usize = 5;

/// One structure, with several strings that each end in NUL. `ENOENT` after the last one.
pub fn read_smbios11_field(i: u32, max_size: usize) -> Result<Vec<u8>> {
    if in_container() {
        return Err(Errno::ENOENT);
    }
    // Not read_virtual_file(), which reads a single page. The table never changes.
    let mut data = read_full_file_full(
        AT_FDCWD,
        &format!("/sys/firmware/dmi/entries/11-{i}/raw"),
        None,
        Some(max_size.saturating_add(HEADER_SIZE)),
        ReadFullFileFlags::empty(),
        None,
    )?;
    // Type, length, and then a handle and the number of strings.
    if data.len() < HEADER_SIZE || data[0] != 11 || usize::from(data[1]) != HEADER_SIZE {
        return Err(Errno::EBADMSG);
    }
    Ok(data.split_off(HEADER_SIZE))
}
