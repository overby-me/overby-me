use super::prelude::*;
use crate::checksum::crc32c_excluding;

const SUPER_OFFSET: u32 = 1024;
const FEATURE_SB_CHECKSUM: u32 = 1;

fn verify_checksum(pr: &mut Probe<'_>, mag: &Magic, sb: &[u8], block_size: u32) -> bool {
    if sb.le32(8) & FEATURE_SB_CHECKSUM == 0 {
        return true;
    }
    // The rest of the block that the superblock is in
    let Some(len) = block_size.checked_sub(SUPER_OFFSET).filter(|len| *len > 0) else {
        return false;
    };
    let Ok(Some(data)) = pr.superblock(mag, len.into()) else {
        return false;
    };
    pr.verify_checksum(crc32c_excluding(!0, &data, 4), sb.le32(4))
}

fn probe_erofs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 128)? else {
        return Ok(false);
    };
    let block_size = match sb[12] {
        bits @ 9..=16 => 1 << bits,
        _ => return Ok(false),
    };
    if !verify_checksum(pr, mag, &sb, block_size) {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[64..80]);
    pr.set_uuid(&sb.bytes(48));
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    pr.set_fssize(u64::from(block_size) * u64::from(sb.le32(36)));
    Ok(true)
}

pub(super) static EROFS: IdInfo = IdInfo::new(
    "erofs",
    Usage::FILESYSTEM,
    probe_erofs,
    &[Magic::new(b"\xe2\xe1\xf5\xe0", 1, 0)],
);
