use super::prelude::*;

const STATE_VALID: u16 = 1;
const STATE_ERROR: u16 = 2;
/// Bits in a block of the maps. That is always as if blocks had 1024 bytes.
const BITS_PER_BLOCK: u64 = 1024 * 8;

fn version_of(magic: u16) -> Option<u8> {
    match magic {
        0x137f | 0x138f => Some(1),
        0x2468 | 0x2478 => Some(2),
        _ => None,
    }
}

fn probe_minix(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(sb) = pr.buffer(1024, 32)? else {
        return Ok(false);
    };
    let (little, big) = (version_of(sb.le16(16)), version_of(sb.be16(16)));
    let is_v3 = sb.le16(24) == 0x4d5a;
    let (version, is_big) = match (little, big) {
        (Some(version), _) => (version, false),
        // libblkid does not swap the magic of version 3.
        _ if is_v3 => (3, false),
        (None, Some(version)) => (version, true),
        _ => return Ok(false),
    };
    let u16_at = |at| if is_big { sb.be16(at) } else { sb.le16(at) };
    let u32_at = |at| if is_big { sb.be32(at) } else { sb.le32(at) };

    let (inodes, zones, maps_at, block_size) = match version {
        3 => (u32_at(0), u32_at(20), 6, u16_at(28)),
        _ => {
            let state = u16_at(18);
            if state & !(STATE_VALID | STATE_ERROR) != 0 {
                return Ok(false);
            }
            let zones = if version == 2 {
                u32_at(20)
            } else {
                u16_at(2).into()
            };
            (u32::from(u16_at(0)), zones, 4, 1024)
        }
    };
    let (inodes, zones) = (u64::from(inodes), u64::from(zones));
    let inode_map_blocks = u64::from(u16_at(maps_at));
    let zone_map_blocks = u64::from(u16_at(maps_at + 2));
    let first_zone = u64::from(u16_at(maps_at + 4));
    let zone_size_log = u16_at(maps_at + 6);
    if zone_size_log != 0
        || inodes == 0
        || inodes == u64::from(u32::MAX)
        || inode_map_blocks * BITS_PER_BLOCK < inodes + 1
        || first_zone > zones
        || zone_map_blocks * BITS_PER_BLOCK < zones - first_zone + 1
    {
        return Ok(false);
    }
    // These have their magic elsewhere in the same block, and anything where Minix has its own.
    let is_ext = sb.starts_with(b"\xe2\xe1\xf5\xe0")
        || pr.buffer(1024 + 56, 2)?.is_none_or(|b| *b == *b"\x53\xef");
    if is_ext {
        return Ok(false);
    }
    pr.set_version(version.to_string());
    pr.set_fsblocksize(block_size.into());
    pr.set_block_size(block_size.into());
    pr.set_fsendianness(if is_big {
        &Endianness::Big
    } else {
        &Endianness::Little
    });
    Ok(true)
}

pub(super) static MINIX: IdInfo = IdInfo::new(
    "minix",
    Usage::FILESYSTEM,
    probe_minix,
    &[
        Magic::new(b"\x7f\x13", 1, 0x10),
        Magic::new(b"\x8f\x13", 1, 0x10),
        Magic::new(b"\x13\x7f", 1, 0x10),
        Magic::new(b"\x13\x8f", 1, 0x10),
        Magic::new(b"\x68\x24", 1, 0x10),
        Magic::new(b"\x78\x24", 1, 0x10),
        Magic::new(b"\x24\x68", 1, 0x10),
        Magic::new(b"\x24\x78", 1, 0x10),
        Magic::new(b"\x5a\x4d", 1, 0x18),
        Magic::new(b"\x4d\x5a", 1, 0x18),
    ],
);
