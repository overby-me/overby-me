use super::mbr;
use super::prelude::*;

/// The table is that of an MBR, so only the type of the partition that it is in tells.
fn probe_minix(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(sector) = pr.sector(0)? else {
        return Ok(false);
    };
    let Some(list) = list.filter(|l| l.parent().is_some_and(|p| p.kind == mbr::MINIX)) else {
        return Ok(false);
    };
    let table = list.add_table("minix", mbr::TABLE_AT as u64);
    for entry in mbr::entries(&sector) {
        let (start, size) = (entry.start.into(), entry.size.into());
        if i32::from(entry.kind) == mbr::MINIX && list.is_within_parent(start, size) {
            let partition = list.add_partition(table, start, size);
            partition.kind = entry.kind.into();
            partition.flags = entry.boot_indicator.into();
        }
    }
    Ok(true)
}

pub(super) static MINIX: IdInfo =
    IdInfo::new("minix", probe_minix, &[Magic::new(b"\x55\xaa", 0, 510)]);
