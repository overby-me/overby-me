//! `gpt.c`: the table itself. It is kept as it is on the disk, so that what is not known here stays.

use sd_basic::id128::{Id128, sd_id128_randomize};
use sd_basic::{Errno, Result};

use crate::alignment::{Direction, Metrics};
use crate::partition::FdiskPartition;

const PRIMARY_LBA: u64 = 1;
const PMBR_TYPE: u8 = 0xee;
const DEFAULT_ENTRIES: u32 = 128;
const ENTRY_SIZE: u32 = 128;
const MAX_ENTRIES_SIZE: u64 = 4 << 20;
const NAME_LEN: usize = 36;
const LINUX: Id128 = Id128::make("0fc63daf848347728e793d69d8477de4");

/// The attributes that have a name, by the number of their bit
const NAMED_ATTRS: [(u32, &str); 3] = [
    (0, "RequiredPartition"),
    (1, "NoBlockIOProtocol"),
    (2, "LegacyBIOSBootable"),
];
/// What util-linux before 2.29 wrote for the first one, so that it is in people's files. In two pieces, or the checks correct it.
const MISSPELLED: (u32, &str) = (0, concat!("RequiredParti", "ton"));
/// Those that the type of the partition gives a meaning to
const TYPE_ATTRS: std::ops::Range<u32> = 48..64;

const CRC32: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = c >> 1 ^ if c & 1 == 0 { 0 } else { 0xedb8_8320 };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub(crate) fn crc32<'a>(data: impl IntoIterator<Item = &'a u8>) -> u32 {
    !data.into_iter().fold(!0, |c, b| {
        c >> 8 ^ CRC32[((c ^ u32::from(*b)) & 0xff) as usize]
    })
}

fn get<const N: usize>(data: &[u8], at: usize) -> [u8; N] {
    let mut bytes = [0; N];
    bytes.copy_from_slice(&data[at..at + N]);
    bytes
}

