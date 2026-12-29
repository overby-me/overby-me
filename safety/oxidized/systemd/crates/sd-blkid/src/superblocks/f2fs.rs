use super::prelude::*;
use crate::checksum::crc32;

const MAGIC: u32 = 0xf2f5_2010;

fn verify_checksum(pr: &mut Probe<'_>, mag: &Magic, checksum_offset: u32) -> bool {
    if checksum_offset == 0 {
        return true;
    }
    if !checksum_offset.is_multiple_of(4) || checksum_offset > 4096 - 4 {
        return false;
    }
    let len = u64::from(checksum_offset);
    let Ok(Some(data)) = pr.superblock(mag, len + 4) else {
        return false;
    };
    let (data, expected) = data.split_at(checksum_offset as usize);
    pr.verify_checksum(crc32(MAGIC, data), expected.le32(0))
}

fn probe_f2fs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 1148)? else {
        return Ok(false);
    };
    let (major, minor) = (sb.le16(4), sb.le16(6));
    // The layout of this one is not known.
    if (major, minor) == (1, 0) {
        return Ok(true);
    }
    if !verify_checksum(pr, mag, sb.le32(32)) {
        return Ok(false);
    }
    if sb[124] != 0 {
        pr.set_utf8_label(&sb[124..1148], Encoding::Utf16Le);
    }
    pr.set_uuid(&sb.bytes(108));
    pr.set_version(format!("{major}.{minor}"));
    let block_size_log = sb.le32(16);
    if block_size_log <= 16 {
        let block_size = 1 << block_size_log;
        pr.set_fsblocksize(block_size);
        pr.set_block_size(block_size);
        pr.set_fssize(sb.le64(36).wrapping_mul(block_size.into()));
    }
    Ok(true)
}

pub(super) static F2FS: IdInfo = IdInfo::new(
    "f2fs",
    Usage::FILESYSTEM,
    probe_f2fs,
    &[Magic::new(b"\x10\x20\xf5\xf2", 1, 0)],
);
