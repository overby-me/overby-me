use super::prelude::*;

const ENTRY_SIZE: u16 = 136;
const MAX_ENTRIES: u32 = 256;

fn is_entry(block: &[u8]) -> bool {
    matches!(block.be16(0), 0x504d | 0x5453)
}

/// The first block describes the drivers of the disk, and the map begins with the second one.
fn probe_mac(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(sector) = pr.sector(0)? else {
        return Ok(false);
    };
    let block_size = sector.be16(2);
    if block_size < ENTRY_SIZE {
        return Ok(false);
    }
    let block = |pr: &mut Probe<'_>, n: u32| {
        let block = pr.buffer(u64::from(n) * u64::from(block_size), block_size.into());
        block.map(|block| block.filter(|b| is_entry(b)))
    };
    let Some(first) = block(pr, 1)? else {
        return Ok(false);
    };
    let Some(list) = list else {
        return Ok(true);
    };
    let table = list.add_table("mac", 0);
    let factor = u64::from(block_size / 512);
    for n in 1..=first.be32(4).min(MAX_ENTRIES) {
        let Some(entry) = block(pr, n)? else {
            return Ok(false);
        };
        let (start, size) = (entry.be32(8), entry.be32(12));
        let partition =
            list.add_partition(table, u64::from(start) * factor, u64::from(size) * factor);
        partition.set_name(&entry[16..48]);
        partition.set_type_string(&entry[48..80]);
    }
    Ok(true)
}

pub(super) static MAC: IdInfo = IdInfo::new("mac", probe_mac, &[Magic::new(b"\x45\x52", 0, 0)]);
