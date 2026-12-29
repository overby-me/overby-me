use super::prelude::*;

/// As hints of the magic strings
const LITTLE: u32 = 0;
const BIG: u32 = 1;

fn probe_vxfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 44)? else {
        return Ok(false);
    };
    let is_big = mag.hint == BIG;
    let field = |at| if is_big { sb.be32(at) } else { sb.le32(at) };
    let (version, block_size) = (field(4).cast_signed(), field(32));
    pr.set_version(version.to_string());
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    pr.set_fsendianness(if is_big {
        &Endianness::Big
    } else {
        &Endianness::Little
    });
    Ok(true)
}

pub(super) static VXFS: IdInfo = IdInfo::new(
    "vxfs",
    Usage::FILESYSTEM,
    probe_vxfs,
    &[
        Magic::new(b"\xf5\xfc\x01\xa5", 1, 0).with_hint(LITTLE),
        Magic::new(b"\xa5\x01\xfc\xf5", 8, 0).with_hint(BIG),
    ],
);
