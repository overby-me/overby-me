use std::cmp::Ordering;

use sd_basic::Errno;

use super::prelude::*;
use crate::probe::Bytes;

const NAME_LENGTH: u64 = 32;
const SUPER_MAGIC1: u32 = 0x4246_5331;
const SUPER_MAGIC2: u32 = 0xdd12_1031;
const SUPER_MAGIC3: u32 = 0x15b6_830e;
const SUPER_FS_ENDIAN: u32 = 0x4249_4745;
const INODE_MAGIC1: u32 = 0x3bbe_0ad9;
const TREE_MAGIC: u32 = 0x69f6_c2e8;
const TREE_NULL: i64 = -1;
const UINT64_TYPE: u32 = 0x554c_4c47;
/// The name of the attribute that has the ID, which is one of a file, of 64 bits
const ID_NAME: &[u8] = b"be:volume_id";
const ID_SIZE: u16 = 8;

const RUN_SIZE: usize = 8;
const INODE_SIZE: usize = 232;
const NODE_HEADER_SIZE: usize = 28;
const MAX_TREE_DEPTH: u32 = 100;

/// Numbers have the byte order of the machine that made the file system.
#[derive(Clone, Copy)]
struct Order {
    is_little: bool,
}

impl Order {
    fn u16(self, b: &[u8], at: usize) -> u16 {
        if self.is_little {
            b.le16(at)
        } else {
            b.be16(at)
        }
    }
    fn u32(self, b: &[u8], at: usize) -> u32 {
        if self.is_little {
            b.le32(at)
        } else {
            b.be32(at)
        }
    }
    fn i64(self, b: &[u8], at: usize) -> i64 {
        let n = if self.is_little {
            b.le64(at)
        } else {
            b.be64(at)
        };
        n.cast_signed()
    }
}

struct Befs {
    order: Order,
    block_shift: u32,
    /// Of an allocation group. Together with that of a block it is less than 64.
    group_shift: u32,
}

/// `struct block_run`: blocks that follow each other, as an offset and a length
#[derive(Clone, Copy)]
struct Run {
    offset: u64,
    len: i64,
}

/// Which way the key that is wanted lies from another one
enum Side {
    Is(Ordering),
    /// The node makes no sense.
    Bad,
}

impl Befs {
    fn run(&self, b: &[u8], at: usize) -> Run {
        let (group, start, len) = (
            u64::from(self.order.u32(b, at)),
            u64::from(self.order.u16(b, at + 4)),
            i64::from(self.order.u16(b, at + 6)),
        );
        let group = group << self.group_shift << self.block_shift;
        Run {
            offset: group.wrapping_add(start << self.block_shift),
            len: len << self.block_shift,
        }
    }

    fn read_run(pr: &mut Probe<'_>, run: Run) -> Result<Option<Bytes>> {
        pr.buffer(run.offset, run.len as u64)
    }

    fn read_in_run(pr: &mut Probe<'_>, run: Run, offset: i64, len: u32) -> Result<Option<Bytes>> {
        if offset.saturating_add(len.into()) > run.len {
            return Ok(None);
        }
        pr.buffer(run.offset.wrapping_add_signed(offset), len.into())
    }

    /// Reads from the data of an inode, whose runs are in it, in blocks that it points to, or in blocks that these point to.
    fn read_data(
        &self,
        pr: &mut Probe<'_>,
        inode: &[u8],
        mut start: i64,
        len: u32,
    ) -> Result<Option<Bytes>> {
        let data = &inode[72..216];
        let max_direct = self.order.i64(data, 96);
        let max_indirect = self.order.i64(data, 112);
        let max_double_indirect = self.order.i64(data, 128);
        let find = |runs: &[u8], mut start: i64| {
            runs.as_chunks::<RUN_SIZE>().0.iter().find_map(|run| {
                let run = self.run(run, 0);
                if start < run.len {
                    return Some((run, start));
                }
                start -= run.len;
                None
            })
        };
        let found = if start < max_direct {
            find(&data[..96], start)
        } else if start < max_indirect {
            start = start.wrapping_sub(max_direct);
            if start < 0 {
                return Ok(None);
            }
            let Some(runs) = Self::read_run(pr, self.run(data, 104))? else {
                return Ok(None);
            };
            find(&runs, start)
        } else if start < max_double_indirect {
            start = start.wrapping_sub(max_indirect);
            let runs = self.run(data, 120);
            let per_block = runs.len / RUN_SIZE as i64;
            if start < 0 || per_block == 0 {
                return Ok(None);
            }
            let (outer, inner) = (
                start / (per_block * runs.len),
                start % (per_block * runs.len),
            );
            let (inner, start) = (inner / runs.len, inner % runs.len);
            if outer >= per_block {
                return Ok(None);
            }
            let Some(outer_runs) = Self::read_run(pr, runs)? else {
                return Ok(None);
            };
            let runs = self.run(&outer_runs, outer as usize * RUN_SIZE);
            if inner >= runs.len / RUN_SIZE as i64 {
                return Ok(None);
            }
            let Some(inner_runs) = Self::read_run(pr, runs)? else {
                return Ok(None);
            };
            Some((self.run(&inner_runs, inner as usize * RUN_SIZE), start))
        } else {
            None
        };
        match found {
            Some((run, start)) => Self::read_in_run(pr, run, start, len),
            None => Ok(None),
        }
    }