fn put(data: &mut [u8], at: usize, bytes: &[u8]) {
    data[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The first three groups of a GUID are little endian. This works in both directions.
fn swap_guid(id: Id128) -> Id128 {
    let mut b = id.bytes;
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    Id128::from_bytes(b)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MbrKind {
    None,
    Protective,
    /// With other partitions beside the one for GPT
    Hybrid,
}

/// `valid_pmbr()`
pub(crate) fn mbr_kind(sector: &[u8]) -> MbrKind {
    let types = [0, 1, 2, 3].map(|i| sector[446 + 16 * i + 4]);
    if !has_mbr_signature(sector) || !types.contains(&PMBR_TYPE) {
        MbrKind::None
    } else if types.iter().any(|t| *t != PMBR_TYPE && *t != 0) {
        MbrKind::Hybrid
    } else {
        MbrKind::Protective
    }
}

pub(crate) fn has_mbr_signature(sector: &[u8]) -> bool {
    sector[510..512] == [0x55, 0xaa]
}

/// Makes the first sector a protective MBR, but leaves its boot code.
pub(crate) fn protect_mbr(sector: &mut [u8], m: &Metrics) {
    let size = u32::try_from(m.total_sectors - 1).unwrap_or(u32::MAX);
    sector[446..510].fill(0);
    put(sector, 446, &[0, 0, 2, 0, PMBR_TYPE, 0xff, 0xff, 0xff, 1]);
    put(sector, 446 + 12, &size.to_le_bytes());
    put(sector, 510, &[0x55, 0xaa]);
}

/// A sector with a header in it. `size` fits into the sector.
#[derive(Clone, Debug)]
struct Header(Vec<u8>);

/// Where the fields of 32 bits are
#[derive(Clone, Copy)]
enum F32 {
    Revision = 8,
    Size = 12,
    Crc = 16,
    Entries = 80,
    EntrySize = 84,
    EntriesCrc = 88,
}

/// Where the fields of 64 bits are
#[derive(Clone, Copy)]
enum F64 {
    MyLba = 24,
    AlternativeLba = 32,
    FirstUsable = 40,
    LastUsable = 48,
    EntriesLba = 72,
}

impl Header {
    const SIGNATURE: [u8; 8] = *b"EFI PART";
    const MIN_SIZE: u32 = 92;
    const DISK_GUID: usize = 56;

    fn u32(&self, field: F32) -> u32 {
        u32::from_le_bytes(get(&self.0, field as usize))
    }

    fn set_u32(&mut self, field: F32, value: u32) {
        put(&mut self.0, field as usize, &value.to_le_bytes());
    }

    fn u64(&self, field: F64) -> u64 {
        u64::from_le_bytes(get(&self.0, field as usize))
    }

    fn set_u64(&mut self, field: F64, value: u64) {
        put(&mut self.0, field as usize, &value.to_le_bytes());
    }

    /// In bytes
    fn entries_size(&self) -> u64 {
        u64::from(self.u32(F32::Entries)) * u64::from(self.u32(F32::EntrySize))
    }

    fn checksum(&self) -> u32 {
        let crc = F32::Crc as usize;
        let after = &self.0[crc + 4..self.u32(F32::Size) as usize];
        crc32(self.0[..crc].iter().chain(&[0; 4]).chain(after))
    }

    fn update_checksums(&mut self, entries: &[u8]) {
        self.set_u32(F32::EntriesCrc, crc32(entries));
        self.set_u32(F32::Crc, self.checksum());
    }

    /// `gpt_copy_header()`: the other header for this one, to be put at `lba`. What is not known here is not copied.
    fn counterpart(&self, m: &Metrics, lba: u64) -> Self {
        let mut other = Self(vec![0; self.0.len()]);
        // Signature, revision and size
        put(&mut other.0, 0, &self.0[..16]);
        let guid = Self::DISK_GUID..Self::DISK_GUID + 16;
        put(&mut other.0, guid.start, &self.0[guid]);
        for field in [F64::FirstUsable, F64::LastUsable] {
            other.set_u64(field, self.u64(field));
        }
        for field in [F32::Entries, F32::EntrySize] {
            other.set_u32(field, self.u32(field));
        }
        other.set_u64(F64::MyLba, lba);
        other.set_u64(F64::AlternativeLba, self.u64(F64::MyLba));
        let entries = if lba == PRIMARY_LBA {
            2
        } else {
            let sectors = self.entries_size().div_ceil(m.sector_size);
            (m.total_sectors - 1).wrapping_sub(sectors)
        };
        other.set_u64(F64::EntriesLba, entries);
        other
    }

    /// `gpt_check_lba_sanity()`, and whether there is an array of a possible size.
    fn is_sane(&self, m: &Metrics) -> bool {
        let (first, last) = (self.u64(F64::FirstUsable), self.u64(F64::LastUsable));
        let size = self.entries_size();
        first <= last
            && last < m.total_sectors
            && (first >= PRIMARY_LBA || PRIMARY_LBA >= last)
            && (1..=MAX_ENTRIES_SIZE).contains(&size)
            && size / m.sector_size < first
    }

    /// `gpt_read_header()`: nothing if anything is wrong with it, or with the array it points to.
    fn read(dev: &impl Device, m: &Metrics, lba: u64) -> Option<(Self, Vec<u8>)> {
        let mut sector = vec![0; usize::try_from(m.sector_size).ok()?];
        dev.read(lba.checked_mul(m.sector_size)?, &mut sector)
            .ok()?;
        let header = Self(sector);
        let size = header.u32(F32::Size);
        if header.0[..8] != Self::SIGNATURE
            || size < Self::MIN_SIZE
            || u64::from(size) > m.sector_size
            || header.checksum() != header.u32(F32::Crc)
            || header.u64(F64::MyLba) != lba
            || header.u32(F32::EntrySize) < ENTRY_SIZE
        {
            return None;
        }
        if !header.is_sane(m) {
            return None;
        }
        let mut entries = vec![0; header.entries_size() as usize];
        let offset = header.u64(F64::EntriesLba).checked_mul(m.sector_size)?;
        dev.read(offset, &mut entries).ok()?;
        (crc32(&entries) == header.u32(F32::EntriesCrc)).then_some((header, entries))
    }
}

pub(crate) trait Device {
    /// All of the buffer, or an error
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result;
}

/// `count_first_last_lba()`: the area for partitions in a new table, and how many entries that has.
pub(crate) fn usable_area(m: &Metrics) -> Result<(u64, u64, u32)> {
    // As many as fit
    for entries in (1..=DEFAULT_ENTRIES).rev() {
        let sectors = u64::from(entries * ENTRY_SIZE).div_ceil(m.sector_size);
        let first = 2 + sectors;
        let last = m.total_sectors.saturating_sub(2 + sectors);
        if last >= first {
            let is_aligned_inside = first < m.first_lba && m.first_lba < last;
            let first = if is_aligned_inside {
                m.first_lba
            } else {
                first
            };
            return Ok((first, last, entries));
        }
    }
    Err(Errno::ENOSPC)
}

/// `gpt_entry_set_name()`: `None` for what is not UTF-8, or not in the first 65536 characters of Unicode.
fn encode_name(name: &[u8]) -> Option<[u16; NAME_LEN]> {
    let mut units = [0; NAME_LEN];
    let mut i = 0;
    let mut more = 0;
    for &b in name {
        if b == 0 || i == NAME_LEN {
            break;
        }
        let b = u16::from(b);
        if more > 0 {
            if b & 0xc0 != 0x80 {
                return None;
            }
            more -= 1;
            units[i] |= (b & 0x3f) << (more * 6);
            if more == 0 && units[i] & 0xf800 == 0xd800 {
                return None;
            }
        } else if b & 0x80 == 0 {
            units[i] = b;
        } else if b & 0xe0 == 0xc0 {
            more = 1;
            units[i] = (b & 0x1f) << 6;
        } else if b & 0xf0 == 0xe0 {
            more = 2;
            units[i] = (b & 0x0f) << 12;
        } else {
            return None;
        }
        if more == 0 {
            i += 1;
        }
    }
    Some(units)
}

/// Half of a surrogate pair stays one, which UTF-8 does not allow.
fn decode_name(units: &[u8]) -> Vec<u8> {
    let units = units
        .as_chunks()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit))
        .take_while(|unit| *unit != 0);
    let mut name = Vec::new();
    for c in char::decode_utf16(units) {
        match c {
            Ok(c) => name.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Err(e) => {
                let c = e.unpaired_surrogate();
                name.extend_from_slice(&[
                    0xe0 | (c >> 12) as u8,
                    0x80 | (c >> 6 & 0x3f) as u8,
                    0x80 | (c & 0x3f) as u8,
                ]);
            }
        }
    }
    name
}

/// `gpt_entry_attrs_to_string()`
fn attrs_to_string(attrs: u64) -> Option<String> {
    let is_set = |bit: &u32| attrs >> bit & 1 != 0;
    let mut words: Vec<String> = NAMED_ATTRS
        .iter()
        .filter(|(bit, _)| is_set(bit))
        .map(|(_, name)| (*name).to_owned())
        .collect();
    let bits: Vec<String> = TYPE_ATTRS
        .filter(is_set)
        .map(|bit| bit.to_string())
        .collect();
    if !bits.is_empty() {
        words.push(format!("GUID:{}", bits.join(",")));
    }
    (attrs != 0).then(|| words.join(" "))
}

/// `strtol()` with any base: the number at the start, and what comes behind it.
fn leading_number(s: &str) -> Option<(u32, &str)> {
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"));
    let (digits, radix) = match hex {
        Some(hex) => (hex, 16),
        None if s.starts_with('0') => (s, 8),
        None => (s, 10),
    };
    let is_digit = |c: char| c.is_digit(radix);
    let end = digits.find(|c| !is_digit(c)).unwrap_or(digits.len());
    let number = u32::from_str_radix(&digits[..end], radix).ok()?;
    Some((number, &digits[end..]))
}

/// `gpt_entry_attrs_from_string()`, which refuses a number below 48, also of those that have a name.
fn attrs_from_string(attrs: &str) -> Result<u64> {
    let mut bits = 0;
    let mut rest = attrs;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return Ok(bits);
        }
        let named = NAMED_ATTRS
            .iter()
            .chain([&MISSPELLED])
            .find_map(|(bit, name)| Some((*bit, rest.strip_prefix(name)?)));
        let (bit, after) = match named {
            Some(named) => named,
            None => {
                let number = rest.strip_prefix("GUID:").unwrap_or(rest);
                leading_number(number)
                    .filter(|(bit, _)| TYPE_ATTRS.contains(bit))
                    .ok_or(Errno::EINVAL)?
            }
        };
        if !after.is_empty() && !after.starts_with([',', ' ', '\t']) {
            return Err(Errno::EINVAL);
        }
        bits |= 1 << bit;
        rest = after.trim_start_matches([' ', '\t']);
        rest = rest.strip_prefix(',').unwrap_or(rest);
    }
}

