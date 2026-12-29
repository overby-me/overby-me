use sd_basic::Errno;

use super::prelude::*;
use crate::probe::Bytes;

const MAGIC_VISTA: &[u8] = b"\xeb\x52\x90-FVE-FS-";
const MAGIC_WIN7: &[u8] = b"\xeb\x58\x90-FVE-FS-";
const MAGIC_TOGO: &[u8] = b"\xeb\x58\x90MSWIN4.1";

/// In the metadata: a header of the block, a header of the entries, whose size counts from there, and the entries.
const ENTRIES_HEADER_AT: usize = 64;
const ENTRIES_AT: usize = 48;
const ENTRY_HEADER_SIZE: usize = 8;
const ENTRY_TYPE_DESCRIPTION: u16 = 7;
const VALUE_TYPE_STRING: u16 = 2;

enum BitLocker {
    /// Has its metadata somewhere else, which is not read.
    Vista,
    /// The fixed part of the metadata, and all of it.
    Metadata(Bytes, Bytes),
}

fn read_headers(pr: &mut Probe<'_>) -> Result<Option<BitLocker>> {
    let Some(header) = pr.buffer(0, 512)? else {
        return Ok(None);
    };
    let off = if header.starts_with(MAGIC_VISTA) {
        return Ok(Some(BitLocker::Vista));
    } else if header.starts_with(MAGIC_WIN7) {
        header.le64(176)
    } else if header.starts_with(MAGIC_TOGO) {
        header.le64(440)
    } else {
        return Ok(None);
    };
    if off == 0 || off % 64 != 0 {
        return Ok(None);
    }
    let Some(fixed) = pr.buffer(off, 112)? else {
        return Ok(None);
    };
    if !fixed.starts_with(b"-FVE-FS-") {
        return Ok(None);
    }
    let size = ENTRIES_HEADER_AT as u64 + u64::from(fixed.le32(ENTRIES_HEADER_AT));
    let all = pr.buffer(off, size)?;
    Ok(all.map(|all| BitLocker::Metadata(fixed, all)))
}

/// Its boot sector looks like FAT and like NTFS.
pub(crate) fn is_bitlocker(pr: &mut Probe<'_>) -> bool {
    matches!(read_headers(pr), Ok(Some(_)))
}

/// The description, as UTF-16. An entry that is not within the metadata is an error, as in libblkid.
fn find_description(entries: &[u8]) -> Result<Option<&[u8]>> {
    let mut at = ENTRIES_AT;
    while at + ENTRY_HEADER_SIZE < entries.len() {
        let entry = &entries[at..];
        let size = usize::from(entry.le16(0));
        if at % 2 != 0 || size < ENTRY_HEADER_SIZE || size > entry.len() {
            return Err(Errno::EIO);
        }
        if entry.le16(2) == ENTRY_TYPE_DESCRIPTION && entry.le16(4) == VALUE_TYPE_STRING {
            return Ok(Some(&entry[ENTRY_HEADER_SIZE..size]));
        }
        at += size;
    }
    Ok(None)
}

fn probe_bitlocker(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let (fixed, all) = match read_headers(pr)? {
        Some(BitLocker::Metadata(fixed, all)) => (fixed, all),
        Some(BitLocker::Vista) => return Ok(true),
        None => return Ok(false),
    };
    pr.set_version(fixed.le16(10).to_string());
    if let Some(description) = find_description(&all[ENTRIES_HEADER_AT..])? {
        pr.set_utf8_label(description, Encoding::Utf16Le);
    }
    let id: [u8; 16] = fixed.bytes(80);
    pr.set_formatted_uuid(&id, unparse_uuid(&swap_guid(id)));
    Ok(true)
}

pub(super) static BITLOCKER: IdInfo = IdInfo::new(
    "BitLocker",
    Usage::CRYPTO,
    probe_bitlocker,
    &[
        Magic::new(MAGIC_VISTA, 0, 0),
        Magic::new(MAGIC_WIN7, 0, 0),
        Magic::new(MAGIC_TOGO, 0, 0),
    ],
);
