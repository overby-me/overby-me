use super::prelude::*;
use crate::probe::Bytes;

const MAX_CLUSTER_SIZE: u32 = 2 * 1024 * 1024;
/// The number of the record that has the label
const RECORD_VOLUME: u64 = 3;
const ATTRIBUTE_HEADER_SIZE: usize = 22;
const ATTRIBUTE_VOLUME_NAME: u32 = 0x60;
const ATTRIBUTE_END: u32 = 0xffff_ffff;

struct Ntfs {
    boot: Bytes,
    sectors_per_cluster: u32,
    volume_record: Bytes,
}

fn read_ntfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<Option<Ntfs>> {
    let Some(boot) = pr.superblock(mag, 84)? else {
        return Ok(None);
    };
    let sector_size = u32::from(boot.le16(11));
    if !sector_size.is_power_of_two() || !(256..=4096).contains(&sector_size) {
        return Ok(None);
    }
    let sectors_per_cluster = match boot[13] {
        n @ (1 | 2 | 4 | 8 | 16 | 32 | 64 | 128) => n.into(),
        n @ 240..=249 => 1 << (256 - u32::from(n)),
        _ => return Ok(None),
    };
    // What FAT has there is zero: reserved sectors, FATs, root entries, sectors, sectors of a FAT, large sectors.
    let is_not_fat =
        boot[14..21].iter().all(|b| *b == 0) && boot.le16(22) == 0 && boot.le32(32) == 0;
    if sector_size * sectors_per_cluster > MAX_CLUSTER_SIZE || !is_not_fat {
        return Ok(None);
    }
    let record_size = match boot[64].cast_signed() {
        n @ (1 | 2 | 4 | 8 | 16 | 32 | 64) => n as u32 * sectors_per_cluster * sector_size,
        n @ -30..=-9 => 1 << -i32::from(n),
        _ => return Ok(None),
    };
    let clusters = boot.le64(40) / u64::from(sectors_per_cluster);
    let (mft, mft_mirror) = (boot.le64(48), boot.le64(56));
    if mft > clusters || mft_mirror > clusters {
        return Ok(None);
    }
    let off = mft.wrapping_mul((sector_size * sectors_per_cluster).into());
    let mut volume_record = None;
    for record in [0, RECORD_VOLUME] {
        let at = off.wrapping_add(record * u64::from(record_size));
        volume_record = pr
            .buffer(at, record_size.into())?
            .filter(|b| b.starts_with(b"FILE"));
        if volume_record.is_none() {
            break;
        }
    }
    Ok(volume_record.map(|volume_record| Ntfs {
        boot,
        sectors_per_cluster,
        volume_record,
    }))
}

fn find_label(record: &[u8]) -> Option<&[u8]> {
    let allocated = record.le32(28) as usize;
    let mut at = usize::from(record.le16(20));
    while at + ATTRIBUTE_HEADER_SIZE <= record.len() && at <= allocated {
        let attribute = &record[at..];
        let (kind, len) = (attribute.le32(0), attribute.le32(4) as usize);
        if len == 0 || kind == ATTRIBUTE_END {
            break;
        }
        if kind == ATTRIBUTE_VOLUME_NAME {
            let (value_len, value_at) = (attribute.le32(16) as usize, attribute.le16(20).into());
            return attribute.get(value_at..)?.get(..value_len);
        }
        at += len;
    }
    None
}

fn probe_ntfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(ntfs) = read_ntfs(pr, mag)? else {
        return Ok(false);
    };
    if let Some(label) = find_label(&ntfs.volume_record) {
        pr.set_utf8_label(label, Encoding::Utf16Le);
    }
    let sector_size = u32::from(ntfs.boot.le16(11));
    pr.set_fsblocksize(sector_size * ntfs.sectors_per_cluster);
    pr.set_block_size(sector_size);
    pr.set_fssize(ntfs.boot.le64(40).wrapping_mul(sector_size.into()));
    let serial = format!("{:016X}", ntfs.boot.le64(72));
    pr.set_formatted_uuid(&ntfs.boot[72..80], serial);
    Ok(true)
}

/// A boot sector has the same signature as an MBR.
pub(crate) fn is_ntfs(pr: &mut Probe<'_>) -> Result<bool> {
    let Some((_, mag)) = pr.find_magic(NTFS.magics)? else {
        return Ok(false);
    };
    Ok(matches!(read_ntfs(pr, mag), Ok(Some(_))))
}

pub(super) static NTFS: IdInfo = IdInfo::new(
    "ntfs",
    Usage::FILESYSTEM,
    probe_ntfs,
    &[Magic::new(b"NTFS    ", 0, 3)],
);
