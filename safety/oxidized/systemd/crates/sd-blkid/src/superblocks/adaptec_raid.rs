use super::prelude::*;

fn probe_adraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 1) * 512;
    let Some(ad) = pr.buffer(off, 512)? else {
        return Ok(false);
    };
    if &ad[256..260] != b"DPTM" || ad.be32(0) != 0x37fc_4d1e {
        return Ok(false);
    }
    let version = ad[63];
    pr.set_version(version.to_string());
    pr.set_magic(off, &ad[..4]);
    Ok(true)
}

pub(super) static ADAPTEC_RAID: IdInfo =
    IdInfo::new("adaptec_raid_member", Usage::RAID, probe_adraid, &[]).min_size(0x10000);
