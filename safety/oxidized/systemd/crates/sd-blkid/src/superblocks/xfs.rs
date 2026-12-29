use super::prelude::*;
use crate::checksum::crc32c_excluding;

const CHECKSUM_AT: usize = 224;
const VERSION_MOREBITS: u16 = 0x8000;
const VERSION2_CRC: u32 = 0x100;
const MAX_REALTIME_EXTENT: u64 = 1024 * 1024 * 1024;
const MIN_REALTIME_EXTENT: u64 = 4 * 1024;

/// What the sizes in the superblock have to be to each other. EXFS has the same fields. `extent` is the size of an extent on a
/// real-time device.
pub(super) fn has_valid_sizes(sb: &[u8], extent: u64) -> bool {
    let (block_size, blocks) = (sb.be32(4), sb.be64(8));
    let (ag_blocks, ag_count) = (u64::from(sb.be32(84)), u64::from(sb.be32(88)));
    let (sector_size, inode_size) = (sb.be16(102), sb.be16(104));
    let (block_log, sector_log, inode_log, inodes_per_block_log) =
        (sb[120], sb[121], sb[122], sb[123]);
    let max_inodes_percent = sb[127];
    ag_count != 0
        && (9..=15).contains(&sector_log)
        && u32::from(sector_size) == 1 << sector_log
        && (9..=16).contains(&block_log)
        && block_size == 1 << block_log
        && (8..=11).contains(&inode_log)
        && u32::from(inode_size) == 1 << inode_log
        && block_log.checked_sub(inode_log) == Some(inodes_per_block_log)
        && (MIN_REALTIME_EXTENT..=MAX_REALTIME_EXTENT).contains(&extent)
        && max_inodes_percent <= 100
        && blocks != 0
        && blocks <= ag_count * ag_blocks
        && blocks >= (ag_count - 1) * ag_blocks + 64
}

fn verify_checksum(pr: &mut Probe<'_>, mag: &Magic, sb: &[u8]) -> bool {
    let (version, features2) = (sb.be16(100), sb.be32(200));
    if version & 0x0f != 5 {
        return true;
    }
    if version & VERSION_MOREBITS == 0 || features2 & VERSION2_CRC == 0 {
        return false;
    }
    let sector_size = sb.be16(102);
    let Ok(Some(sector)) = pr.superblock(mag, sector_size.into()) else {
        return false;
    };
    let sum = !crc32c_excluding(!0, &sector, CHECKSUM_AT);
    pr.verify_checksum(sum.swap_bytes(), sb.be32(CHECKSUM_AT))
}

fn probe_xfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 272)? else {
        return Ok(false);
    };
    let block_size = sb.be32(4);
    // The product is one of 32 bits here, but not in EXFS.
    let extent = sb.be32(80).wrapping_mul(block_size);
    if !has_valid_sizes(&sb, extent.into()) || !verify_checksum(pr, mag, &sb) {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[108..120]);
    pr.set_uuid(&sb.bytes(32));
    let (blocks, log_start) = (sb.be64(8), sb.be64(48));
    let log_blocks = if log_start == 0 { 0 } else { sb.be32(96) };
    let available = blocks.wrapping_sub(log_blocks.into());
    pr.set_fssize(available.wrapping_mul(block_size.into()));
    pr.set_fslastblock(blocks);
    pr.set_fsblocksize(block_size);
    pr.set_block_size(sb.be16(102).into());
    Ok(true)
}

fn is_log_record(header: &[u8]) -> bool {
    let (version, len, format) = (header.be32(8), header.be32(12), header.be32(300));
    header.be32(0) == 0xfeed_babe
        && matches!(version, 1..=3)
        && (1..=i32::MAX as u32).contains(&len)
        && matches!(format, 1..=3)
}

fn probe_xfs_log(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(start) = pr.buffer(0, 256 * 1024)? else {
        return Ok(false);
    };
    for (i, sector) in start.as_chunks::<512>().0.iter().enumerate() {
        if sector.starts_with(b"XFSB") {
            return Ok(false);
        }
        if is_log_record(sector) {
            pr.set_uuid_as("LOGUUID", &sector.bytes(304));
            pr.set_magic(i as u64 * 512, &sector[..4]);
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) static XFS: IdInfo = IdInfo::new(
    "xfs",
    Usage::FILESYSTEM,
    probe_xfs,
    &[Magic::new(b"XFSB", 0, 0)],
);
pub(super) static XFS_LOG: IdInfo =
    IdInfo::new("xfs_external_log", Usage::OTHER, probe_xfs_log, &[]).min_size(10 * 1024 * 1024);
