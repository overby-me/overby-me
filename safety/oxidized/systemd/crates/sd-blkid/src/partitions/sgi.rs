use super::prelude::*;

const PARTITIONS_AT: usize = 312;
const PARTITIONS: usize = 16;

fn probe_sgi(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(label) = pr.sector(0)? else {
        return Ok(false);
    };
    let words = label.as_chunks::<4>().0;
    let sum = words
        .iter()
        .fold(0u32, |sum, w| sum.wrapping_sub(u32::from_be_bytes(*w)));
    if !pr.verify_checksum(sum, 0) {
        return Ok(false);
    }
    let Some(list) = list else {
        return Ok(true);
    };
    let table = list.add_table("sgi", 0);
    for entry in &label[PARTITIONS_AT..].as_chunks::<12>().0[..PARTITIONS] {
        let (size, start, kind) = (entry.be32(0), entry.be32(4), entry.be32(8));
        if size == 0 {
            list.skip_partno();
        } else {
            let partition = list.add_partition(table, start.into(), size.into());
            partition.kind = kind.cast_signed();
        }
    }
    Ok(true)
}

pub(super) static SGI: IdInfo =
    IdInfo::new("sgi", probe_sgi, &[Magic::new(b"\x0b\xe5\xa9\x41", 0, 0)]);
