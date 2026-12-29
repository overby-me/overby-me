//! LVM, and other formats of device-mapper.

use super::prelude::*;
use crate::checksum::crc32;

const LVM2_MAGIC: &[u8] = b"LVM2 001";
const LVM2_CRC_SEED: u32 = 0xf597_a6cf;

fn format_lvm_uuid(id: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(38);
    for (i, b) in id.iter().enumerate() {
        if matches!(i, 6 | 10 | 14 | 18 | 22 | 26) {
            out.push(b'-');
        }
        out.push(*b);
    }
    until_nul(&out).to_vec()
}

fn probe_lvm2(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sectors) = pr.superblock(mag, 1024)? else {
        return Ok(false);
    };
    let Some(index) = [0, 1]
        .into_iter()
        .find(|i| sectors[i * 512..].starts_with(b"LABELONE"))
    else {
        return Ok(false);
    };
    let label = &sectors[index * 512..][..512];
    if label.le64(8) != pr.magic_offset(mag) / 512 + index as u64
        || !pr.verify_checksum(crc32(LVM2_CRC_SEED, &label[20..]), label.le32(16))
    {
        return Ok(false);
    }
    let id = &label[32..64];
    pr.set_formatted_uuid(id, format_lvm_uuid(id));
    pr.set_version(LVM2_MAGIC);
    pr.set_wiped(0, 8 * 1024);
    Ok(true)
}

fn probe_lvm1(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(label) = pr.superblock(mag, 172)? else {
        return Ok(false);
    };
    if !matches!(label.le16(2), 1 | 2) {
        return Ok(false);
    }
    pr.set_formatted_uuid(&label[44..172], format_lvm_uuid(&label[44..76]));
    Ok(true)
}

fn probe_verity(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 512)? else {
        return Ok(false);
    };
    let version = sb.le32(8);
    if version != 1 {
        return Ok(false);
    }
    pr.set_uuid(&sb.bytes(16));
    pr.set_version(version.to_string());
    Ok(true)
}

fn probe_integrity(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 29)? else {
        return Ok(false);
    };
    let version = sb[8];
    if version == 0 {
        return Ok(false);
    }
    pr.set_version(version.to_string());
    Ok(true)
}

pub(super) static LVM2: IdInfo = IdInfo::new(
    "LVM2_member",
    Usage::RAID,
    probe_lvm2,
    &[
        Magic::new(LVM2_MAGIC, 0, 0x218),
        Magic::new(LVM2_MAGIC, 0, 0x018),
        Magic::new(LVM2_MAGIC, 1, 0x018),
        Magic::new(LVM2_MAGIC, 1, 0x218),
    ],
);
pub(super) static LVM1: IdInfo = IdInfo::new(
    "LVM1_member",
    Usage::RAID,
    probe_lvm1,
    &[Magic::new(b"HM", 0, 0)],
);
pub(super) static SNAPSHOT_COW: IdInfo = IdInfo::magic_only(
    "DM_snapshot_cow",
    Usage::OTHER,
    &[Magic::new(b"SnAp", 0, 0)],
);
pub(super) static VERITY_HASH: IdInfo = IdInfo::new(
    "DM_verity_hash",
    Usage::CRYPTO,
    probe_verity,
    &[Magic::new(b"verity\0\0", 0, 0)],
);
pub(super) static INTEGRITY: IdInfo = IdInfo::new(
    "DM_integrity",
    Usage::CRYPTO,
    probe_integrity,
    &[Magic::new(b"integrt\0", 0, 0)],
);
