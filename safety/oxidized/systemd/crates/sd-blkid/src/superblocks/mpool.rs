use super::prelude::*;
use crate::checksum::crc32c;

const CHECKSUM_AT: usize = 62;

fn probe_mpool(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 66)? else {
        return Ok(false);
    };
    if !pr.verify_checksum(!crc32c(!0, &sb[..CHECKSUM_AT]), sb.le32(CHECKSUM_AT)) {
        return Ok(false);
    }
    pr.set_label(&sb[8..40]);
    pr.set_uuid(&sb.bytes(40));
    Ok(true)
}

pub(super) static MPOOL: IdInfo = IdInfo::new(
    "mpool",
    Usage::FILESYSTEM,
    probe_mpool,
    &[Magic::new(b"mpoolDev", 0, 0)],
);
