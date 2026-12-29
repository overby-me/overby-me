use super::prelude::*;

const BLOCK_SIZE: u32 = 1024;

fn probe_romfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 32)? else {
        return Ok(false);
    };
    let size = sb.be32(8);
    let Ok(Some(data)) = pr.superblock(mag, size.min(512).into()) else {
        return Ok(false);
    };
    let (words, []) = data.as_chunks::<4>() else {
        return Ok(false);
    };
    let sum = words
        .iter()
        .fold(0u32, |sum, w| sum.wrapping_add(u32::from_be_bytes(*w)));
    if !pr.verify_checksum(sum, 0) {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[16..32]);
    pr.set_fsblocksize(BLOCK_SIZE);
    pr.set_fssize(size.into());
    pr.set_block_size(BLOCK_SIZE);
    Ok(true)
}

pub(super) static ROMFS: IdInfo = IdInfo::new(
    "romfs",
    Usage::FILESYSTEM,
    probe_romfs,
    &[Magic::new(b"-rom1fs-", 0, 0)],
);
