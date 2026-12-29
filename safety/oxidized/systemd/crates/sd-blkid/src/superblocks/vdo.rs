use super::prelude::*;

fn probe_vdo(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 56)? else {
        return Ok(false);
    };
    pr.set_uuid(&sb.bytes(40));
    Ok(true)
}

pub(super) static VDO: IdInfo = IdInfo::new(
    "vdo",
    Usage::OTHER,
    probe_vdo,
    &[Magic::new(b"dmvdo001", 0, 0)],
);
