use super::prelude::*;

const BLOCK_SIZE: u32 = 4096;
const TYPE_CONTAINER_SUPERBLOCK: u16 = 1;

fn fletcher64(data: &[u8]) -> u64 {
    const M: u64 = u32::MAX as u64;
    let words = data.as_chunks::<4>().0;
    let (low, high) = words.iter().fold((0, 0), |(low, high), w| {
        let low = low + u64::from(u32::from_le_bytes(*w));
        (low, high + low)
    });
    let check_low = !((low + high) % M) & M;
    let check_high = !((low + check_low) % M);
    check_high << 32 | check_low
}

fn probe_apfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 4096)? else {
        return Ok(false);
    };
    let (kind, subtype, padding) = (sb.le16(24), sb.le16(28), sb.le16(30));
    if !pr.verify_checksum(fletcher64(&sb[8..]), sb.le64(0))
        || kind != TYPE_CONTAINER_SUPERBLOCK
        || subtype != 0
        || padding != 0
        || sb.le32(36) != BLOCK_SIZE
    {
        return Ok(false);
    }
    pr.set_uuid(&sb.bytes(72));
    pr.set_fsblocksize(BLOCK_SIZE);
    pr.set_block_size(BLOCK_SIZE);
    Ok(true)
}

pub(super) static APFS: IdInfo = IdInfo::new(
    "apfs",
    Usage::FILESYSTEM,
    probe_apfs,
    &[Magic::new(b"NXSB", 0, 32)],
);
