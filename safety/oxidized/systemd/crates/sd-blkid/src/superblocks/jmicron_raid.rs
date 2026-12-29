use super::prelude::*;

fn probe_jmraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 1) * 512;
    let Some(jm) = pr.buffer(off, 128)? else {
        return Ok(false);
    };
    if !jm.starts_with(b"JM") {
        return Ok(false);
    }
    let words = jm.as_chunks::<2>().0;
    let sum = words
        .iter()
        .fold(0u16, |sum, w| sum.wrapping_add(u16::from_le_bytes(*w)));
    let mode = jm[48];
    if !pr.verify_checksum(sum <= 1, true) || mode > 5 {
        return Ok(false);
    }
    let [minor, major] = [jm[2], jm[3]];
    pr.set_version(format!("{major}.{minor}"));
    pr.set_magic(off, &jm[..2]);
    Ok(true)
}

pub(super) static JMICRON_RAID: IdInfo =
    IdInfo::new("jmicron_raid_member", Usage::RAID, probe_jmraid, &[]).min_size(0x10000);
