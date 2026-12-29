use super::prelude::*;
use crate::checksum::{crc32c, crc64_we, xxh64};

const SECTOR_SIZE: u32 = 512;
const BCACHE_MAGIC: &[u8] = b"\xc6\x85\x73\xf6\x4e\x1a\x45\xca\x82\x65\xf5\x7f\x48\xba\x6d\x81";
const BCACHEFS_MAGIC: &[u8] = b"\xc6\x85\x73\xf6\x66\xce\x90\xa9\xd9\x6a\x60\xcf\x80\x3d\xf7\xef";
const SB_OFFSET: u64 = 0x1000;
const SB_KBOFF: i64 = 4;
const MAGIC_AT: u64 = 24;

/// Up to the keys, of which there can be 256
const BCACHE_KEYS_AT: u64 = 208;

fn probe_bcache(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 2258)? else {
        return Ok(false);
    };
    let keys = u64::from(sb.le16(206));
    if keys > 256 {
        return Ok(false);
    }
    let Ok(Some(data)) = pr.superblock(mag, BCACHE_KEYS_AT + keys * 8) else {
        return Ok(false);
    };
    if !pr.verify_checksum(crc64_we(&data[8..]), sb.le64(0)) || sb.le64(8) != SB_OFFSET / 512 {
        return Ok(false);
    }
    pr.set_version(sb.le64(16).to_string());
    pr.set_uuid(&sb.bytes(40));
    pr.set_label(&sb[72..104]);
    pr.set_block_size(u32::from(sb.le16(192)) * SECTOR_SIZE);
    pr.set_wiped(0, SB_OFFSET);
    Ok(true)
}

/// Of the superblock, up to its first field
const FIELDS_AT: usize = 752;
const FIELD_MEMBERS_V1: u32 = 1;
const FIELD_DISK_GROUPS: u32 = 5;
const FIELD_MEMBERS_V2: u32 = 11;
const DISK_GROUP_SIZE: usize = 48;

/// Returns the number of the group that this device is in, 0 for none. Members that are shorter than ours do not have all of this.
fn probe_members(pr: &mut Probe<'_>, sb: &[u8], members: &[u8], member_size: usize) -> u8 {
    let (current, count) = (usize::from(sb[122]), usize::from(sb[123]));
    if members.len() != count * member_size || member_size < 16 {
        return 0;
    }
    let current = &members[current * member_size..][..member_size];
    pr.set_uuid_as("UUID_SUB", &current.bytes(0));
    if member_size < 28 {
        return 0;
    }
    let sectors = members.chunks_exact(member_size).fold(0u64, |sum, m| {
        let (buckets, bucket_size) = (m.le64(16), u64::from(m.le16(26)));
        sum.wrapping_add(buckets.wrapping_mul(bucket_size))
    });
    pr.set_fssize(sectors.wrapping_mul(SECTOR_SIZE.into()));
    if member_size < 48 {
        return 0;
    }
    (current.le64(40) >> 20) as u8
}

/// The name of a group, with those of the groups that it is in before it.
fn probe_device_label(pr: &mut Probe<'_>, groups: &[u8], group: u8) {
    let groups = groups.as_chunks::<DISK_GROUP_SIZE>().0;
    let mut path = Vec::new();
    let mut next = u64::from(group);
    while next != 0 {
        let Some(group) = groups.get(next as usize - 1).filter(|_| path.len() < 32) else {
            return;
        };
        let flags = group.le64(32);
        let deleted = flags & 1 != 0;
        if deleted {
            return;
        }
        path.push(until_nul(&group[..32]));
        next = flags >> 6 & 0x3_ffff;
    }
    path.reverse();
    pr.set_id_label("LABEL_SUB", &path.join(&b'.'));
}

fn probe_fields(pr: &mut Probe<'_>, sb: &[u8]) {
    let mut rest = &sb[FIELDS_AT..];
    let mut disk_groups = None;
    let mut group = 0;
    while rest.len() >= 8 {
        let (size, kind) = (u64::from(rest.le32(0)) * 8, rest.le32(4));
        if size < 8 || size > rest.len() as u64 || kind == 0 {
            break;
        }
        let (field, tail) = rest.split_at(size as usize);
        match kind {
            FIELD_MEMBERS_V1 => group = probe_members(pr, sb, &field[8..], 56).max(group),
            FIELD_MEMBERS_V2 if field.len() >= 16 => {
                let member_size = field.le16(8).into();
                group = probe_members(pr, sb, &field[16..], member_size).max(group);
            }
            FIELD_DISK_GROUPS => disk_groups = Some(&field[8..]),
            _ => {}
        }
        rest = tail;
    }
    if let Some(groups) = disk_groups
        && group != 0
    {
        probe_device_label(pr, groups, group);
    }
}

fn verify_checksum(pr: &mut Probe<'_>, sb: &[u8]) -> bool {
    let data = &sb[16..];
    match sb.be64(144) >> 58 {
        1 => pr.verify_checksum(!crc32c(!0, data), sb.le32(0)),
        2 => pr.verify_checksum(crc64_we(data), sb.le64(0)),
        7 => pr.verify_checksum(xxh64(data), sb.le64(0)),
        _ => true,
    }
}

fn probe_bcachefs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, FIELDS_AT as u64)? else {
        return Ok(false);
    };
    let (device, devices, max_size_bits) = (sb[122], sb[123], sb[257]);
    let size = FIELDS_AT as u64 + u64::from(sb.le32(124)) * 8;
    if sb.le64(104) != pr.magic_offset(mag) / u64::from(SECTOR_SIZE)
        || device >= devices
        || max_size_bits > 16
        || size > u64::from(SECTOR_SIZE) << max_size_bits
    {
        return Ok(false);
    }
    let Ok(Some(sb)) = pr.superblock(mag, size) else {
        return Ok(false);
    };
    if !verify_checksum(pr, &sb) {
        return Ok(false);
    }
    pr.set_uuid(&sb.bytes(56));
    pr.set_label(&sb[72..104]);
    let version = sb.le16(16);
    pr.set_version(format!("{}.{}", version >> 10, version & 0x3ff));
    let block_size = u32::from(sb.le16(120)) * SECTOR_SIZE;
    pr.set_block_size(block_size);
    pr.set_fsblocksize(block_size);
    pr.set_wiped(0, SB_OFFSET);
    probe_fields(pr, &sb);
    Ok(true)
}

pub(super) static BCACHE: IdInfo = IdInfo::new(
    "bcache",
    Usage::OTHER,
    probe_bcache,
    &[Magic::new(BCACHE_MAGIC, SB_KBOFF, MAGIC_AT)],
)
.min_size(8192);
pub(super) static BCACHEFS: IdInfo = IdInfo::new(
    "bcachefs",
    Usage::FILESYSTEM,
    probe_bcachefs,
    &[
        Magic::new(BCACHE_MAGIC, SB_KBOFF, MAGIC_AT),
        Magic::new(BCACHEFS_MAGIC, SB_KBOFF, MAGIC_AT),
        Magic::new(BCACHEFS_MAGIC, 1 << 11, MAGIC_AT),
        Magic::new(BCACHEFS_MAGIC, -(1 << 10), MAGIC_AT),
    ],
)
.min_size(256 * SECTOR_SIZE as u64);
