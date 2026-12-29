use super::prelude::*;

const LABEL_SECTOR: u64 = 1;
const SLICES_AT: usize = 72;
const MAX_SLICES: u16 = 16;
const TAG_WHOLE_DISK: u16 = 5;

/// Slices of a partition of an MBR, that count from its start.
fn probe_solaris(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(label) = pr.sector(LABEL_SECTOR)? else {
        return Ok(false);
    };
    if label.le32(16) != 1 {
        return Ok(false);
    }
    let Some(list) = list else {
        return Ok(true);
    };
    let table = list.add_table("solaris", LABEL_SECTOR * 512);
    let base = list.parent().map_or(0, |p| p.start);
    // libblkid begins with the first one but counts from the second, so the last one is missing.
    let count = usize::from(label.le16(30).min(MAX_SLICES)).saturating_sub(1);
    for slice in &label[SLICES_AT..].as_chunks::<12>().0[..count] {
        let (tag, flags) = (slice.le16(0), slice.le16(2));
        let (start, size) = (base + u64::from(slice.le32(4)), slice.le32(8).into());
        if size == 0 || tag == TAG_WHOLE_DISK || !list.is_within_parent(start, size) {
            continue;
        }
        let partition = list.add_partition(table, start, size);
        partition.kind = tag.into();
        partition.flags = flags.into();
    }
    Ok(true)
}

pub(super) static SOLARIS_X86: IdInfo = IdInfo::new(
    "solaris",
    probe_solaris,
    &[Magic::new(b"\xee\xde\x0d\x60", 0, 512 + 12)],
);
