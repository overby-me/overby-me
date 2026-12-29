use super::prelude::*;

const SIGNATURE: &[u8] = b"Intel Raid ISM Cfg Sig. ";

fn probe_iswraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let sector_size = u64::from(pr.sector_size());
    let off = (pr.size / sector_size)
        .wrapping_sub(2)
        .wrapping_mul(sector_size);
    let Some(isw) = pr.buffer(off, 48)? else {
        return Ok(false);
    };
    if !isw.starts_with(SIGNATURE) {
        return Ok(false);
    }
    // Eight bytes in the format, but nothing says that they end there.
    let version = until_nul(isw.and_beyond(SIGNATURE.len()));
    let mut padded = vec![b' '; 6usize.saturating_sub(version.len())];
    padded.extend_from_slice(version);
    pr.set_version(padded);
    pr.set_magic(off, &isw[..32]);
    Ok(true)
}

pub(super) static ISW_RAID: IdInfo =
    IdInfo::new("isw_raid_member", Usage::RAID, probe_iswraid, &[]).min_size(0x10000);
