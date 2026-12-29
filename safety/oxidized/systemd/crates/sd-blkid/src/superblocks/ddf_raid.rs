use super::prelude::*;
use crate::checksum::crc32_excluding;

const DDF_MAGIC: &[u8] = b"\xde\x11\xde\x11";

fn probe_ddf(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let mut found = None;
    for from_end in [1, 257] {
        let off = (pr.size / 512 - from_end) * 512;
        let Some(ddf) = pr.buffer(off, 512)? else {
            return Ok(false);
        };
        if ddf.starts_with(DDF_MAGIC)
            && pr.verify_checksum(crc32_excluding(0, &ddf, 4, 0xff), ddf.be32(4))
        {
            found = Some((off, ddf));
            break;
        }
    }
    let Some((off, ddf)) = found else {
        return Ok(false);
    };
    let lba = ddf.be64(96);
    if lba > 0 && pr.buffer(lba << 9, 4)?.is_none_or(|b| *b != ddf[..4]) {
        return Ok(false);
    }
    pr.set_text_uuid(&ddf[8..32]);
    pr.set_version(until_nul(&ddf[32..40]));
    pr.set_magic(off, &ddf[..4]);
    Ok(true)
}

pub(super) static DDF_RAID: IdInfo =
    IdInfo::new("ddf_raid_member", Usage::RAID, probe_ddf, &[]).min_size(0x30000);
