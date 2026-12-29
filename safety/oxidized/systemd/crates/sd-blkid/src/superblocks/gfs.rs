use super::prelude::*;
use crate::probe::Bytes;

/// The superblock, and the versions of its format and of the one that hosts agree on
fn read_super(pr: &mut Probe<'_>, mag: &Magic) -> Result<Option<(Bytes, u32, u32)>> {
    let sb = pr.superblock(mag, 272)?;
    Ok(sb.map(|sb| {
        let (format, multihost) = (sb.be32(24), sb.be32(28));
        (sb, format, multihost)
    }))
}

fn set_label_and_uuid(pr: &mut Probe<'_>, sb: &[u8]) {
    pr.set_label_if_any(&sb[160..224]);
    pr.set_uuid(&sb.bytes(256));
}

fn probe_gfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some((sb, 1309, 1401)) = read_super(pr, mag)? else {
        return Ok(false);
    };
    set_label_and_uuid(pr, &sb);
    Ok(true)
}

fn probe_gfs2(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some((sb, 1800..1900, 1900..2000)) = read_super(pr, mag)? else {
        return Ok(false);
    };
    set_label_and_uuid(pr, &sb);
    pr.set_version("1");
    let block_size = sb.be32(36);
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok(true)
}

const MAGICS: &[Magic] = &[Magic::new(b"\x01\x16\x19\x70", 64, 0)];
const MIN_SIZE: u64 = 32 * 1024 * 1024;

pub(super) static GFS: IdInfo =
    IdInfo::new("gfs", Usage::FILESYSTEM, probe_gfs, MAGICS).min_size(MIN_SIZE);
pub(super) static GFS2: IdInfo =
    IdInfo::new("gfs2", Usage::FILESYSTEM, probe_gfs2, MAGICS).min_size(MIN_SIZE);