    /// How the key at `index` of a node compares to the one that is wanted. The lengths of the keys count from the first one.
    fn compare(&self, keys: &[u8], lengths: &[u8], index: usize) -> Side {
        let end = |index: usize| self.order.u16(lengths, index * 2);
        let start = index.checked_sub(1).map_or(0, end);
        let len = end(index).wrapping_sub(start);
        let Some(key) = keys.get(start.into()..usize::from(start) + usize::from(len)) else {
            return Side::Bad;
        };
        let common = key.len().min(ID_NAME.len());
        match key[..common].cmp(&ID_NAME[..common]) {
            // libblkid takes this difference of the lengths for its error code.
            Ordering::Equal if key.len() + 2 == ID_NAME.len() => Side::Bad,
            Ordering::Equal => Side::Is(key.len().cmp(&ID_NAME.len())),
            other => Side::Is(other),
        }
    }

    /// The value of the ID's name in a directory, which is a B+ tree: the block of an inode. 0 if the search went on for too long.
    fn find_id_attribute(&self, pr: &mut Probe<'_>, directory: &[u8]) -> Result<Option<i64>> {
        let Some(header) = self.read_data(pr, directory, 0, 40)? else {
            return Ok(None);
        };
        let node_size = self.order.u32(&header, 4);
        if self.order.u32(&header, 0) != TREE_MAGIC || (node_size as usize) < NODE_HEADER_SIZE {
            return Ok(None);
        }
        let mut pointer = self.order.i64(&header, 16);
        for _ in 0..MAX_TREE_DEPTH {
            let Some(node) = self.read_data(pr, directory, pointer, node_size)? else {
                return Ok(None);
            };
            let overflow = self.order.i64(&node, 16);
            let is_leaf = overflow == TREE_NULL;
            let (count, keys_len) = (
                usize::from(self.order.u16(&node, 24)),
                usize::from(self.order.u16(&node, 26)),
            );
            let lengths_at = (NODE_HEADER_SIZE + keys_len).next_multiple_of(8);
            let values_at = lengths_at + count * 2;
            let is_odd = node.as_ptr().addr() % 2 != 0;
            if count == 0 || values_at + count * 8 > node.len() || is_odd {
                return Ok(None);
            }
            let keys = &node[NODE_HEADER_SIZE..NODE_HEADER_SIZE + keys_len];
            let lengths = &node[lengths_at..values_at];
            let value = |index: usize| self.order.i64(&node, values_at + index * 8);

            let mut index = count - 1;
            let mut side = self.compare(keys, lengths, index);
            pointer = match side {
                Side::Bad => return Ok(None),
                Side::Is(Ordering::Equal) if is_leaf => return Ok(Some(value(index))),
                Side::Is(Ordering::Equal) => value(index),
                Side::Is(Ordering::Less) => overflow,
                Side::Is(Ordering::Greater) => {
                    let (mut first, mut end) = (0, count);
                    while first < end {
                        // The middle one of an even number is the lower one.
                        index = (first + end - 1) / 2;
                        side = self.compare(keys, lengths, index);
                        match side {
                            Side::Bad => return Ok(None),
                            Side::Is(Ordering::Equal) if is_leaf => {
                                return Ok(Some(value(index)));
                            }
                            Side::Is(Ordering::Equal) => break,
                            Side::Is(Ordering::Less) => first = index + 1,
                            Side::Is(Ordering::Greater) => end = index,
                        }
                    }
                    match side {
                        Side::Is(Ordering::Less) if index + 1 < count => value(index + 1),
                        Side::Is(Ordering::Less) => overflow,
                        _ => value(index),
                    }
                }
            };
            if is_leaf {
                break;
            }
        }
        Ok(Some(0))
    }

