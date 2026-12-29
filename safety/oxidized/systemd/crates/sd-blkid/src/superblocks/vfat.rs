use super::bitlocker::is_bitlocker;
use super::prelude::*;

const FAT12_MAX: u32 = 0xff4;
const FAT16_MAX: u32 = 0xfff4;
const FAT32_MAX: u32 = 0x0fff_fff6;

const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0f;
const ATTR_MASK: u8 = 0x3f;
const ENTRY_FREE: u8 = 0xe5;
const ENTRY_SIZE: u64 = 32;
const NO_NAME: &[u8] = b"NO NAME    ";

/// The name of a directory entry that is the label. `None` in the outer option if this is the end of the directory.
fn label_of_entry(entry: &[u8]) -> Option<Option<[u8; 11]>> {
    let mut name: [u8; 11] = entry.bytes(0);
    let attributes = entry[11];
    let has_cluster = entry.le16(20) != 0 || entry.le16(26) != 0;
    if name[0] == 0 {
        return None;
    }
    let skip = name[0] == ENTRY_FREE
        || has_cluster
        || attributes & ATTR_MASK == ATTR_LONG_NAME
        || attributes & (ATTR_VOLUME_ID | ATTR_DIR) != ATTR_VOLUME_ID;
    if skip {
        return Some(None);
    }
    if name[0] == 0x05 {
        name[0] = 0xe5;
    }
    Some(Some(name))
}

fn search_label(pr: &mut Probe<'_>, offset: u64, entries: u32) -> Option<[u8; 11]> {
    if pr.tiny {
        // A floppy is slow, so this only reads what it needs.
        return (0..u64::from(entries))
            .map_while(|i| {
                let entry = pr.buffer(offset + i * ENTRY_SIZE, ENTRY_SIZE).ok()??;
                label_of_entry(&entry)
            })
            .flatten()
            .next();
    }
    let dir = pr.buffer(offset, u64::from(entries) * ENTRY_SIZE).ok()??;
    dir.as_chunks::<{ ENTRY_SIZE as usize }>()
        .0
        .iter()
        .map_while(|entry| label_of_entry(entry))
        .flatten()
        .next()
}

/// In clusters, sectors and sectors
struct Sizes {
    clusters: u32,
    fat: u32,
    sectors: u32,
}

fn valid_superblock(pr: &mut Probe<'_>, mag: &Magic, b: &[u8]) -> Option<Sizes> {
    // Just the start of a boot sector, or its end, is not much. The other magic strings say FAT.
    if mag.magic.len() <= 2
        && (b[510..512] != [0x55, 0xaa] || matches!(&b[54..62], b"JFS     " | b"HPFS    "))
    {
        return None;
    }
    let (cluster_size, reserved, fats, media) = (b[13], b.le16(14), b[16], b[21]);
    let sector_size = b.le16(11);
    if fats == 0
        || reserved == 0
        || !(media >= 0xf8 || media == 0xf0)
        || !cluster_size.is_power_of_two()
        || !sector_size.is_power_of_two()
        || !(512..=4096).contains(&sector_size)
    {
        return None;
    }
    let sectors = match b.le16(19) {
        0 => b.le32(32),
        n => n.into(),
    };
    let (fat16_length, fat32_length) = (b.le16(22), b.le32(36));
    let fat_length = match fat16_length {
        0 => fat32_length,
        n => n.into(),
    };
    let fat = fat_length.wrapping_mul(fats.into());
    let directory = (u32::from(b.le16(17)) * 32).div_ceil(sector_size.into());
    let used = u32::from(reserved)
        .wrapping_add(fat)
        .wrapping_add(directory);
    let clusters = sectors.wrapping_sub(used) / u32::from(cluster_size);
    let max = if fat16_length == 0 && fat32_length != 0 {
        FAT32_MAX
    } else if clusters > FAT12_MAX {
        FAT16_MAX
    } else {
        FAT12_MAX
    };
    if clusters > max || is_bitlocker(pr) {
        return None;
    }
    Some(Sizes {
        clusters,
        fat,
        sectors,
    })
}

/// A boot sector has the same signature as an MBR.
pub(crate) fn is_vfat(pr: &mut Probe<'_>) -> Result<bool> {
    let Some((_, mag)) = pr.find_magic(VFAT.magics)? else {
        return Ok(false);
    };
    let Some(b) = pr.superblock(mag, 512)? else {
        return Ok(false);
    };
    Ok(valid_superblock(pr, mag, &b).is_some())
}

