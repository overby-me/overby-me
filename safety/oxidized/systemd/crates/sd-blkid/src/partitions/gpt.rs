use super::mbr;
use super::prelude::*;
use crate::bytes::swap_guid;
use crate::checksum::{crc32, crc32_excluding};
use crate::encode::{Encoding, to_utf8};
use crate::partitions::PartitionFlags;
use crate::probe::Bytes;

const PRIMARY_LBA: u64 = 1;
const SIGNATURE: &[u8] = b"EFI PART";
const HEADER_SIZE: u32 = 92;
const CHECKSUM_AT: usize = 16;
const ENTRY_SIZE: u32 = 128;

/// The header and the entries of one of the two copies, if everything in it is right.
fn read_header(pr: &mut Probe<'_>, lba: u64, last_lba: u64) -> Result<Option<(Bytes, Bytes)>> {
    let sector_size = pr.sector_size();
    let offset = |lba: u64| lba.wrapping_mul(sector_size.into());
    let Some(h) = pr.buffer(offset(lba), sector_size.into())? else {
        return Ok(None);
    };
    if h.len() < HEADER_SIZE as usize || !h.starts_with(SIGNATURE) {
        return Ok(None);
    }
    let header_size = h.le32(12);
    if !(HEADER_SIZE..=sector_size).contains(&header_size) {
        return Ok(None);
    }
    let sum = !crc32_excluding(!0, &h[..header_size as usize], CHECKSUM_AT, 0);
    if !pr.verify_checksum(sum, h.le32(CHECKSUM_AT)) || h.le64(24) != lba {
        return Ok(None);
    }
    let (first_usable, last_usable) = (h.le64(40), h.le64(48));
    let is_within = first_usable <= last_usable && last_usable <= last_lba;
    if !is_within || first_usable < lba && lba < last_usable {
        return Ok(None);
    }
    let (count, entry_size) = (h.le32(80), h.le32(84));
    let size = u64::from(count) * u64::from(entry_size);
    if size == 0 || size >= u32::MAX.into() || entry_size != ENTRY_SIZE {
        return Ok(None);
    }
    let Some(entries) = pr.buffer(offset(h.le64(72)), size)? else {
        return Ok(None);
    };
    if !pr.verify_checksum(!crc32(!0, &entries), h.le32(88)) {
        return Ok(None);
    }
    Ok(Some((h, entries)))
}

fn last_lba(pr: &mut Probe<'_>) -> Option<u64> {
    (pr.size / u64::from(pr.sector_size())).checked_sub(1)
}

fn has_protective_mbr(pr: &mut Probe<'_>) -> Result<bool> {
    let sector = pr.sector(0)?;
    Ok(sector.is_some_and(|s| {
        mbr::has_signature(&s) && mbr::entries(&s).iter().any(|e| e.kind == mbr::GPT)
    }))
}

fn probe_gpt(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(last_lba) = last_lba(pr) else {
        return Ok(false);
    };
    if !pr.partition_flags.contains(PartitionFlags::FORCE_GPT) && !has_protective_mbr(pr)? {
        return Ok(false);
    }
    let mut lba = PRIMARY_LBA;
    let mut header = read_header(pr, lba, last_lba)?;
    if header.is_none() {
        lba = last_lba;
        header = read_header(pr, lba, last_lba)?;
    }
    let Some((h, entries)) = header else {
        return Ok(false);
    };
    let offset = lba * u64::from(pr.sector_size());
    pr.use_wiped(offset, 8);
    pr.set_magic(offset, SIGNATURE);
    let disk_id = swap_guid(h.bytes(56));
    let Some(list) = list else {
        pr.set_table_uuid(&disk_id);
        return Ok(true);
    };

    let table = list.add_table("gpt", offset);
    list.tables[table].id = crate::bytes::unparse_uuid(&disk_id);
    let factor = u64::from(pr.sector_size() / 512);
    let (first_usable, last_usable) = (h.le64(40), h.le64(48));
    for entry in entries.as_chunks::<{ ENTRY_SIZE as usize }>().0 {
        let kind: [u8; 16] = entry.bytes(0);
        let (start, end) = (entry.le64(32), entry.le64(40));
        if kind == [0; 16] || start < first_usable || end > last_usable {
            list.skip_partno();
            continue;
        }
        let size = end.wrapping_sub(start).wrapping_add(1);
        let (start, size) = (start.wrapping_mul(factor), size.wrapping_mul(factor));
        let partition = list.add_partition(table, start, size);
        partition.set_name(&to_utf8(Encoding::Utf16Le, &entry[56..128], 128));
        partition.uuid = crate::bytes::unparse_uuid(&swap_guid(entry.bytes(16)));
        partition.set_type_uuid(&swap_guid(kind));
        partition.flags = entry.le64(48);
    }
    Ok(true)
}

/// A protective MBR that has nothing left to protect.
fn probe_pmbr(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    _: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(last_lba) = last_lba(pr) else {
        return Ok(false);
    };
    let mut is_missing = |lba| !matches!(read_header(pr, lba, last_lba), Ok(Some(_)));
    let is_alone = is_missing(PRIMARY_LBA) && is_missing(last_lba);
    Ok(is_alone && has_protective_mbr(pr) == Ok(true))
}

/// Without a magic string, since the MBR is optional and the primary header may be damaged.
pub(super) static GPT: IdInfo = IdInfo::new("gpt", probe_gpt, &[]);
pub(super) static PMBR: IdInfo =
    IdInfo::new("PMBR", probe_pmbr, &[Magic::new(b"\x55\xaa", 0, 510)]);