/// `struct gpt_entry` at the start of an entry, which can be larger.
struct Entry<'a>(&'a [u8]);

impl Entry<'_> {
    const TYPE: usize = 0;
    const GUID: usize = 16;
    const START: usize = 32;
    const END: usize = 40;
    const ATTRS: usize = 48;
    const NAME: usize = 56;

    fn type_(&self) -> Id128 {
        swap_guid(Id128::from_bytes(get(self.0, Self::TYPE)))
    }

    fn start(&self) -> u64 {
        u64::from_le_bytes(get(self.0, Self::START))
    }

    fn end(&self) -> u64 {
        u64::from_le_bytes(get(self.0, Self::END))
    }

    /// 0 if it is the wrong way round
    fn size(&self) -> u64 {
        if self.start() > self.end() {
            return 0;
        }
        (self.end() - self.start()).wrapping_add(1)
    }

    fn is_used(&self) -> bool {
        !self.type_().is_null()
    }

    /// Without a type, but at least not empty
    fn is_taken(&self) -> bool {
        self.is_used() || self.start() != 0
    }
}

/// Both headers belong to arrays of the size of `entries`. Their checksums are only right in [`Gpt::writes`].
#[derive(Debug)]
pub(crate) struct Gpt {
    primary: Header,
    backup: Header,
    entries: Vec<u8>,
    /// The disk has no valid primary table.
    only_backup: bool,
}

/// A piece of the disk, by its offset in bytes
pub(crate) type Write<'a> = (u64, &'a [u8]);

impl Gpt {
    /// `gpt_create_disklabel()`
    pub fn new(m: &Metrics) -> Result<Self> {
        let (first, last, n) = usable_area(m)?;
        let mut primary = Header(vec![0; m.sector_size as usize]);
        put(&mut primary.0, 0, &Header::SIGNATURE);
        primary.set_u32(F32::Revision, 0x10000);
        primary.set_u32(F32::Size, Header::MIN_SIZE);
        primary.set_u32(F32::Entries, n);
        primary.set_u32(F32::EntrySize, ENTRY_SIZE);
        primary.set_u64(F64::FirstUsable, first);
        primary.set_u64(F64::LastUsable, last);
        primary.set_u64(F64::MyLba, PRIMARY_LBA);
        primary.set_u64(F64::AlternativeLba, m.total_sectors - 1);
        primary.set_u64(F64::EntriesLba, 2);
        let mut gpt = Self {
            backup: primary.counterpart(m, m.total_sectors - 1),
            entries: vec![0; primary.entries_size() as usize],
            primary,
            only_backup: false,
        };
        gpt.set_disk_id(sd_id128_randomize());
        Ok(gpt)
    }

