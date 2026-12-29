use super::prelude::*;

fn probe_viaraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 1) * 512;
    let Some(via) = pr.buffer(off, 51)? else {
        return Ok(false);
    };
    let (version, checksum) = (via[2], via[50]);
    if via.le16(0) != 0xaa55 || version > 2 {
        return Ok(false);
    }
    let sum = via[..50].iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    if !pr.verify_checksum(sum, checksum) {
        return Ok(false);
    }
    pr.set_version(version.to_string());
    pr.set_magic(off, &via[..2]);
    Ok(true)
}

pub(super) static VIA_RAID: IdInfo =
    IdInfo::new("via_raid_member", Usage::RAID, probe_viaraid, &[]).min_size(0x10000);
