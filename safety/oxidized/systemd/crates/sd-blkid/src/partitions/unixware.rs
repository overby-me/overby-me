use super::prelude::*;

const LABEL_SECTOR: u64 = 29;
const VTOC_AT: usize = 156;
const SLICES_AT: usize = 216;
const VTOC_MAGIC: u32 = 0x600d_deee;
const TAG_UNUSED: u16 = 0;
const TAG_ENTIRE_DISK: u16 = 5;
const FLAG_VALID: u16 = 0x0200;

fn probe_unixware(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(label) = pr.sector(LABEL_SECTOR)? else {
        return Ok(false);
    };
    if label.le32(VTOC_AT) != VTOC_MAGIC {
        return Ok(false);
    }
    let Some(list) = list else {
        return Ok(true);
    };
    let table = list.add_table("unixware", LABEL_SECTOR * 512);
    // The first one is the whole disk.
    for slice in label[SLICES_AT..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(16)
        .skip(1)
    {
        let (tag, flags) = (slice.le16(0), slice.le16(2));
        let (start, size) = (slice.le32(4).into(), slice.le32(8).into());
        if matches!(tag, TAG_UNUSED | TAG_ENTIRE_DISK)
            || flags != FLAG_VALID
            || !list.is_within_parent(start, size)
        {
            continue;
        }
        let partition = list.add_partition(table, start, size);
        partition.kind = tag.into();
        partition.flags = flags.into();
    }
    Ok(true)
}

pub(super) static UNIXWARE: IdInfo = IdInfo {
    // Not on floppies
    min_size: 1024 * 1440 + 1,
    ..IdInfo::new(
        "unixware",
        probe_unixware,
        // It is at 4 of the label. libblkid mixes KiB with bytes and looks here, so it does not find these labels.
        &[Magic::new(b"\x0d\x60\xe5\xca", 14, 14838)],
    )
};
