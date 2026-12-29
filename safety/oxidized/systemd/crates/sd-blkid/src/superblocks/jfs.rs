use super::prelude::*;

fn probe_jfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 184)? else {
        return Ok(false);
    };
    let (block_size, block_log, factor_log) = (sb.le32(16), sb.le16(20), sb.le16(22));
    let (sector_size, sector_log) = (sb.le32(24), sb.le16(28));
    if block_log > 31
        || sector_log > 31
        || block_size != 1 << block_log
        || sector_size != 1 << sector_log
        || block_log.checked_sub(sector_log) != Some(factor_log)
    {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[152..168]);
    pr.set_uuid(&sb.bytes(136));
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok(true)
}

pub(super) static JFS: IdInfo = IdInfo::new(
    "jfs",
    Usage::FILESYSTEM,
    probe_jfs,
    &[Magic::new(b"JFS1", 32, 0)],
)
.min_size(16 * 1024 * 1024);