    /// Small attributes are in the inode itself.
    fn find_small_id(&self, root: &[u8]) -> Option<[u8; 8]> {
        let inode_size = self.order.u32(root, 64) as usize;
        let small = &root[INODE_SIZE..];
        let small = &small[..small.len().min(inode_size)];
        let mut at = 0;
        while at + 8 <= small.len() {
            let entry = &small[at..];
            let kind = self.order.u32(entry, 0);
            let (name_size, data_size) = (self.order.u16(entry, 4), self.order.u16(entry, 6));
            let size = 8 + usize::from(name_size) + 3 + usize::from(data_size) + 1;
            if size > entry.len() {
                break;
            }
            if kind == UINT64_TYPE
                && usize::from(name_size) == ID_NAME.len()
                && data_size == ID_SIZE
                && until_nul(&entry[8..size]) == ID_NAME
            {
                return Some(entry.bytes(8 + ID_NAME.len() + 3));
            }
            if kind == 0 && name_size == 0 && data_size == 0 {
                break;
            }
            at += size;
        }
        None
    }

    /// The ID as it is on the disk, zero if there is none. `None` if this is no file system after all.
    fn read_id(&self, pr: &mut Probe<'_>, sb: &[u8]) -> Result<Option<[u8; 8]>> {
        const NO_ID: [u8; 8] = [0; 8];
        let read_inode = |pr: &mut Probe<'_>, run| {
            let inode = Self::read_run(pr, run)?;
            Ok::<_, Errno>(inode.filter(|b| self.order.u32(b, 0) == INODE_MAGIC1))
        };
        let Some(root) = read_inode(pr, self.run(sb, 116))? else {
            return Ok(None);
        };
        if let Some(id) = self.find_small_id(&root).filter(|id| *id != NO_ID) {
            return Ok(Some(id));
        }
        if is_empty_id(&root[52..60]) {
            return Ok(Some(NO_ID));
        }
        let Some(directory) = read_inode(pr, self.run(&root, 52))? else {
            return Ok(None);
        };
        let block = match self.find_id_attribute(pr, &directory)? {
            Some(0) => return Ok(Some(NO_ID)),
            Some(block @ 1..) => block as u64,
            // A negative number becomes an error code in libblkid.
            Some(n) if n as i32 == 0 => return Ok(Some(NO_ID)),
            Some(n) if (n as i32) < 0 && n != -i64::from(libc::ENOENT) => return Err(Errno::EIO),
            _ => return Ok(None),
        };
        let run = Run {
            offset: block << self.block_shift,
            len: 1 << self.block_shift,
        };
        let Some(attribute) = read_inode(pr, run)? else {
            return Ok(None);
        };
        let data = self.run(&attribute, 72);
        if self.order.u32(&attribute, 60) != UINT64_TYPE
            || self.order.i64(&attribute, 208) != i64::from(ID_SIZE)
            || data.len != 1 << self.block_shift
        {
            return Ok(Some(NO_ID));
        }
        Ok(Self::read_run(pr, data)?.map(|data| data.bytes(0)))
    }
}

fn probe_befs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.buffer(mag.sboff - NAME_LENGTH, 164)? else {
        return Ok(false);
    };
    let is_super = |order: &Order| {
        order.u32(&sb, 32) == SUPER_MAGIC1
            && order.u32(&sb, 68) == SUPER_MAGIC2
            && order.u32(&sb, 112) == SUPER_MAGIC3
            && order.u32(&sb, 36) == SUPER_FS_ENDIAN
    };
    let orders = [true, false].map(|is_little| Order { is_little });
    let Some(order) = orders.into_iter().find(is_super) else {
        return Ok(false);
    };
    let (block_size, block_shift) = (order.u32(&sb, 40), order.u32(&sb, 44));
    let group_shift = order.u32(&sb, 76);
    if !(10..=13).contains(&block_shift)
        || block_size != 1 << block_shift
        || group_shift >= 64 - block_shift
    {
        return Ok(false);
    }
    let befs = Befs {
        order,
        block_shift,
        group_shift,
    };
    let Some(id) = befs.read_id(pr, &sb)? else {
        return Ok(false);
    };
    pr.set_label_if_any(&sb[..32]);
    pr.set_version(if order.is_little {
        "little-endian"
    } else {
        "big-endian"
    });
    pr.set_formatted_uuid(&id, format!("{:016x}", order.i64(&id, 0)));
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    pr.set_fsendianness(if order.is_little {
        &Endianness::Little
    } else {
        &Endianness::Big
    });
    Ok(true)
}

pub(super) static BEFS: IdInfo = IdInfo::new(
    "befs",
    Usage::FILESYSTEM,
    probe_befs,
    &[
        Magic::new(b"BFS1", 0, NAME_LENGTH),
        Magic::new(b"1SFB", 0, NAME_LENGTH),
        Magic::new(b"BFS1", 0, 0x200 + NAME_LENGTH),
        Magic::new(b"1SFB", 0, 0x200 + NAME_LENGTH),
    ],
)
.min_size(1024 * 1440);
