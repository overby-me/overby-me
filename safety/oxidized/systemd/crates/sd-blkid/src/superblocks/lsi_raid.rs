use super::prelude::*;

fn probe_lsiraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 1) * 512;
    let Some(lsi) = pr.buffer(off, 6)? else {
        return Ok(false);
    };
    if *lsi != *b"$XIDE$" {
        return Ok(false);
    }
    pr.set_magic(off, &lsi);
    Ok(true)
}

pub(super) static LSI_RAID: IdInfo =
    IdInfo::new("lsi_mega_raid_member", Usage::RAID, probe_lsiraid, &[]).min_size(0x10000);
