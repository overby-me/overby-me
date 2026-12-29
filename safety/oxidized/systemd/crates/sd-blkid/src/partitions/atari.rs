use super::prelude::*;

const SECTOR_COUNT_AT: usize = 0x1c2;
const PRIMARY_AT: usize = 0x1c6;
const BAD_SECTORS_AT: usize = 0x1f6;
const ICD_AT: usize = 0x156;
const ENTRY_SIZE: usize = 12;
const EXTENDED: &[u8] = b"XGM";
const MAX_EXTENDED: usize = 100;

struct Entry {
    is_active: bool,
    id: [u8; 3],
    start: u32,
    size: u32,
}

fn entry(sector: &[u8], table: usize, index: usize) -> Entry {
    let entry = &sector[table + index * ENTRY_SIZE..][..ENTRY_SIZE];
    Entry {
        is_active: entry[0] & 1 != 0,
        id: entry.bytes(1),
        start: entry.be32(4),
        size: entry.be32(8),
    }
}

/// `isalnum()` of the Linux kernel, which knows the letters of Latin-1.
fn is_alphanumeric(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0xc0 && !matches!(b, 0xd7 | 0xf7)
}

fn is_valid_area(start: u32, size: u32, max: u32) -> bool {
    let end = start.wrapping_add(size);
    end >= start
        && (1..=max).contains(&start)
        && (1..=max).contains(&size)
        && (1..=max).contains(&end)
}

impl Entry {
    fn is_valid(&self, max: u32) -> bool {
        self.is_active
            && self.id.iter().all(|b| is_alphanumeric(*b))
            && is_valid_area(self.start, self.size, max)
    }

    fn is_common(&self) -> bool {
        matches!(&self.id, b"GEM" | b"BGM" | b"LNX" | b"SWP" | b"RAW")
    }
}

/// Returns whether it is a new one.
fn add(list: &mut PartitionList, table: usize, entry: &Entry, offset: u32) -> bool {
    let start = entry.start.wrapping_add(offset).into();
    if list.has_start(start) {
        if offset == 0 {
            list.skip_partno();
        }
        return false;
    }
    list.add_partition(table, start, entry.size.into())
        .set_type_string(&entry.id);
    true
}

/// A chain of sectors like the first one, that each have a partition and then a link, whose start is relative to the first.
fn add_extended(
    pr: &mut Probe<'_>,
    list: &mut PartitionList,
    table: usize,
    first: u32,
) -> Result<()> {
    let mut at = first;
    for _ in 0..MAX_EXTENDED {
        let Some(sector) = pr.sector(at.into())? else {
            return Ok(());
        };
        let entries: [Entry; 4] = std::array::from_fn(|i| entry(&sector, PRIMARY_AT, i));
        let Some(i) = entries[..3].iter().position(|e| e.is_active) else {
            return Ok(());
        };
        let next = &entries[i + 1];
        if entries[i].id == EXTENDED
            || !add(list, table, &entries[i], at)
            || !next.is_active
            || next.id != EXTENDED
        {
            return Ok(());
        }
        at = first.wrapping_add(next.start);
    }
    Ok(())
}

fn probe_atari(
    pr: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    let device_sectors = pr.size / 512;
    if pr.sector_size() != 512 || device_sectors > i32::MAX as u64 {
        return Ok(false);
    }
    let Some(root) = pr.sector(0)? else {
        return Ok(false);
    };
    let sectors = root.be32(SECTOR_COUNT_AT);
    let (bad_start, bad_len) = (root.be32(BAD_SECTORS_AT), root.be32(BAD_SECTORS_AT + 4));
    if sectors < 2
        || u64::from(sectors) > device_sectors
        || (bad_start != 0 || bad_len != 0) && !is_valid_area(bad_start, bad_len, sectors)
    {
        return Ok(false);
    }
    // There is no magic string, so at least one partition has to be right.
    let valid = (0..4).find(|i| entry(&root, PRIMARY_AT, *i).is_valid(sectors));
    let Some(valid) = valid else {
        return Ok(false);
    };
    let valid_at = PRIMARY_AT + valid * ENTRY_SIZE;
    pr.set_magic(valid_at as u64, &root[valid_at..valid_at + 4]);
    let Some(list) = list else {
        return Ok(true);
    };

    let table = list.add_table("atari", 0);
    let mut has_extended = false;
    for i in 0..4 {
        let e = entry(&root, PRIMARY_AT, i);
        if !e.is_active {
            list.skip_partno();
        } else if e.id == EXTENDED {
            has_extended = true;
            add_extended(pr, list, table, e.start)?;
        } else {
            add(list, table, &e, 0);
        }
    }
    // Drivers of ICD have eight more, unless there are extended ones.
    if !has_extended && entry(&root, ICD_AT, 0).is_common() {
        for i in 0..8 {
            let e = entry(&root, ICD_AT, i);
            if e.is_active && e.is_common() {
                add(list, table, &e, 0);
            } else {
                list.skip_partno();
            }
        }
    }
    Ok(true)
}

pub(super) static ATARI: IdInfo = IdInfo::new("atari", probe_atari, &[]);
