//! FileVault 2 of Apple, in its CoreStorage

use super::prelude::*;
use crate::checksum::crc32c;

fn probe_cs_fvault2(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 512)? else {
        return Ok(false);
    };
    let (checksum, seed) = (sb.le32(0), sb.le32(4));
    let (version, checksum_algorithm) = (sb.le16(8), sb.le32(90));
    if version != 1
        || checksum_algorithm != 1
        || !pr.verify_checksum(crc32c(seed, &sb[8..]), checksum)
    {
        return Ok(false);
    }
    let (block_type, key_data_size, cipher) = (sb.le16(10), sb.le32(168), sb.le32(172));
    if block_type != 0x10 || key_data_size != 16 || cipher != 2 {
        return Ok(false);
    }
    pr.set_version(version.to_string());
    pr.set_uuid(&sb.bytes(304));
    Ok(true)
}

pub(super) static CS_FVAULT2: IdInfo = IdInfo::new(
    "cs_fvault2",
    Usage::CRYPTO,
    probe_cs_fvault2,
    &[Magic::new(b"CS", 0, 88)],
);
