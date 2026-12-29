use super::prelude::*;

const SUPERBLOCK_SIZE: u32 = 120;

fn probe_nvraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 2) * 512;
    let Some(nv) = pr.buffer(off, SUPERBLOCK_SIZE.into())? else {
        return Ok(false);
    };
    if !nv.starts_with(b"NVIDIA  ") || nv.le32(8) != SUPERBLOCK_SIZE / 4 {
        return Ok(false);
    }
    // All words together are zero, so with the checksum once more they are the checksum.
    let checksum = nv.le32(12);
    let words = nv.as_chunks::<4>().0;
    let sum = words
        .iter()
        .fold(checksum, |sum, w| sum.wrapping_add(u32::from_le_bytes(*w)));
    if !pr.verify_checksum(sum, checksum) {
        return Ok(false);
    }
    pr.set_version(nv.le16(16).to_string());
    pr.set_magic(off, &nv[..8]);
    Ok(true)
}

pub(super) static NVIDIA_RAID: IdInfo =
    IdInfo::new("nvidia_raid_member", Usage::RAID, probe_nvraid, &[]).min_size(0x10000);
