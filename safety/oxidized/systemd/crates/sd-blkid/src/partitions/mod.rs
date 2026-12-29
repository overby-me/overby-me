//! `partitions/partitions.c`: the list of partition tables, and what is in them.

use bitflags::bitflags;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::{Errno, Result};

use crate::bytes::{is_empty_id, rtrim, unparse_uuid, until_nul};
use crate::device::SysfsBlock;
use crate::probe::{Chain, Magic, NO_MAGIC, Probe};

mod aix;
mod atari;
mod bsd;
mod dos;
mod gpt;
mod mac;
mod mbr;
mod minix;
mod sgi;
mod solaris_x86;
mod sun;
mod ultrix;
mod unixware;

mod prelude {
    pub(super) use sd_basic::Result;

    pub(super) use super::{IdInfo, PartitionList};
    pub(super) use crate::bytes::Fields;
    pub(super) use crate::probe::{Magic, Probe};
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PartitionFlags: u32 {
        /// Takes a GPT without a protective MBR as well.
        const FORCE_GPT = 1 << 1;
        /// `PART_ENTRY_*` of the device, if it is a partition itself
        const ENTRY_DETAILS = 1 << 2;
        /// For [`Probe::do_wipe`]
        const MAGIC = 1 << 3;
    }
}

const EXTENDED_DOS: i32 = 0x05;
const EXTENDED_W95: i32 = 0x0f;
const EXTENDED_LINUX: i32 = 0x85;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionTable {
    /// "gpt", "dos" and so on
    pub kind: &'static str,
    /// Where it is on the device, in bytes. 0 also if that is not known.
    pub offset: u64,
    /// A UUID, or the number that an MBR has. Empty if there is none.
    pub id: String,
    /// The index of the partition that this table is in.
    pub parent: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    pub partno: i32,
    /// In units of 512 bytes, like the size
    pub start: u64,
    pub size: u64,
    /// Of tables whose types are numbers
    pub kind: i32,
    type_string: Vec<u8>,
    uuid: String,
    name: Vec<u8>,
    /// Attributes in a GPT, the boot indicator in an MBR
    pub flags: u64,
    /// The index of its table
    pub table: usize,
}

impl Partition {
    /// The type of tables whose types are text or a UUID.
    pub fn type_string(&self) -> Option<String> {
        let s = String::from_utf8_lossy(&self.type_string);
        (!s.is_empty()).then(|| s.into_owned())
    }

    /// `ENXIO` if there is none, `EINVAL` if it is not a UUID.
    pub fn type_uuid(&self) -> Result<Id128> {
        sd_id128_from_string(&self.type_string().ok_or(Errno::ENXIO)?)
    }

    /// Not always a UUID: a partition of an MBR has the number of the table and its own.
    pub fn uuid_string(&self) -> Option<&str> {
        Some(self.uuid.as_str()).filter(|s| !s.is_empty())
    }

    /// `ENXIO` if there is none, `EINVAL` if it is not a UUID.
    pub fn uuid(&self) -> Result<Id128> {
        sd_id128_from_string(self.uuid_string().ok_or(Errno::ENXIO)?)
    }

    pub fn name(&self) -> Option<String> {
        let s = String::from_utf8_lossy(&self.name);
        (!s.is_empty()).then(|| s.into_owned())
    }

    fn set_name(&mut self, name: &[u8]) {
        rtrim(until_nul(name)).clone_into(&mut self.name);
    }

    fn set_type_string(&mut self, kind: &[u8]) {
        rtrim(until_nul(kind)).clone_into(&mut self.type_string);
    }

    fn set_type_uuid(&mut self, id: &[u8; 16]) {
        self.type_string = unparse_uuid(id).into_bytes();
    }
}

/// What the tables of a device have, in their order.
#[derive(Clone, Debug, Default)]
pub struct PartitionList {
    pub tables: Vec<PartitionTable>,
    pub partitions: Vec<Partition>,
    next_partno: i32,
    /// The partition within which a table is looked for
    next_parent: Option<usize>,
}

impl PartitionList {
    fn new() -> Self {
        Self {
            next_partno: 1,
            ..Self::default()
        }
    }

    fn add_table(&mut self, kind: &'static str, offset: u64) -> usize {
        self.tables.push(PartitionTable {
            kind,
            offset,
            id: String::new(),
            parent: self.next_parent,
        });
        self.tables.len() - 1
    }

    /// With the next number.
    fn add_partition(&mut self, table: usize, start: u64, size: u64) -> &mut Partition {
        let partno = self.next_partno;
        self.skip_partno();
        self.partitions.push(Partition {
            partno,
            start,
            size,
            kind: 0,
            type_string: Vec::new(),
            uuid: String::new(),
            name: Vec::new(),
            flags: 0,
            table,
        });
        let last = self.partitions.len() - 1;
        &mut self.partitions[last]
    }

