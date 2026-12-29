use super::prelude::*;
use crate::checksum::crc32c;

const MAGIC: &[u8] = b"!Stra0tis\x86\xff\x02^\x41rh";
const SECTOR: usize = 512;
/// There are two copies, and other things behind them.
const COPIES: [usize; 2] = [SECTOR, SECTOR * 9];
const AREA_SIZE: u64 = 16 * 512;

fn format_uuid(id: &[u8]) -> Vec<u8> {
    let parts = [&id[..8], &id[8..12], &id[12..16], &id[16..20], &id[20..32]];
    parts.join(&b'-')
}

fn probe_stratis(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(area) = pr.buffer(0, AREA_SIZE)? else {
        return Ok(false);
    };
    let mut copies = COPIES.iter().map(|at| &area[*at..][..SECTOR]);
    let Some(sb) = copies.find(|sb| !crc32c(!0, &sb[4..]) == sb.le32(0)) else {
        return Ok(false);
    };
    let mut id = format_uuid(&sb[64..96]);
    id.push(0);
    pr.set_text_uuid(&id);
    pr.set_value("POOL_UUID", format_uuid(&sb[32..64]));
    pr.set_value("BLOCKDEV_SECTORS", sb.le64(20).to_string());
    pr.set_value("BLOCKDEV_INITTIME", sb.le64(120).to_string());
    Ok(true)
}

pub(super) static STRATIS: IdInfo = IdInfo::new(
    "stratis",
    Usage::RAID,
    probe_stratis,
    &[
        Magic::new(MAGIC, 0, COPIES[0] as u64 + 4),
        Magic::new(MAGIC, 0, COPIES[1] as u64 + 4),
    ],
)
.min_size(AREA_SIZE);
