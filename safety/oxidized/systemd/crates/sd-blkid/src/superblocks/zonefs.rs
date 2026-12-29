use super::prelude::*;
use crate::checksum::crc32_excluding;

const BLOCK_SIZE: u32 = 4096;

fn probe_zonefs(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(sb) = pr.buffer(0, BLOCK_SIZE.into())? else {
        return Ok(false);
    };
    if !pr.verify_checksum(crc32_excluding(!0, &sb, 4, 0), sb.le32(4)) {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[8..40]);
    pr.set_uuid(&sb.bytes(40));
    pr.set_fsblocksize(BLOCK_SIZE);
    pr.set_block_size(BLOCK_SIZE);
    Ok(true)
}

pub(super) static ZONEFS: IdInfo = IdInfo::new(
    "zonefs",
    Usage::FILESYSTEM,
    probe_zonefs,
    &[Magic::new(b"SFOZ", 0, 0)],
);
