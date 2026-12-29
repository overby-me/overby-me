use super::prelude::*;
use crate::checksum::crc32_excluding;

const FLAG_FSID_VERSION_2: u32 = 1;
const CHECKSUM_AT: usize = 32;

/// As hints of the magic strings
const LITTLE: u32 = 0;
const BIG: u32 = 1;

fn probe_cramfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 64)? else {
        return Ok(false);
    };
    let is_big = mag.hint == BIG;
    let field = |at| if is_big { sb.be32(at) } else { sb.le32(at) };
    let (size, flags, checksum) = (field(4), field(8), field(CHECKSUM_AT));
    let is_v2 = flags & FLAG_FSID_VERSION_2 != 0;
    if is_v2 {
        if !(64..=1 << 16).contains(&size) {
            return Ok(false);
        }
        let Ok(Some(data)) = pr.superblock(mag, size.into()) else {
            return Ok(false);
        };
        if !pr.verify_checksum(!crc32_excluding(!0, &data, CHECKSUM_AT, 0), checksum) {
            return Ok(false);
        }
    }
    pr.set_label(&sb[48..64]);
    pr.set_fssize(size.into());
    pr.set_version(if is_v2 { "2" } else { "1" });
    pr.set_fsendianness(if is_big {
        &Endianness::Big
    } else {
        &Endianness::Little
    });
    Ok(true)
}

pub(super) static CRAMFS: IdInfo = IdInfo::new(
    "cramfs",
    Usage::FILESYSTEM,
    probe_cramfs,
    &[
        Magic::new(b"\x45\x3d\xcd\x28", 0, 0).with_hint(LITTLE),
        Magic::new(b"\x28\xcd\x3d\x45", 0, 0).with_hint(BIG),
    ],
);