    /// An empty entry has a number as well.
    fn skip_partno(&mut self) {
        self.next_partno = self.next_partno.wrapping_add(1);
    }

    fn parent(&self) -> Option<&Partition> {
        self.partitions.get(self.next_parent?)
    }

    /// Whether a partition is within the one that its table is in.
    fn is_within_parent(&self, start: u64, size: u64) -> bool {
        self.parent().is_none_or(|parent| {
            start >= parent.start && start + size <= parent.start + parent.size
        })
    }

    fn has_start(&self, start: u64) -> bool {
        self.partitions.iter().any(|p| p.start == start)
    }

    /// An extended partition of an MBR has no more than the first sectors for itself, whatever its entry says.
    pub fn is_extended(&self, partition: &Partition) -> bool {
        let table = &self.tables[partition.table];
        table.parent.is_none()
            && table.kind == "dos"
            && partition.partno <= 4
            && matches!(partition.kind, EXTENDED_DOS | EXTENDED_W95 | EXTENDED_LINUX)
    }

    fn is_logical(&self, partition: &Partition) -> bool {
        let table = &self.tables[partition.table];
        table.parent.is_some() || table.kind == "dos" && partition.partno > 4
    }

    /// The entry of a device, by what the kernel says of its place.
    pub fn by_devnum(&self, devnum: libc::dev_t) -> Option<&Partition> {
        let sys = SysfsBlock::new(devnum)?;
        let size: u64 = sys.read("size")?;
        let is_tiny_extended = |p: &Partition| self.is_extended(p) && size <= 1024;
        if let Some(start) = sys.read::<u64>("start") {
            return self
                .partitions
                .iter()
                .find(|p| p.start == start && (p.size == size || is_tiny_extended(p)));
        }
        // kpartx maps partitions with device-mapper, which does not say where they start.
        let partno = sys.dm_partition_number().filter(|n| *n != 0)?;
        self.partitions
            .iter()
            .find(|p| p.partno == partno && (p.size == size || is_tiny_extended(p)))
    }
}

/// `Ok(false)` if it is something else after all. Without a list nobody wants to know more than the type and the ID.
type ProbeFn = fn(&mut Probe<'_>, &'static Magic, Option<&mut PartitionList>) -> Result<bool>;

/// `struct blkid_idinfo`
pub(crate) struct IdInfo {
    pub name: &'static str,
    probe: ProbeFn,
    /// The prober looks itself if there are none.
    magics: &'static [Magic],
    /// Of the device
    min_size: u64,
}

impl IdInfo {
    const fn new(name: &'static str, probe: ProbeFn, magics: &'static [Magic]) -> Self {
        Self {
            name,
            probe,
            magics,
            min_size: 0,
        }
    }
}

pub(crate) const COUNT: usize = IDINFOS.len();

/// In the order in which they are looked for. The first one counts.
static IDINFOS: [&IdInfo; 13] = [
    &aix::AIX,
    &sgi::SGI,
    &sun::SUN,
    &dos::DOS,
    &gpt::GPT,
    // Behind GPT, which has one as well.
    &gpt::PMBR,
    &mac::MAC,
    &ultrix::ULTRIX,
    &bsd::BSD,
    &unixware::UNIXWARE,
    &solaris_x86::SOLARIS_X86,
    &minix::MINIX,
    &atari::ATARI,
];

/// Bits for a filter.
pub(crate) fn select(matches: impl Fn(&IdInfo) -> bool) -> u128 {
    let bits = IDINFOS.iter().enumerate();
    bits.filter(|(_, id)| matches(id))
        .fold(0, |bits, (i, _)| bits | 1 << i)
}

fn probe_one(
    pr: &mut Probe<'_>,
    id: &IdInfo,
    mut list: Option<&mut PartitionList>,
) -> Result<bool> {
    if pr.size == 0 || id.min_size > pr.size || pr.noscan {
        return Ok(false);
    }
    // Whatever cannot be read has no magic string.
    let magic = pr.find_magic(id.magics).ok().flatten();
    if magic.is_none() && !id.magics.is_empty() {
        return Ok(false);
    }
    let mag = magic.map_or(&NO_MAGIC, |(_, mag)| mag);
    let result = (id.probe)(pr, mag, list.as_deref_mut());
    match result {
        Ok(true) => {
            if let Some((offset, mag)) = magic {
                pr.set_magic(offset, mag.magic);
            }
        }
        Ok(false) => {}
        Err(_) => {
            if let Some(list) = list {
                *list = PartitionList::new();
            }
            if !pr.binary {
                pr.reset_values(Chain::Partitions);
            }
        }
    }
    result
}

/// Looks for the next table from where the last one was found, and for the entry of the device itself.
pub(crate) fn probe(pr: &mut Probe<'_>) -> Result<bool> {
    pr.reset_values(Chain::Partitions);
    if pr.noscan {
        return Ok(false);
    }
    let mut found = false;
    if pr.has_wiped() || !pr.ignore_partitions {
        found = probe_table(pr, None)?;
    }
    if pr.partition_flags.contains(PartitionFlags::ENTRY_DETAILS) {
        found |= set_entry_details(pr);
    }
    Ok(found)
}

