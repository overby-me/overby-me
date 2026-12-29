use super::prelude::*;

const LABEL_SIZE: u64 = 256 * 1024;
const LABELS: u64 = 4;
/// In a label: a list of names and values.
const NVPAIRS_OFFSET: u64 = 16 * 1024;
const NVPAIRS_SIZE: u64 = 112 * 1024;
const MIN_DEVICE_SIZE: u64 = 64 << 20;

const TYPE_UNKNOWN: u32 = 0;
const TYPE_UINT64: u32 = 8;
const TYPE_STRING: u32 = 9;
const TYPE_DIRECTORY: u32 = 19;

const STATE_SPARE: u64 = 3;
const STATE_L2CACHE: u64 = 4;
/// The highest there is
const STATE_POTENTIALLY_ACTIVE: u64 = 7;

/// Two labels are at each end.
fn label_offset(size: u64, label: u64) -> u64 {
    let at_end = size - size % LABEL_SIZE - LABELS * LABEL_SIZE;
    label * LABEL_SIZE + if label < LABELS / 2 { 0 } else { at_end }
}

/// Size, something, length of the name; the name, padded; the value
const PAIR_HEADER: usize = 12;

struct Pair<'a> {
    name: &'a [u8],
    /// With its type, which is known to be there
    value: &'a [u8],
    /// How many directories it is in
    level: u32,
}

impl Pair<'_> {
    /// Like `strncmp()` with the length of the name, so that the start of a name is that name as well.
    fn is(&self, name: &str) -> bool {
        let own = until_nul(self.name);
        own == name.as_bytes() || own.len() == self.name.len() && name.as_bytes().starts_with(own)
    }

    fn kind(&self) -> u32 {
        self.value.be32(0)
    }

    fn is_uint64(&self, name: &str) -> bool {
        self.kind() == TYPE_UINT64 && self.is(name)
    }

    fn uint64(&self) -> Option<u64> {
        (self.value.len() >= 16).then(|| self.value.be64(8))
    }

    fn string(&self) -> Option<&[u8]> {
        let len = self.value.get(8..12)?.be32(0) as usize;
        self.value[12..].get(..len)
    }
}

/// Goes through the list until `f` returns `None`. Returns whether all of it was good.
fn for_each_pair(list: &[u8], mut f: impl FnMut(&Pair<'_>) -> Option<()>) -> bool {
    let mut rest = list;
    let mut level = 0;
    while rest.len() > PAIR_HEADER {
        let (size, name_len) = (rest.be32(0) as usize, rest.be32(8) as usize);
        if size == 0 {
            // The end of a directory, or of all.
            if level == 0 {
                break;
            }
            level -= 1;
            rest = &rest[8..];
            continue;
        }
        let value_at = PAIR_HEADER + name_len.next_multiple_of(4);
        if size > rest.len() || value_at + 4 > size {
            return false;
        }
        let pair = Pair {
            name: &rest[PAIR_HEADER..PAIR_HEADER + name_len],
            value: &rest[value_at..size],
            level,
        };
        let mut next = size;
        match pair.kind() {
            TYPE_UNKNOWN => return false,
            TYPE_DIRECTORY => {
                // What is in it follows as if it was next to it.
                if pair.value.len() < 16 {
                    return false;
                }
                next = value_at + 16;
                level += 1;
            }
            _ => {
                if f(&pair).is_none() {
                    return false;
                }
            }
        }
        rest = &rest[next..];
    }
    true
}

/// Whether this is the label of a pool, or of a device for one.
fn is_label(list: &[u8]) -> bool {
    let (mut guid, mut state, mut txg) = (0, u64::MAX, 0);
    let is_good = for_each_pair(list, |pair| {
        if pair.level > 0 {
            return Some(());
        }
        if pair.is_uint64("guid") {
            guid = pair.uint64()?;
        } else if pair.is_uint64("state") {
            state = pair.uint64()?;
        } else if pair.is_uint64("txg") {
            txg = pair.uint64()?;
        }
        Some(())
    });
    is_good
        && guid != 0
        && state <= STATE_POTENTIALLY_ACTIVE
        && (matches!(state, STATE_L2CACHE | STATE_SPARE) || txg > 0)
}

fn set_values(pr: &mut Probe<'_>, list: &[u8]) {
    let mut found = 0;
    for_each_pair(list, |pair| {
        let top = pair.level == 0;
        if top && pair.kind() == TYPE_STRING && pair.is("name") {
            pr.set_label(pair.string()?);
        } else if top && pair.is_uint64("guid") {
            pr.set_value("UUID_SUB", pair.uint64()?.to_string());
        } else if top && pair.is_uint64("pool_guid") {
            let guid = pair.uint64()?;
            pr.set_formatted_uuid(&guid.to_ne_bytes(), guid.to_string());
        } else if pair.is_uint64("ashift") {
            let shift = pair.uint64()?;
            if shift < 32 {
                pr.set_fsblocksize(1 << shift);
                pr.set_block_size(1 << shift);
            }
        } else if top && pair.is_uint64("version") {
            pr.set_version(pair.uint64()?.to_string());
        } else {
            return Some(());
        }
        found += 1;
        (found < 5).then_some(())
    });
}

fn probe_zfs(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if pr.size < MIN_DEVICE_SIZE {
        return Ok(false);
    }
    // Once a label had another byte order this says so for the others too, as libblkid does.
    let mut is_swapped = false;
    for label in 0..LABELS {
        let offset = label_offset(pr.size, label) + NVPAIRS_OFFSET;
        if (pr.is_regular_file() || pr.is_wholedisk())
            && crate::partitions::is_covered(pr, offset, NVPAIRS_SIZE)
        {
            continue;
        }
        let Ok(Some(list)) = pr.buffer(offset, NVPAIRS_SIZE) else {
            continue;
        };
        // The header has the encoding and the byte order. The size of the first pair is at its end.
        let (encoding, byte_order, first_size) = (list[0], list[1], list.be32(12));
        if encoding != 1 || first_size == 0 || !(0..=1).contains(&byte_order.cast_signed()) {
            continue;
        }
        is_swapped |= byte_order != u8::from(cfg!(target_endian = "little"));
        let pairs = &list[PAIR_HEADER..];
        if !is_label(pairs) {
            continue;
        }
        set_values(pr, pairs);
        pr.set_magic(offset, &list[..16]);
        pr.set_fsendianness(if is_swapped == cfg!(target_endian = "little") {
            &Endianness::Big
        } else {
            &Endianness::Little
        });
        return Ok(true);
    }
    Ok(false)
}

pub(super) static ZFS: IdInfo =
    IdInfo::new("zfs_member", Usage::FILESYSTEM, probe_zfs, &[]).min_size(MIN_DEVICE_SIZE);
