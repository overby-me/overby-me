use super::prelude::*;
use crate::checksum::crc32;

fn probe_ubi(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(header) = pr.superblock(mag, 64)? else {
        return Ok(false);
    };
    if !pr.verify_checksum(crc32(!0, &header[..60]), header.be32(60)) {
        return Ok(false);
    }
    let version = header[4];
    pr.set_version(version.to_string());
    pr.set_formatted_uuid(&header[24..28], header.be32(24).to_string());
    Ok(true)
}

pub(super) static UBI: IdInfo =
    IdInfo::new("ubi", Usage::RAID, probe_ubi, &[Magic::new(b"UBI#", 0, 0)]);
