use super::prelude::*;
use crate::checksum::crc32;

fn probe_ubifs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 4096)? else {
        return Ok(false);
    };
    if !pr.verify_checksum(crc32(!0, &sb[8..]), sb.le32(4)) {
        return Ok(false);
    }
    pr.set_uuid(&sb.bytes(108));
    let (format, ro_compat) = (sb.le32(80).cast_signed(), sb.le32(124).cast_signed());
    pr.set_version(format!("w{format}r{ro_compat}"));
    let (erase_block_size, erase_blocks) = (sb.le32(36), sb.le32(40));
    pr.set_fssize(u64::from(erase_block_size) * u64::from(erase_blocks));
    Ok(true)
}

pub(super) static UBIFS: IdInfo = IdInfo::new(
    "ubifs",
    Usage::FILESYSTEM,
    probe_ubifs,
    &[Magic::new(b"\x31\x18\x10\x06", 0, 0)],
);
