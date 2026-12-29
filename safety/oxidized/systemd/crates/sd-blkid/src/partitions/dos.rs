use super::prelude::*;
use super::{aix, bsd, mbr, minix, solaris_x86, unixware};
use crate::superblocks::exfat::is_exfat;
use crate::superblocks::ntfs::is_ntfs;
use crate::superblocks::vfat::is_vfat;

/// Of extended partitions in a row without data in them
const MAX_WITHOUT_DATA: u32 = 100;
/// The kernel takes 256 partitions of a disk, and libblkid as many as there are, which can take hours.
const MAX_LOGICAL: usize = 4096;

fn nested_table(kind: i32) -> Option<&'static IdInfo> {
    match kind {
        mbr::FREEBSD | mbr::NETBSD | mbr::OPENBSD => Some(&bsd::BSD),
        mbr::UNIXWARE => Some(&unixware::UNIXWARE),
        mbr::SOLARIS_X86 => Some(&solaris_x86::SOLARIS_X86),
        mbr::MINIX => Some(&minix::MINIX),
        _ => None,
    }
}

fn add(list: &mut PartitionList, table: usize, start: u64, size: u64, entry: mbr::Entry) {
    let id = list.tables[table].id.clone();
    let partition = list.add_partition(table, start, size);
    partition.kind = entry.kind.into();
    partition.flags = entry.boot_indicator.into();
    if !id.is_empty() {
        partition.uuid = format!("{id}-{:02x}", partition.partno);
    }
}

/// An extended partition is a chain of sectors like the first one of the disk, that each have a partition and a link to the next
/// one. DR-DOS may have the link first, and OS/2 uses all four entries.
fn add_logical(
    pr: &mut Probe<'_>,
    list: &mut PartitionList,
    table: usize,
    extended: mbr::Entry,
    factor: u64,
) -> Result<()> {
    // libblkid cuts these off after 32 bits, which is wrong behind 2 TiB of a disk with larger sectors.
    let first = u64::from(extended.start) * factor;
    let len = u64::from(extended.size) * factor;
    let end = first + len;
    if first == 0 {
        return Ok(());
    }
    let (mut at, mut at_len) = (first, len);
    let mut without_data = 0;
    while without_data < MAX_WITHOUT_DATA && list.partitions.len() < MAX_LOGICAL {
        without_data += 1;
        let Some(sector) = pr.sector(at)? else {
            return Ok(());
        };
        if !mbr::has_signature(&sector) {
            return Ok(());
        }
        let entries = mbr::entries(&sector);
        for (i, entry) in entries.into_iter().enumerate() {
            let (offset, size) = (
                u64::from(entry.start) * factor,
                u64::from(entry.size) * factor,
            );
            let start = at + offset;
            if size == 0
                || entry.is_extended()
                || start + size > end
                // The third and the fourth entry often have something else.
                || i >= 2 && offset + size > at_len
                || list.has_start(start)
            {
                continue;
            }
            add(list, table, start, size, entry);
            without_data = 0;
        }
        let Some(next) = entries
            .into_iter()
            .find(|e| e.size != 0 && e.is_extended() && e.start != 0)
        else {
            return Ok(());
        };
        let (start, size) = (
            first + u64::from(next.start) * factor,
            u64::from(next.size) * factor,
        );
        if start + size > end || start <= at {
            return Ok(());
        }
        (at, at_len) = (start, size);
    }
    Ok(())
}

/// Other things that end with the same signature.
fn is_something_else(pr: &mut Probe<'_>, sector: &[u8]) -> bool {
    let entries = mbr::entries(sector);
    sector.starts_with(aix::MAGIC)
        || entries
            .iter()
            .any(|e| !matches!(e.boot_indicator, 0 | 0x80) || e.kind == mbr::GPT)
        || is_vfat(pr) == Ok(true)
        || is_exfat(pr) == Ok(true)
        || is_ntfs(pr) == Ok(true)
        // To boot from a volume group, people put a boot loader into the first sector of it.
        || pr.lookup_value("TYPE") == Some(b"LVM2_member") && entries.iter().all(|e| e.size == 0)
}

fn probe_dos(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let Some(sector) = pr.sector(0)? else {
        return Ok(false);
    };
    if is_something_else(pr, &sector) {
        return Ok(false);
    }
    pr.use_wiped(mbr::TABLE_AT as u64, 512 - mbr::TABLE_AT as u64);
    let id = match sector.le32(440) {
        0 => String::new(),
        id => format!("{id:08x}"),
    };
    let Some(list) = list else {
        if !id.is_empty() {
            pr.set_value("PTUUID", id);
        }
        return Ok(true);
    };

    let factor = u64::from(pr.sector_size() / 512);
    let table = list.add_table("dos", mbr::TABLE_AT as u64);
    list.tables[table].id = id;
    let entries = mbr::entries(&sector);
    for entry in entries {
        if entry.size == 0 {
            list.skip_partno();
            continue;
        }
        let (start, size) = (
            u64::from(entry.start) * factor,
            u64::from(entry.size) * factor,
        );
        add(list, table, start, size, entry);
    }

    // Linux counts logical partitions and those of nested tables from 5 on.
    list.next_partno = 5;
    for entry in entries {
        if entry.size != 0 && entry.is_extended() {
            // What cannot be read is left out, as in libblkid.
            let _ = add_logical(pr, list, table, entry, factor);
        }
    }
    if !pr.tiny {
        for i in 0..list.partitions.len() {
            let p = &list.partitions[i];
            if p.size == 0 || list.is_extended(p) || list.is_logical(p) {
                continue;
            }
            if let Some(id) = nested_table(p.kind) {
                super::probe_nested(pr, list, i, id)?;
            }
        }
    }
    Ok(true)
}

pub(super) static DOS: IdInfo = IdInfo::new("dos", probe_dos, &[Magic::new(b"\x55\xaa", 0, 510)]);
