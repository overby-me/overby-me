use super::prelude::*;

const LABEL_SIZE: usize = 72;
const LABEL_SECTOR: u64 = (16384 - LABEL_SIZE as u64) >> 9;
const LABEL_AT: usize = 512 - LABEL_SIZE;
const MAGIC: i32 = 0x0003_2957;

fn probe_ultrix(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(sector) = pr.sector(LABEL_SECTOR)? else {
        return Ok(false);
    };
    let label = &sector[LABEL_AT..];
    if label.le32(0).cast_signed() != MAGIC || label.le32(4) != 1 {
        return Ok(false);
    }
    // What is reported is not what is there: these three bytes are in another order.
    pr.set_magic(LABEL_SECTOR * 512 + LABEL_AT as u64, b"\x02\x29\x57");
    let Some(list) = list else {
        return Ok(true);
    };
    let table = list.add_table("ultrix", 0);
    for entry in label[8..].as_chunks::<8>().0 {
        let (size, start) = (entry.le32(0).cast_signed(), entry.le32(4));
        if size == 0 {
            list.skip_partno();
        } else {
            list.add_partition(table, start.into(), i64::from(size).cast_unsigned());
        }
    }
    Ok(true)
}

pub(super) static ULTRIX: IdInfo = IdInfo::new("ultrix", probe_ultrix, &[]);
