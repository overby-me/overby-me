use super::prelude::*;

/// As hints of the magic strings
const VERSION_08: u32 = 8;
const VERSION_09: u32 = 9;

fn probe_drbd(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(md) = pr.superblock(mag, 4096)? else {
        return Ok(false);
    };
    let (padding, id, version) = if mag.hint == VERSION_08 {
        (100, 40, "v08")
    } else {
        (1392, 48, "v09")
    };
    let bytes_per_bit = md.be32(80);
    if bytes_per_bit != 4096 || md[padding..].iter().any(|b| *b != 0) {
        return Ok(false);
    }
    pr.set_formatted_uuid(&md[id..id + 8], format!("{:x}", md.be64(id)));
    pr.set_version(version);
    Ok(true)
}

pub(super) static DRBD: IdInfo = IdInfo::new(
    "drbd",
    Usage::RAID,
    probe_drbd,
    &[
        Magic::new(b"\x83\x74\x02\x6b", -4, 60).with_hint(VERSION_08),
        Magic::new(b"\x83\x74\x02\x6c", -4, 60).with_hint(VERSION_08),
        Magic::new(b"\x83\x74\x02\x6d", -4, 60).with_hint(VERSION_09),
    ],
)
.min_size(0x10000);
