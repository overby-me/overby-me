use super::prelude::*;

fn probe_squashfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 96)? else {
        return Ok(false);
    };
    let (major, minor, block_size) = (sb.le16(28), sb.le16(30), sb.le32(12));
    if major < 4 {
        return Ok(false);
    }
    pr.set_version(format!("{major}.{minor}"));
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    pr.set_fssize(sb.le64(40));
    Ok(true)
}

/// Older versions have the byte order of the machine that made them.
fn probe_squashfs3(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 96)? else {
        return Ok(false);
    };
    let is_big = mag.magic == b"sqsh";
    let field = |at| if is_big { sb.be16(at) } else { sb.le16(at) };
    let (major, minor) = (field(28), field(30));
    if major > 3 {
        return Ok(false);
    }
    pr.set_version(format!("{major}.{minor}"));
    pr.set_fsblocksize(1024);
    pr.set_block_size(1024);
    pr.set_fsendianness(if is_big {
        &Endianness::Big
    } else {
        &Endianness::Little
    });
    Ok(true)
}

pub(super) static SQUASHFS: IdInfo = IdInfo::new(
    "squashfs",
    Usage::FILESYSTEM,
    probe_squashfs,
    &[Magic::new(b"hsqs", 0, 0)],
);
pub(super) static SQUASHFS3: IdInfo = IdInfo::new(
    "squashfs3",
    Usage::FILESYSTEM,
    probe_squashfs3,
    &[Magic::new(b"sqsh", 0, 0), Magic::new(b"hsqs", 0, 0)],
);
