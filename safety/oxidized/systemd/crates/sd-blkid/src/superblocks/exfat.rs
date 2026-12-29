use super::prelude::*;

const FIRST_DATA_CLUSTER: u32 = 2;
const LAST_DATA_CLUSTER: u32 = 0x0fff_fff6;
const ENTRY_SIZE: u64 = 32;
const ENTRY_END: u8 = 0;
const ENTRY_LABEL: u8 = 0x83;
const MAX_DIR_SIZE: u64 = 256 * 1024 * 1024;

fn cluster_offset(sb: &[u8], cluster: u32) -> u64 {
    let (sector_shift, cluster_shift) = (sb[108], sb[109]);
    let in_heap = u64::from(cluster.wrapping_sub(FIRST_DATA_CLUSTER)) << cluster_shift;
    (u64::from(sb.le32(88)) + in_heap) << sector_shift
}

/// The entry with the label in the root directory, whose clusters are linked in the FAT.
fn find_label(pr: &mut Probe<'_>, sb: &[u8]) -> Result<Option<Vec<u8>>> {
    let (sector_shift, cluster_shift) = (sb[108], sb[109]);
    let cluster_size = 1u64 << (sector_shift + cluster_shift);
    let fat = u64::from(sb.le32(80)) << sector_shift;
    let mut cluster = sb.le32(96);
    let mut offset = cluster_offset(sb, cluster);
    for _ in 0..MAX_DIR_SIZE / ENTRY_SIZE {
        let Some(entry) = pr.buffer(offset, ENTRY_SIZE)? else {
            return Ok(None);
        };
        let (kind, chars) = (entry[0], usize::from(entry[1]));
        match kind {
            ENTRY_END => return Ok(None),
            ENTRY_LABEL => return Ok(Some(entry[2..2 + (chars * 2).min(22)].to_vec())),
            _ => {}
        }
        offset += ENTRY_SIZE;
        if offset.is_multiple_of(cluster_size) {
            let Some(next) = pr.buffer(fat + u64::from(cluster) * 4, 4)? else {
                return Ok(None);
            };
            cluster = next.le32(0);
            if !(FIRST_DATA_CLUSTER..=LAST_DATA_CLUSTER).contains(&cluster) {
                return Ok(None);
            }
            offset = cluster_offset(sb, cluster);
        }
    }
    Ok(None)
}

/// The checksum of the first eleven sectors fills the twelfth.
fn verify_checksum(pr: &mut Probe<'_>, sector_size: usize) -> bool {
    let Ok(Some(data)) = pr.buffer(0, sector_size as u64 * 12) else {
        return false;
    };
    let (sectors, checksums) = data.split_at(sector_size * 11);
    // Without the flags and the percentage in use, which change all the time.
    let sum = sectors
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 106 | 107 | 112))
        .fold(0u32, |sum, (_, b)| {
            sum.rotate_right(1).wrapping_add((*b).into())
        });
    let checksums = checksums.as_chunks::<4>().0;
    checksums
        .iter()
        .all(|c| pr.verify_checksum(sum, u32::from_le_bytes(*c)))
}

fn is_valid(pr: &mut Probe<'_>, sb: &[u8]) -> bool {
    let (fat_offset, fat_length, heap_offset) = (sb.le32(80), sb.le32(84), sb.le32(88));
    let (cluster_count, root_cluster) = (sb.le32(92), sb.le32(96));
    let (sector_shift, cluster_shift, fats) = (sb[108], sb[109], sb[110]);
    let fats_length = fat_length.wrapping_mul(fats.into());
    sb[510..512] == [0x55, 0xaa]
        && sb.starts_with(b"\xeb\x76\x90EXFAT   ")
        && sb[11..64].iter().all(|b| *b == 0)
        && (1..=2).contains(&fats)
        && (9..=12).contains(&sector_shift)
        && cluster_shift <= 25 - sector_shift
        && (24..=heap_offset.wrapping_sub(fats_length)).contains(&fat_offset)
        && (fat_offset.wrapping_add(fats_length)..=1 << 31).contains(&heap_offset)
        && (2..=cluster_count.wrapping_add(1)).contains(&root_cluster)
        && verify_checksum(pr, 1 << sector_shift)
}

/// A boot sector has the same signature as an MBR.
pub(crate) fn is_exfat(pr: &mut Probe<'_>) -> Result<bool> {
    let Some((_, mag)) = pr.find_magic(super::vfat::VFAT.magics)? else {
        return Ok(false);
    };
    let Ok(Some(sb)) = pr.superblock(mag, 512) else {
        return Ok(false);
    };
    Ok(is_valid(pr, &sb))
}

fn probe_exfat(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 512)? else {
        return Ok(false);
    };
    if !is_valid(pr, &sb) {
        return Ok(false);
    }
    if let Some(label) = find_label(pr, &sb)? {
        pr.set_utf8_label(&label, Encoding::Utf16Le);
    }
    let serial = &sb[100..104];
    let text = format!("{:04X}-{:04X}", serial.le16(2), serial.le16(0));
    pr.set_formatted_uuid(serial, text);
    let [minor, major] = [sb[104], sb[105]];
    pr.set_version(format!("{major}.{minor}"));
    let sector_size = 1 << sb[108];
    pr.set_fsblocksize(sector_size);
    pr.set_block_size(sector_size);
    pr.set_fssize(u64::from(sector_size).wrapping_mul(sb.le64(72)));
    Ok(true)
}

pub(super) static EXFAT: IdInfo = IdInfo::new(
    "exfat",
    Usage::FILESYSTEM,
    probe_exfat,
    &[Magic::new(b"EXFAT   ", 0, 3)],
);
