use super::mbr;
use super::prelude::*;

const MAGIC: &[u8] = b"\x57\x45\x56\x82";
const LABEL_SIZE: usize = 404;
const CHECKSUM_AT: usize = 136;
const PARTITIONS_AT: usize = 148;
const MAX_PARTITIONS: usize = 16;

/// FreeBSD, NetBSD and OpenBSD have the same label. The type of the partition that it is in tells them apart.
fn probe_bsd(
    pr: &mut Probe<'_>,
    mag: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(list) = list else {
        return Ok(false);
    };
    let Some(label) = pr.buffer(mag.sboff, LABEL_SIZE as u64)? else {
        return Ok(false);
    };
    let checksum = label.le16(CHECKSUM_AT);
    let words = label.as_chunks::<2>().0;
    let sum = words
        .iter()
        .fold(checksum, |sum, w| sum ^ u16::from_le_bytes(*w));
    if !pr.verify_checksum(sum, checksum) {
        return Ok(false);
    }

    let parent = list.parent().map(|p| (p.kind, p.start, p.size));
    let mut absolute_offset = 0;
    let kind = match parent {
        Some((mbr::FREEBSD, start, _)) => {
            absolute_offset = start;
            "freebsd"
        }
        Some((mbr::NETBSD, ..)) => "netbsd",
        Some((mbr::OPENBSD, ..)) => "openbsd",
        _ => "bsd",
    };
    let table = list.add_table(kind, mag.sboff);
    let count = usize::from(label.le16(138)).min(MAX_PARTITIONS);
    let entries = label[PARTITIONS_AT..].as_chunks::<16>().0;
    // Since version 10 of FreeBSD the offsets are relative. The third entry is the whole disk, so it tells.
    let is_relative = absolute_offset != 0 && count >= 3 && entries[2].le32(4) == 0;
    for entry in &entries[..count] {
        let (size, start, kind) = (entry.le32(0).into(), entry.le32(4), entry[12]);
        let mut start = u64::from(start);
        if kind == 0 {
            continue;
        }
        if is_relative {
            start += absolute_offset;
        }
        let is_parent = parent.is_some_and(|(_, s, len)| (s, len) == (start, size));
        if !is_parent && list.is_within_parent(start, size) {
            list.add_partition(table, start, size).kind = kind.into();
        }
    }
    Ok(true)
}

/// Where the label is depends on the architecture.
pub(super) static BSD: IdInfo = IdInfo::new(
    "bsd",
    probe_bsd,
    &[
        Magic::new(MAGIC, 0, 512),
        Magic::new(MAGIC, 0, 64),
        Magic::new(MAGIC, 0, 128),
    ],
);
