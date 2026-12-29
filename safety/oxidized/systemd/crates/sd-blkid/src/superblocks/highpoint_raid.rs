use super::prelude::*;

const MAGIC_OK: u32 = 0x5a78_16f3;
const MAGIC_BAD: u32 = 0x5a78_16fd;

fn probe_highpoint45x(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let off = (pr.size / 512 - 11) * 512;
    let Some(magic) = pr.buffer(off, 4)? else {
        return Ok(false);
    };
    if !matches!(magic.le32(0), MAGIC_OK | MAGIC_BAD) {
        return Ok(false);
    }
    pr.set_magic(off, &magic);
    Ok(true)
}

fn probe_highpoint37x(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    Ok(pr.is_regular_file() || pr.is_wholedisk())
}

pub(super) static HIGHPOINT45X: IdInfo =
    IdInfo::new("hpt45x_raid_member", Usage::RAID, probe_highpoint45x, &[]).min_size(0x10000);
pub(super) static HIGHPOINT37X: IdInfo = IdInfo::new(
    "hpt37x_raid_member",
    Usage::RAID,
    probe_highpoint37x,
    &[
        Magic::new(b"\xf0\x16\x78\x5a", 4, 544),
        Magic::new(b"\xfd\x16\x78\x5a", 4, 544),
    ],
);
