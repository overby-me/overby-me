use super::prelude::*;
use super::xfs::has_valid_sizes;

fn probe_exfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 160)? else {
        return Ok(false);
    };
    let block_size = sb.be32(4);
    let extent = u64::from(sb.be32(80)) * u64::from(block_size);
    if !has_valid_sizes(&sb, extent) {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[108..120]);
    pr.set_uuid(&sb.bytes(32));
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok(true)
}

pub(super) static EXFS: IdInfo = IdInfo::new(
    "exfs",
    Usage::FILESYSTEM,
    probe_exfs,
    &[Magic::new(b"EXFS", 0, 0)],
);