/// Goes through the clusters of the root directory.
fn search_fat32_label(pr: &mut Probe<'_>, b: &[u8], fat_size: u32) -> Option<[u8; 11]> {
    let (sector_size, reserved) = (u64::from(b.le16(11)), u32::from(b.le16(14)));
    let sectors_per_cluster = b[13];
    let cluster_size = u64::from(sectors_per_cluster) * sector_size;
    let first_data_sector = u64::from(reserved.wrapping_add(fat_size));
    let entries = (u64::from(b.le32(36)) * sector_size / 4) as u32;
    let mut next = b.le32(44);
    for _ in 0..99 {
        if next == 0 || next >= entries {
            break;
        }
        let sector = next
            .wrapping_sub(2)
            .wrapping_mul(sectors_per_cluster.into());
        let off = (first_data_sector + u64::from(sector)) * sector_size;
        let label = search_label(pr, off, (cluster_size / ENTRY_SIZE) as u32);
        if label.is_some() {
            return label;
        }
        let entry = u64::from(reserved) * sector_size + u64::from(next) * 4;
        next = pr.buffer(entry, cluster_size).ok()??.le32(0) & 0x0fff_ffff;
    }
    None
}

fn is_valid_fsinfo(b: &[u8]) -> bool {
    matches!(&b[..4], b"RRaA" | b"RRdA" | b"\0\0\0\0")
        && matches!(&b[484..488], b"rrAa" | b"\0\0\0\0")
}

fn probe_vfat(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(b) = pr.superblock(mag, 512)? else {
        return Ok(false);
    };
    let Some(sizes) = valid_superblock(pr, mag, &b) else {
        return Ok(false);
    };
    let (sector_size, reserved) = (b.le16(11), b.le16(14));
    let (mut label, mut boot_label, mut serial) = (None, None, None);
    let mut version = None;
    if b.le16(22) != 0 {
        let root = (u64::from(reserved) + u64::from(sizes.fat)) * u64::from(sector_size);
        label = search_label(pr, root, b.le16(17).into());
        let signature = b[38];
        if signature == 0x29 {
            boot_label = Some(&b[43..54]);
        }
        if matches!(signature, 0x28 | 0x29) {
            serial = Some(&b[39..43]);
        }
        pr.set_value("SEC_TYPE", "msdos");
        if sizes.clusters < FAT12_MAX {
            version = Some("FAT12");
        } else if sizes.clusters < FAT16_MAX {
            version = Some("FAT16");
        }
    } else if b.le32(36) != 0 {
        label = search_fat32_label(pr, &b, sizes.fat);
        version = Some("FAT32");
        let signature = b[66];
        if signature == 0x29 {
            boot_label = Some(&b[71..82]);
        }
        serial = Some(&b[67..71]);
        let fsinfo_sector = b.le16(48);
        if fsinfo_sector != 0 {
            let off = u64::from(fsinfo_sector) * u64::from(sector_size);
            if !pr.buffer(off, 512)?.is_some_and(|b| is_valid_fsinfo(&b)) {
                return Ok(false);
            }
        }
    }

    if let Some(boot_label) = boot_label.filter(|l| *l != NO_NAME) {
        pr.set_id_label("LABEL_FATBOOT", boot_label);
    }
    if let Some(label) = label {
        pr.set_label(&label);
    }
    if let Some(serial) = serial {
        let text = format!("{:04X}-{:04X}", serial.le16(2), serial.le16(0));
        pr.set_formatted_uuid(serial, text);
    }
    if let Some(version) = version {
        pr.set_version(version);
    }
    let sectors_per_cluster = u32::from(b[13]);
    pr.set_fsblocksize(sectors_per_cluster * u32::from(sector_size));
    pr.set_block_size(sector_size.into());
    pr.set_fssize(u64::from(sector_size) * u64::from(sizes.sectors));
    Ok(true)
}

pub(super) static VFAT: IdInfo = IdInfo::new(
    "vfat",
    Usage::FILESYSTEM,
    probe_vfat,
    &[
        Magic::new(b"MSWIN", 0, 0x52),
        Magic::new(b"FAT32   ", 0, 0x52),
        Magic::new(b"MSDOS", 0, 0x36),
        Magic::new(b"FAT16   ", 0, 0x36),
        Magic::new(b"FAT12   ", 0, 0x36),
        Magic::new(b"FAT     ", 0, 0x36),
        Magic::new(b"\xeb", 0, 0),
        Magic::new(b"\xe9", 0, 0),
        Magic::new(b"\x55\xaa", 0, 0x1fe),
    ],
);