    /// `gpt_probe_label()`: a table of which at least one copy is valid. The other one is made from it, and if the disk has another
    /// size now, then the backup moves to its end.
    pub fn read(dev: &impl Device, m: &Metrics, is_read_only: bool) -> Option<Self> {
        let mut gpt = match Header::read(dev, m, PRIMARY_LBA) {
            Some((primary, entries)) => {
                let lba = primary.u64(F64::AlternativeLba);
                let backup = Header::read(dev, m, lba);
                // The array is written for both, so it has to have the same shape.
                let backup = backup
                    .map(|(backup, _)| backup)
                    .filter(|backup| backup.0[80..88] == primary.0[80..88]);
                Self {
                    backup: backup.unwrap_or_else(|| primary.counterpart(m, lba)),
                    primary,
                    entries,
                    only_backup: false,
                }
            }
            None => {
                let (backup, entries) = Header::read(dev, m, m.total_sectors - 1)?;
                Self {
                    primary: backup.counterpart(m, PRIMARY_LBA),
                    backup,
                    entries,
                    only_backup: true,
                }
            }
        };
        let end = gpt.primary.u64(F64::AlternativeLba);
        if !is_read_only && !(m.total_sectors - 1..=m.total_sectors).contains(&end) {
            gpt.move_backup(m)?;
        }
        Some(gpt)
    }

    /// `gpt_fix_alternative_lba()`. `None` if it does not fit there.
    fn move_backup(&mut self, m: &Metrics) -> Option<()> {
        let sectors = self.primary.entries_size().div_ceil(m.sector_size);
        let end = m.total_sectors - 1;
        let entries = end.checked_sub(sectors)?;
        let last = entries.checked_sub(1)?;
        self.primary.set_u64(F64::AlternativeLba, end);
        self.backup.set_u64(F64::AlternativeLba, PRIMARY_LBA);
        self.backup.set_u64(F64::MyLba, end);
        self.backup.set_u64(F64::EntriesLba, entries);
        self.primary.set_u64(F64::LastUsable, last);
        self.backup.set_u64(F64::LastUsable, last);
        Some(())
    }

    pub fn first_usable(&self) -> u64 {
        self.primary.u64(F64::FirstUsable)
    }

    pub fn last_usable(&self) -> u64 {
        self.primary.u64(F64::LastUsable)
    }

    pub fn disk_id(&self) -> Id128 {
        swap_guid(Id128::from_bytes(get(&self.primary.0, Header::DISK_GUID)))
    }

    pub fn set_disk_id(&mut self, id: Id128) {
        for header in [&mut self.primary, &mut self.backup] {
            put(&mut header.0, Header::DISK_GUID, &swap_guid(id).bytes);
        }
    }

    fn entry_size(&self) -> usize {
        self.primary.u32(F32::EntrySize) as usize
    }

    /// How many the table has room for
    pub fn len(&self) -> usize {
        self.primary.u32(F32::Entries) as usize
    }

    fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.entries.chunks_exact(self.entry_size()).map(Entry)
    }

    fn entry(&self, i: usize) -> Option<Entry<'_>> {
        self.entries
            .chunks_exact(self.entry_size())
            .nth(i)
            .map(Entry)
    }

    fn entry_mut(&mut self, i: usize) -> Option<&mut [u8]> {
        let size = self.entry_size();
        self.entries.chunks_exact_mut(size).nth(i)
    }

    pub fn is_taken(&self, i: usize) -> bool {
        self.entry(i).is_some_and(|e| e.is_taken())
    }

    pub fn partition(&self, i: usize) -> Option<FdiskPartition> {
        let e = self.entry(i).filter(Entry::is_taken)?;
        // libfdisk's way to say that there is nothing
        let defined = |n: u64| Some(n).filter(|n| *n != u64::MAX);
        Some(FdiskPartition {
            partno: Some(i),
            start: defined(e.start()),
            size: defined(e.size()),
            type_: Some(e.type_()),
            uuid: Some(swap_guid(Id128::from_bytes(get(e.0, Entry::GUID)))),
            name: Some(decode_name(&e.0[Entry::NAME..Entry::NAME + 2 * NAME_LEN])),
            attrs: attrs_to_string(u64::from_le_bytes(get(e.0, Entry::ATTRS))),
            size_explicit: true,
            partno_follow_default: false,
        })
    }

    /// `find_first_available()`: the first sector from `start` on that is not part of a partition.
    fn first_available(&self, start: u64) -> Option<u64> {
        let mut used: Vec<(u64, u64)> = self
            .entries()
            .filter(Entry::is_used)
            .map(|e| (e.start(), e.end()))
            .collect();
        used.sort_unstable();
        let mut first = start.max(self.first_usable());
        for (start, end) in used {
            if (start..=end).contains(&first) {
                first = end.checked_add(1)?;
            }
        }
        (1..=self.last_usable()).contains(&first).then_some(first)
    }

    /// `find_last_free()`: how far the free space from `start` on goes. The order of the partitions matters if they have no space
    /// between them.
    fn last_free(&self, start: u64) -> u64 {
        self.entries().fold(self.last_usable(), |nearest, e| {
            if nearest > e.start() && e.start() > start {
                e.start() - 1
            } else {
                nearest
            }
        })
    }

    /// `gpt_add_partition()`, which ignores attributes and a name that are not possible.
    pub fn add(&mut self, m: &Metrics, pa: &FdiskPartition) -> Result<usize> {
        let partno = if pa.partno_follow_default {
            self.entries().position(|e| !e.is_taken())
        } else {
            let partno = pa.partno.ok_or(Errno::EINVAL)?;
            Some(partno).filter(|i| *i < self.len() && !self.is_taken(*i))
        };
        let partno = partno.ok_or(Errno::ERANGE)?;
        self.first_available(0).ok_or(Errno::ENOSPC)?;

        // libfdisk would ask the user.
        let (Some(first), Some(size)) = (pa.start, pa.size) else {
            return Err(Errno::EINVAL);
        };
        if self.first_available(first) != Some(first) {
            return Err(Errno::ERANGE);
        }

        // The last usable sector need not be aligned, since the size of the backup is not.
        let max = self.last_free(first);
        let default = if max == self.last_usable() {
            m.align_in_range(max, first, max).wrapping_sub(1)
        } else {
            max
        };
        let mut last = first.wrapping_add(size).wrapping_sub(1);
        if last != default
            && !pa.size_explicit
            && m.grain != m.sector_size
            && last.wrapping_sub(first) > m.grain / m.sector_size
        {
            last = m.align_in_range(last, first, default);
            if last > first {
                last -= 1;
            }
        }
        if first > last || last > self.last_usable() {
            return Err(Errno::EINVAL);
        }

        let e = self.entry_mut(partno).ok_or(Errno::ERANGE)?;
        let uuid = pa.uuid.unwrap_or_else(sd_id128_randomize);
        put(e, Entry::START, &first.to_le_bytes());
        put(e, Entry::END, &last.to_le_bytes());
        put(e, Entry::TYPE, &swap_guid(pa.type_.unwrap_or(LINUX)).bytes);
        put(e, Entry::GUID, &swap_guid(uuid).bytes);
        if let Some(name) = pa.name.as_deref().filter(|name| !name.is_empty()) {
            set_name(e, name);
        }
        if let Some(Ok(attrs)) = pa.attrs.as_deref().map(attrs_from_string) {
            put(e, Entry::ATTRS, &attrs.to_le_bytes());
        }
        Ok(partno)
    }

    /// `gpt_set_partition()`, which ignores a name that is not possible. After an error some of the changes may have been made.
    pub fn set(&mut self, i: usize, pa: &FdiskPartition) -> Result {
        let (first_usable, last_usable) = (self.first_usable(), self.last_usable());
        let e = self.entry_mut(i).ok_or(Errno::EINVAL)?;
        if let Some(uuid) = pa.uuid {
            put(e, Entry::GUID, &swap_guid(uuid).bytes);
        }
        if let Some(name) = &pa.name {
            set_name(e, name);
        }
        if let Some(type_) = pa.type_ {
            put(e, Entry::TYPE, &swap_guid(type_).bytes);
        }
        if let Some(attrs) = &pa.attrs {
            put(e, Entry::ATTRS, &attrs_from_string(attrs)?.to_le_bytes());
        }
        let (old_start, old_size) = (Entry(e).start(), Entry(e).size());
        if let Some(start) = pa.start {
            if start < first_usable {
                return Err(Errno::EINVAL);
            }
            put(e, Entry::START, &start.to_le_bytes());
        }
        if pa.start.is_some() || pa.size.is_some() {
            let (start, size) = (pa.start.unwrap_or(old_start), pa.size.unwrap_or(old_size));
            let end = start.wrapping_add(size).wrapping_sub(1);
            if end > last_usable {
                return Err(Errno::EINVAL);
            }
            put(e, Entry::END, &end.to_le_bytes());
        }
        Ok(())
    }

    /// `gpt_delete_partition()`
    pub fn delete(&mut self, i: usize) -> Result {
        if !self.entry(i).is_some_and(|e| e.is_used()) {
            return Err(Errno::EINVAL);
        }
        self.entry_mut(i).ok_or(Errno::EINVAL)?.fill(0);
        Ok(())
    }

    /// `check_overlap_partitions()`
    fn has_overlap(&self) -> bool {
        let used: Vec<(u64, u64)> = self
            .entries()
            .filter(|e| e.is_used() && e.start() != 0)
            .map(|e| (e.start(), e.end()))
            .collect();
        used.iter()
            .enumerate()
            .any(|(i, a)| used[..i].iter().any(|b| (a.0 <= b.1) != (a.1 < b.0)))
    }

    /// `gpt_write_disklabel()`: what to write, in this order, each after the one before has reached the disk. Whatever interrupts that,
    /// there is a valid copy of the old table or of the new one. The protective MBR comes last.
    pub fn writes(&mut self, m: &Metrics) -> Result<[Write<'_>; 4]> {
        let end = self.primary.u64(F64::AlternativeLba);
        if !(m.total_sectors - 1..=m.total_sectors).contains(&end) || self.has_overlap() {
            return Err(Errno::EINVAL);
        }
        // Nobody could read it again. A disk can be too small for its table when the backup moves to the end.
        if !self.primary.is_sane(m) || !self.backup.is_sane(m) {
            return Err(Errno::EINVAL);
        }
        // Of this there cannot be a valid copy at every moment.
        let sectors = (self.entries.len() as u64).div_ceil(m.sector_size);
        let mut areas = [
            (PRIMARY_LBA, 1),
            (self.primary.u64(F64::EntriesLba), sectors),
            (self.backup.u64(F64::EntriesLba), sectors),
            (end, 1),
        ];
        areas.sort_unstable();
        if areas.windows(2).any(|a| a[1].0 - a[0].0 < a[0].1) {
            return Err(Errno::EINVAL);
        }

        for header in [&mut self.primary, &mut self.backup] {
            header.update_checksums(&self.entries);
        }
        let offset = |lba: u64| lba.checked_mul(m.sector_size).ok_or(Errno::EINVAL);
        let copy = |header: &'_ Header, lba| -> Result<[u64; 2]> {
            Ok([offset(header.u64(F64::EntriesLba))?, offset(lba)?])
        };
        let backup = copy(&self.backup, end)?;
        let primary = copy(&self.primary, PRIMARY_LBA)?;
        let entries = self.entries.as_slice();
        let backup = [(backup[0], entries), (backup[1], &*self.backup.0)];
        let primary = [(primary[0], entries), (primary[1], &*self.primary.0)];
        // UEFI wants the backup first. If it is the only one that is left, then not.
        let [a, b] = if self.only_backup {
            [primary, backup]
        } else {
            [backup, primary]
        };
        Ok([a[0], a[1], b[0], b[1]])
    }

    pub fn written(&mut self) {
        self.only_backup = false;
    }

    /// `recount_resize()`: whether an existing partition can get another start and size, `None` for those it has. It cannot if other
    /// partitions are in the way.
    pub fn check_resize(
        &self,
        m: &Metrics,
        partno: usize,
        start: Option<u64>,
        size: Option<u64>,
    ) -> Result<(u64, Option<u64>)> {
        let areas = self.areas(&m.without_grain())?;
        let current = areas.iter().find(|a| a.partno == Some(partno));
        let current = *current.ok_or(Errno::EINVAL)?;
        let is_usable = |a: &Area| a.partno.is_none_or(|n| n == partno);

        if let Some(start) = start {
            let area = areas.iter().find(|a| a.contains(start));
            let is_ok = match area {
                Some(area) => is_usable(area),
                // Too little space in front of the first partition is not in the list.
                None => start >= m.first_lba && start < m.first_lba + m.grain / m.sector_size,
            };
            if !is_ok {
                return Err(Errno::ERANGE);
            }
        }
        let start = start.or(current.start).unwrap_or(u64::MAX);
        let Some(current_size) = current.size else {
            return Ok((start, size));
        };

        // `resize_get_last_possible()`
        let mut areas = areas
            .iter()
            .filter(|a| a.start.is_some() && a.size.is_some())
            .skip_while(|a| !a.contains(start))
            .take_while(|a| is_usable(a));
        let last = areas.by_ref().last().ok_or(Errno::ERANGE)?;
        let (Some(last_start), Some(last_size)) = (last.start, last.size) else {
            return Err(Errno::ERANGE);
        };
        let max = last_start.wrapping_add(last_size).wrapping_sub(start);
        if size.unwrap_or(current_size) > max {
            return Err(Errno::ERANGE);
        }
        Ok((start, size))
    }

    /// `fdisk_get_partitions()` and `fdisk_get_freespaces()`, ordered by the start.
    fn areas(&self, m: &Metrics) -> Result<Vec<Area>> {
        let mut areas: Vec<Area> = (0..self.len())
            .filter_map(|i| self.partition(i))
            .map(|p| Area {
                partno: p.partno,
                start: p.start,
                size: p.size,
            })
            .collect();
        let mut partitions = areas.clone();
        partitions.sort_by_key(|a| a.start);

        let mut last = m.first_lba;
        let mut is_first = true;
        for a in &partitions {
            let Some(start) = a.start else { continue };
            let is_gap =
                last.wrapping_add(1) < start || is_first && m.align(last, Direction::Up) < start;
            if is_gap && let Some(free) = Area::free(m, last, is_first, start - 1)? {
                // Behind the last one that ends in front of it
                let mut best: Option<(usize, u64)> = None;
                for (i, end) in areas.iter().map(Area::end).enumerate() {
                    if let Some(end) = end
                        && Some(end) < free.start
                        && best.is_none_or(|(_, best)| best < end)
                    {
                        best = Some((i, end));
                    }
                }
                areas.insert(best.map_or(0, |(i, _)| i + 1), free);
            }
            last = a.end().map_or(last, |end| end.max(last));
            is_first = false;
        }
        if last.wrapping_add(1) < m.last_lba.wrapping_sub(1) {
            let is_first = is_first && last <= m.first_lba;
            areas.extend(Area::free(m, last, is_first, m.last_lba)?);
        }
        areas.sort_by_key(|a| a.start);
        Ok(areas)
    }
}

