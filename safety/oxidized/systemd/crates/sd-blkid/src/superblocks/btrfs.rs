use sd_basic::sha256::sha256_direct;

use super::prelude::*;
use crate::checksum::{crc32c, xxh64};
use crate::device::{self, Zone};

const SB_SIZE: u64 = 4096;

/// On a zoned device the superblock is written one after the other into two zones, whose write pointers tell where the last one
/// is. `None` if they make no sense.
fn superblock_in_zones(pr: &mut Probe<'_>, zones: &[Zone; 2]) -> Option<u64> {
    if let Some(zone) = zones.iter().find(|z| z.conventional) {
        return Some(zone.start << 9);
    }
    let [first, second] = zones;
    let end = |zone: &Zone| (zone.start + zone.len) << 9;
    let pointer = if first.empty && second.empty {
        return Some(first.start << 9);
    } else if first.full && second.full {
        let mut generation = |zone| {
            let sb = pr.buffer(end(zone).checked_sub(SB_SIZE)?, SB_SIZE).ok()??;
            Some(sb.le64(72))
        };
        if generation(first)? > generation(second)? {
            second.start
        } else {
            first.start
        }
    } else if !first.full && (second.empty || second.full) {
        first.write_pointer
    } else if first.full {
        second.write_pointer
    } else {
        return None;
    };
    // The next one would go to the start of the first zone, so the last one is at the end of the second.
    if pointer == first.start {
        end(second).checked_sub(SB_SIZE)
    } else {
        (pointer << 9).checked_sub(SB_SIZE)
    }
}

fn verify_checksum(pr: &mut Probe<'_>, sb: &[u8]) -> bool {
    let data = &sb[32..];
    match sb.le16(196) {
        0 => pr.verify_checksum(!crc32c(!0, data), sb.le32(0)),
        1 => pr.verify_checksum(xxh64(data), sb.le64(0)),
        2 => pr.verify_checksum(sha256_direct(data), sb.bytes(0)),
        // Newer than libblkid
        _ => true,
    }
}

fn probe_btrfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let sb = if pr.zone_size == 0 {
        pr.superblock(mag, SB_SIZE)?
    } else {
        let zones = device::zones(pr.fd(), 0)?;
        let Some(offset) = superblock_in_zones(pr, &zones) else {
            return Ok(false);
        };
        pr.buffer(offset, SB_SIZE)?
    };
    let Some(sb) = sb else {
        return Ok(false);
    };
    let sector_size = sb.le32(144);
    if !verify_checksum(pr, &sb) || sector_size == 0 {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[299..555]);
    pr.set_uuid(&sb.bytes(32));
    pr.set_uuid_as("UUID_SUB", &sb.bytes(267));
    pr.set_fsblocksize(sector_size);
    pr.set_block_size(sector_size);
    let size = sb.le64(112);
    pr.set_fslastblock(size >> sector_size.ilog2());
    pr.set_fssize(size);
    Ok(true)
}

const MAGIC: &[u8] = b"_BHRfS_M";

const fn in_zone(zone: u64) -> Magic {
    let mut mag = Magic::new(MAGIC, 0, 0x40);
    mag.zone = Some(zone);
    mag
}

pub(super) static BTRFS: IdInfo = IdInfo::new(
    "btrfs",
    Usage::FILESYSTEM,
    probe_btrfs,
    &[Magic::new(MAGIC, 64, 0x40), in_zone(0), in_zone(1)],
)
.min_size(1024 * 1024);
