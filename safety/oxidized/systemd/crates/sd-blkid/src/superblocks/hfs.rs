use super::prelude::*;
use crate::checksum::md5;

const SECTOR_SIZE: u32 = 512;
const EXTENTS: usize = 8;
const NODE_LEAF: u8 = 0xff;
const NODE_HEADER_SIZE: usize = 14;
const CATALOG_KEY_SIZE: usize = 518;
const ROOT_PARENT_ID: u32 = 1;

/// Like Mac OS X, which hashes the ID that the Finder has given the volume.
fn set_hfs_uuid(pr: &mut Probe<'_>, id: &[u8]) {
    const NAMESPACE: [u8; 16] = [
        0xb3, 0xe2, 0x0f, 0x39, 0xf2, 0x92, 0x11, 0xd6, 0x97, 0xa4, 0x00, 0x30, 0x65, 0x43, 0xec,
        0xac,
    ];
    if is_empty_id(id) {
        return;
    }
    let mut uuid = md5(&[&NAMESPACE, id].concat());
    uuid[6] = 0x30 | uuid[6] & 0x0f;
    uuid[8] = 0x80 | uuid[8] & 0x3f;
    pr.set_uuid(&uuid);
}

fn is_hfsplus(signature: &[u8]) -> bool {
    signature == b"H+" || signature == b"HX"
}

fn probe_hfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 130)? else {
        return Ok(false);
    };
    let block_size = sb.be32(20);
    if is_hfsplus(&sb[124..126]) || block_size == 0 || !block_size.is_multiple_of(SECTOR_SIZE) {
        return Ok(false);
    }
    set_hfs_uuid(pr, &sb[116..124]);
    let label_len = usize::from(sb[36]).min(27);
    pr.set_label(&sb[37..37 + label_len]);
    Ok(true)
}

/// Where the volume starts: the wrapper of an old HFS may be around it. `None` if it is not HFS+.
fn volume_offset(sb: &[u8]) -> Option<u64> {
    if !sb.starts_with(b"BD") {
        return Some(0);
    }
    let block_size = sb.be32(20);
    if !is_hfsplus(&sb[124..126])
        || block_size < SECTOR_SIZE
        || !block_size.is_multiple_of(SECTOR_SIZE)
    {
        return None;
    }
    let (first_block, embedded_block) = (sb.be16(28), sb.be16(126));
    Some(u64::from(first_block) * 512 + u64::from(embedded_block) * u64::from(block_size))
}

/// The leaf of the catalog that has the entry of the root directory, whose name is the label. `None` if there is something wrong
/// with it, which is no reason to doubt the file system. The error is that of reading.
fn read_label(pr: &mut Probe<'_>, off: u64, header: &[u8]) -> Result<Option<Vec<u8>>> {
    let block_size = u64::from(header.be32(40));
    let extent = |i: usize| (header.be32(288 + i * 8), header.be32(292 + i * 8));
    let Some(head) = pr.buffer(off + u64::from(extent(0).0) * block_size, 0x2000)? else {
        return Ok(None);
    };
    let head = &head[NODE_HEADER_SIZE..];
    let (leaf_count, leaf_head, node_size) = (head.be32(6), head.be32(10), head.be16(18));
    if usize::from(node_size) < NODE_HEADER_SIZE + CATALOG_KEY_SIZE || leaf_count == 0 {
        return Ok(None);
    }
    let mut block = u64::from(leaf_head) * u64::from(node_size) / block_size;
    let mut start = None;
    for (first, count) in (0..EXTENTS).map(extent) {
        if count == 0 {
            break;
        }
        if block < count.into() {
            start = Some(u64::from(first) + block);
            break;
        }
        block -= u64::from(count);
    }
    let Some(start) = start else {
        return Ok(None);
    };
    let leaf = off.checked_add(start.wrapping_mul(block_size));
    let Some(leaf) = leaf
        .map(|at| pr.buffer(at, node_size.into()))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    let (kind, records) = (leaf[8], leaf.be16(10));
    let key = &leaf[NODE_HEADER_SIZE..];
    let (parent_id, name_len) = (key.be32(2), usize::from(key.be16(6)));
    if records == 0 || kind != NODE_LEAF || parent_id != ROOT_PARENT_ID || name_len > 255 {
        return Ok(None);
    }
    Ok(Some(key[8..8 + name_len * 2].to_vec()))
}

fn probe_hfsplus(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 130)? else {
        return Ok(false);
    };
    let Some(off) = volume_offset(&sb) else {
        return Ok(false);
    };
    let Some(header) = pr.buffer(off + pr.magic_offset(mag), 512)? else {
        return Ok(false);
    };
    let block_size = header.be32(40);
    if !is_hfsplus(&header[..2]) || block_size < SECTOR_SIZE || !block_size.is_power_of_two() {
        return Ok(false);
    }
    let catalog = off + u64::from(header.be32(288)) * u64::from(block_size);
    if catalog > pr.size {
        return Ok(false);
    }
    set_hfs_uuid(pr, &header[104..112]);
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    if let Some(label) = read_label(pr, off, &header)? {
        pr.set_utf8_label(&label, Encoding::Utf16Be);
    }
    Ok(true)
}

pub(super) static HFS: IdInfo = IdInfo::new(
    "hfs",
    Usage::FILESYSTEM,
    probe_hfs,
    &[Magic::new(b"BD", 1, 0)],
)
.tolerant();
pub(super) static HFSPLUS: IdInfo = IdInfo::new(
    "hfsplus",
    Usage::FILESYSTEM,
    probe_hfsplus,
    &[
        Magic::new(b"BD", 1, 0),
        Magic::new(b"H+", 1, 0),
        Magic::new(b"HX", 1, 0),
    ],
);