fn set_name(entry: &mut [u8], name: &[u8]) {
    if let Some(units) = encode_name(name) {
        for (i, unit) in units.iter().enumerate() {
            put(entry, Entry::NAME + 2 * i, &unit.to_le_bytes());
        }
    }
}

/// A partition, or free space without a number
#[derive(Clone, Copy, Debug)]
struct Area {
    partno: Option<usize>,
    start: Option<u64>,
    size: Option<u64>,
}

impl Area {
    fn end(&self) -> Option<u64> {
        let (start, size) = (self.start?, self.size?);
        Some(start.wrapping_add(size).wrapping_sub((size != 0).into()))
    }

    fn contains(&self, lba: u64) -> bool {
        let (Some(start), Some(size)) = (self.start, self.size) else {
            return false;
        };
        (start..start.wrapping_add(size)).contains(&lba)
    }

    /// `new_freespace()`: from `last` on, or from behind it if it is not the first one, to `end`.
    fn free(m: &Metrics, last: u64, is_first: bool, end: u64) -> Result<Option<Self>> {
        // libfdisk aborts if this is the wrong way round, which takes a partition at the end of all numbers.
        let start = if is_first {
            last
        } else {
            last.checked_add(1).ok_or(Errno::ERANGE)?
        };
        if start == end {
            return Ok(None);
        }
        if start < m.first_lba || start > end {
            return Err(Errno::ERANGE);
        }
        let start = m.align_in_range(start, start, end);
        let size = end.wrapping_sub(start).wrapping_add(1);
        Ok((size != 0).then_some(Self {
            partno: None,
            start: Some(start),
            size: Some(size),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use sd_blkid::Topology;

    use super::*;

    struct Image(RefCell<Vec<u8>>);

    impl Device for Image {
        fn read(&self, offset: u64, buffer: &mut [u8]) -> Result {
            let image = self.0.borrow();
            let data = image.get(offset as usize..offset as usize + buffer.len());
            buffer.copy_from_slice(data.ok_or(Errno::EINVAL)?);
            Ok(())
        }
    }

    impl Image {
        const SECTORS: usize = 2048;

        fn new() -> Self {
            Self(vec![0; 512 * Self::SECTORS].into())
        }

        fn metrics(&self) -> Metrics {
            let size = self.0.borrow().len() as u64;
            Metrics::new(Topology::default(), 512, size, 0)
        }

        fn read_table(&self) -> Option<Gpt> {
            Gpt::read(self, &self.metrics(), false)
        }

        fn write(&self, (offset, data): Write<'_>) {
            put(&mut self.0.borrow_mut(), offset as usize, data);
        }

        fn write_table(&self, gpt: &mut Gpt) {
            for write in gpt.writes(&self.metrics()).unwrap() {
                self.write(write);
            }
        }

        fn destroy(&self, sector: usize) {
            self.0.borrow_mut()[sector * 512] ^= 1;
        }
    }

    fn table(m: &Metrics, starts: &[u64]) -> Gpt {
        let mut gpt = Gpt::new(m).unwrap();
        for start in starts {
            let pa = FdiskPartition {
                start: Some(*start),
                size: Some(10),
                partno_follow_default: true,
                size_explicit: true,
                ..FdiskPartition::default()
            };
            gpt.add(m, &pa).unwrap();
        }
        gpt
    }

    fn starts(gpt: &Gpt) -> Vec<u64> {
        let partitions = (0..gpt.len()).filter_map(|i| gpt.partition(i));
        partitions.filter_map(|p| p.start).collect()
    }

    #[test]
    fn there_is_a_valid_table_whenever_writing_is_interrupted() {
        const BACKUP_HEADER: usize = Image::SECTORS - 1;
        for destroyed in [
            None,
            Some(1),
            Some(2),
            Some(BACKUP_HEADER),
            Some(BACKUP_HEADER - 1),
        ] {
            let image = Image::new();
            let m = image.metrics();
            let (old, new) = (vec![100, 200], vec![300]);
            image.write_table(&mut table(&m, &old));
            if let Some(sector) = destroyed {
                image.destroy(sector);
            }

            let mut gpt = image.read_table().unwrap();
            assert_eq!(starts(&gpt), old);
            for i in 0..old.len() {
                gpt.delete(i).unwrap();
            }
            let pa = FdiskPartition {
                partno: Some(0),
                start: Some(new[0]),
                size: Some(1),
                ..FdiskPartition::default()
            };
            gpt.add(&m, &pa).unwrap();
            for (offset, data) in gpt.writes(&m).unwrap() {
                for n in [1, data.len() / 2, data.len()] {
                    image.write((offset, &data[..n]));
                    let now = starts(&image.read_table().expect("a valid table"));
                    assert!(now == old || now == new, "{destroyed:?}: {now:?}");
                }
            }
            assert_eq!(starts(&image.read_table().unwrap()), new);
            image.destroy(1);
            assert_eq!(starts(&image.read_table().unwrap()), new);
        }
    }

    #[test]
    fn a_backup_for_another_array_is_replaced() {
        let image = Image::new();
        let m = image.metrics();
        let mut gpt = table(&m, &[100]);
        image.write_table(&mut gpt);
        gpt.backup.set_u32(F32::Entries, 4);
        gpt.backup.update_checksums(&gpt.entries[..4 * 128]);
        image.write(((Image::SECTORS as u64 - 1) * 512, &gpt.backup.0));

        let gpt = image.read_table().unwrap();
        assert_eq!(gpt.backup.u32(F32::Entries), 128);
        assert_eq!(starts(&gpt), [100]);
    }

    #[test]
    fn a_backup_alone_gets_a_primary_header_in_its_place() {
        let image = Image::new();
        let m = image.metrics();
        let mut gpt = table(&m, &[100]);
        gpt.backup.set_u64(F64::AlternativeLba, 5000);
        image.write_table(&mut gpt);
        image.destroy(1);

        let mut gpt = image.read_table().unwrap();
        assert_eq!(gpt.primary.u64(F64::MyLba), 1);
        assert_eq!(starts(&gpt), [100]);
        image.write_table(&mut gpt);
        image.destroy(Image::SECTORS - 1);
        assert_eq!(starts(&image.read_table().unwrap()), [100]);
    }

    #[test]
    fn copies_that_overlap_are_not_written() {
        let image = Image::new();
        let m = image.metrics();
        for lba in [0, 1, 2, 33, m.total_sectors - 32, m.total_sectors - 1] {
            let mut gpt = table(&m, &[100]);
            gpt.backup.set_u64(F64::EntriesLba, lba);
            assert_eq!(gpt.writes(&m).unwrap_err(), Errno::EINVAL, "{lba}");
        }
        let mut gpt = table(&m, &[100]);
        gpt.backup.set_u64(F64::EntriesLba, 34);
        assert!(gpt.writes(&m).is_ok());
    }

    #[test]
    fn partitions_that_overlap_are_not_written() {
        let m = Image::new().metrics();
        let mut gpt = table(&m, &[100, 200]);
        gpt.set(
            0,
            &FdiskPartition {
                size: Some(101),
                ..FdiskPartition::default()
            },
        )
        .unwrap();
        assert_eq!(gpt.writes(&m).unwrap_err(), Errno::EINVAL);
    }

    #[test]
    fn a_partition_grows_only_into_free_space() {
        let m = Image::new().metrics();
        let gpt = table(&m, &[100, 200]);
        let check = |start, size| gpt.check_resize(&m, 0, start, size);
        assert_eq!(check(None, Some(100)), Ok((100, Some(100))));
        assert_eq!(check(None, Some(101)), Err(Errno::ERANGE));
        assert_eq!(check(Some(50), None), Ok((50, None)));
        assert_eq!(check(Some(205), None), Err(Errno::ERANGE));
        assert_eq!(check(Some(300), Some(5)), Ok((300, Some(5))));
    }

    #[test]
    fn attributes_are_words_and_numbers() {
        assert_eq!(attrs_to_string(0), None);
        assert_eq!(attrs_to_string(1 << 20).as_deref(), Some(""));
        let attrs = 0b101 | 1 << 48 | 1 << 63;
        let text = "RequiredPartition LegacyBIOSBootable GUID:48,63";
        assert_eq!(attrs_to_string(attrs).as_deref(), Some(text));
        assert_eq!(attrs_from_string(text), Ok(attrs));
        assert_eq!(attrs_from_string("60, 63"), Ok(1 << 60 | 1 << 63));
        assert_eq!(attrs_from_string(MISSPELLED.1), Ok(1));
        assert_eq!(attrs_from_string("0x3c,077"), Ok(1 << 60 | 1 << 63));
        for refused in [
            "0", "47", "64", "057", "080", "0x", "0x2f", "GUID:", "60x", "60,,63", "nonsense",
        ] {
            assert_eq!(attrs_from_string(refused), Err(Errno::EINVAL), "{refused}");
        }
    }

    #[test]
    fn names_are_utf16() {
        let read = |name: &[u8]| {
            let units = encode_name(name)?;
            Some(decode_name(&units.map(u16::to_le_bytes).concat()))
        };
        assert_eq!(
            read("r\u{f6}\u{f6}t \u{20ac}".as_bytes()).unwrap(),
            "r\u{f6}\u{f6}t \u{20ac}".as_bytes()
        );
        assert_eq!(read(&[b'x'; 40]).unwrap(), [b'x'; 36]);
        assert_eq!(read("\u{1f600}".as_bytes()), None);
        assert_eq!(read(b"\xff"), None);
        // But a table can have it.
        assert_eq!(decode_name(&[0x3d, 0xd8, 0, 0xde]), "\u{1f600}".as_bytes());
        assert_eq!(decode_name(&[0x3d, 0xd8, 0x41, 0]), b"\xed\xa0\xbdA");
    }
}
