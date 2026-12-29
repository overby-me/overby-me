use super::prelude::*;

const MAGIC_AT: usize = 96;
const CHECKSUM_AT: usize = 318;

fn probe_silraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 1) * 512;
    let Some(sil) = pr.buffer(off, 512)? else {
        return Ok(false);
    };
    let disk_number = sil[278];
    if sil.le32(MAGIC_AT) != 0x2f00_0000 || disk_number >= 8 {
        return Ok(false);
    }
    let words = sil[..CHECKSUM_AT].as_chunks::<2>().0;
    let sum = words
        .iter()
        .fold(0u16, |sum, w| sum.wrapping_sub(u16::from_le_bytes(*w)));
    if !pr.verify_checksum(sum, sil.le16(CHECKSUM_AT)) {
        return Ok(false);
    }
    pr.set_version(format!("{}.{}", sil.le16(266), sil.le16(264)));
    pr.set_magic(off + MAGIC_AT as u64, &sil[MAGIC_AT..MAGIC_AT + 4]);
    Ok(true)
}

pub(super) static SILICON_RAID: IdInfo = IdInfo::new(
    "silicon_medley_raid_member",
    Usage::RAID,
    probe_silraid,
    &[],
)
.min_size(0x10000);