fn probe_table(pr: &mut Probe<'_>, mut list: Option<&mut PartitionList>) -> Result<bool> {
    let state = pr.chain_state(Chain::Partitions);
    let (first, filter) = (state.idx.map_or(0, |idx| idx + 1), state.filter);
    for (i, id) in IDINFOS.iter().enumerate().skip(first) {
        pr.chain_state(Chain::Partitions).idx = Some(i);
        if filter >> i & 1 != 0 {
            continue;
        }
        if probe_one(pr, id, list.as_deref_mut())? {
            if !pr.binary {
                pr.set_value("PTTYPE", id.name);
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// All of the table, for [`Probe::partitions`].
pub(crate) fn read(pr: &mut Probe<'_>) -> Result<Option<PartitionList>> {
    let mut list = PartitionList::new();
    if pr.noscan || !probe_table(pr, Some(&mut list))? {
        return Ok(None);
    }
    Ok(Some(list))
}

/// Looks for the table of another system within a partition of an MBR, and adds what is in it to the list.
fn probe_nested(
    pr: &mut Probe<'_>,
    list: &mut PartitionList,
    parent: usize,
    id: &IdInfo,
) -> Result<bool> {
    let partition = &list.partitions[parent];
    let (offset, size) = (partition.start << 9, partition.size << 9);
    if size == 0 {
        return Err(Errno::EINVAL);
    }
    if offset < pr.off || pr.off + pr.size < offset + size {
        return Err(Errno::ENOSPC);
    }
    list.next_parent = Some(parent);
    let result = pr.within(offset, size, |pr| probe_one(pr, id, Some(list)));
    list.next_parent = None;
    result
}

/// What the table of the disk says about the partition that this device is.
fn set_entry_details(pr: &mut Probe<'_>) -> bool {
    let devnum = pr.devno;
    if devnum == 0 {
        return false;
    }
    let Some(disk) = pr.wholedisk_probe() else {
        return false;
    };
    let disk_devnum = disk.devno;
    let Ok(Some(list)) = disk.partitions() else {
        return false;
    };
    let Some(p) = list.by_devnum(devnum) else {
        return false;
    };
    pr.set_value("PART_ENTRY_SCHEME", list.tables[p.table].kind);
    if !p.name.is_empty() {
        pr.set_value("PART_ENTRY_NAME", p.name.as_slice());
    }
    if !p.uuid.is_empty() {
        pr.set_value("PART_ENTRY_UUID", p.uuid.as_str());
    }
    if p.type_string.is_empty() {
        pr.set_value("PART_ENTRY_TYPE", format!("0x{:x}", p.kind));
    } else {
        pr.set_value("PART_ENTRY_TYPE", p.type_string.as_slice());
    }
    if p.flags != 0 {
        pr.set_value("PART_ENTRY_FLAGS", format!("0x{:x}", p.flags));
    }
    pr.set_value("PART_ENTRY_NUMBER", p.partno.to_string());
    pr.set_value("PART_ENTRY_OFFSET", p.start.cast_signed().to_string());
    pr.set_value("PART_ENTRY_SIZE", p.size.cast_signed().to_string());
    let (major, minor) = (libc::major(disk_devnum), libc::minor(disk_devnum));
    pr.set_value("PART_ENTRY_DISK", format!("{major}:{minor}"));
    true
}

/// Whether an area is within one of the partitions, for superblocks at the end of a disk. If a partition is larger than the
/// device the table is not that of this device.
pub(crate) fn is_covered(pr: &mut Probe<'_>, offset: u64, size: u64) -> bool {
    if pr.noscan {
        return false;
    }
    // As if this was another probe: the settings and the state of this one do not count.
    let state = std::mem::take(pr.chain_state(Chain::Partitions));
    let flags = std::mem::replace(&mut pr.partition_flags, PartitionFlags::empty());
    let list = pr.without_wiped(|pr| pr.with_binary(Chain::Partitions, read));
    *pr.chain_state(Chain::Partitions) = state;
    pr.partition_flags = flags;

    let Ok(Some(list)) = list else {
        return false;
    };
    let (start, end, device_end) = (offset >> 9, (offset + size) >> 9, pr.size >> 9);
    let partitions = &list.partitions;
    partitions
        .iter()
        .all(|p| p.start.wrapping_add(p.size) <= device_end)
        && partitions
            .iter()
            .any(|p| start >= p.start && end <= p.start.wrapping_add(p.size))
}

impl Probe<'_> {
    /// `PTUUID`, unless it is all zeros.
    fn set_table_uuid(&mut self, id: &[u8; 16]) {
        if !is_empty_id(id) {
            self.set_value("PTUUID", unparse_uuid(id));
        }
    }
}
