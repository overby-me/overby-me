use super::prelude::*;

const PARTITIONS_AT: usize = 444;
const MAX_PARTITIONS: u16 = 8;
const VTOC_SANITY: u32 = 0x600d_deee;
const TAG_WHOLE_DISK: u16 = 5;

fn probe_sun(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(label) = pr.sector(0)? else {
        return Ok(false);
    };
    let words = label.as_chunks::<2>().0;
    let sum = words.iter().fold(0, |sum, w| sum ^ u16::from_ne_bytes(*w));
    if !pr.verify_checksum(sum, 0) {
        return Ok(false);
    }
    let Some(list) = list else {
        return Ok(true);
    };
    let table = list.add_table("sun", 0);
    let (heads, sectors) = (label.be16(436), label.be16(438));
    let sectors_per_cylinder = u64::from(heads) * u64::from(sectors);

    // Types and flags are in another table, which old versions of Linux left empty.
    let (version, count, sanity) = (label.be32(128), label.be16(140), label.be32(188));
    let is_valid = sanity == VTOC_SANITY && version == 1 && count <= MAX_PARTITIONS;
    let is_empty = sanity == 0 && version == 0 && count == 0;
    let count = if is_valid { count } else { MAX_PARTITIONS };
    for i in 0..usize::from(count) {
        let entry = &label[PARTITIONS_AT + i * 8..][..8];
        let (start, size) = (
            u64::from(entry.be32(0)) * sectors_per_cylinder,
            entry.be32(4).into(),
        );
        let (kind, flags) = if is_valid || is_empty {
            (label.be16(142 + i * 4), label.be16(144 + i * 4))
        } else {
            (0, 0)
        };
        if kind == TAG_WHOLE_DISK || size == 0 {
            list.skip_partno();
            continue;
        }
        let partition = list.add_partition(table, start, size);
        partition.kind = kind.into();
        partition.flags = flags.into();
    }
    Ok(true)
}

pub(super) static SUN: IdInfo = IdInfo::new("sun", probe_sun, &[Magic::new(b"\xda\xbe", 0, 508)]);
