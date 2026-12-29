use super::prelude::*;
use crate::checksum::crc32c;

/// Of the superblock and of data
const SMALL_BLOCK: u32 = 1 << 12;
/// Of metadata
const LARGE_BLOCK: u32 = 1 << 16;
const FLAG_IS_META_DEVICE: u64 = 1;

fn probe_scoutfs(pr: &mut Probe<'_>, mag: &Magic, is_meta: bool) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, SMALL_BLOCK.into())? else {
        return Ok(false);
    };
    if !pr.verify_checksum(crc32c(!0, &sb[4..]), sb.le32(0)) {
        return Ok(false);
    }
    pr.set_version(sb.le64(40).to_string());
    pr.set_uuid(&sb.bytes(56));
    pr.set_value("FSID", format!("{:016x}", sb.le64(8)));
    pr.set_wiped(0, 0x10000);
    let block_size = if is_meta { LARGE_BLOCK } else { SMALL_BLOCK };
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok((sb.le64(48) & FLAG_IS_META_DEVICE != 0) == is_meta)
}

const MAGICS: &[Magic] = &[Magic::new(b"\x8b\x42\x3c\x10", 64, 4)];

pub(super) static SCOUTFS_META: IdInfo = IdInfo::new(
    "scoutfs_meta",
    Usage::FILESYSTEM,
    |pr, mag| probe_scoutfs(pr, mag, true),
    MAGICS,
)
.min_size(0x20000);
pub(super) static SCOUTFS_DATA: IdInfo = IdInfo::new(
    "scoutfs_data",
    Usage::FILESYSTEM,
    |pr, mag| probe_scoutfs(pr, mag, false),
    MAGICS,
)
.min_size(0x20000);
