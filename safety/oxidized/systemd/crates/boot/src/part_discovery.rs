//! `src/boot/part-discovery.c`: finds partitions by their type, and the UUID of the one that we were started from.

use alloc::vec::Vec;

use crate::device_path_util::{DevicePath, DevicePathBuf, Node, device_path_replace_node, node};
use crate::efi::*;
use crate::efi_string::CString16;
use crate::firmware::{Protocol, handle_device_path, handle_protocol, locate_device_path};
use crate::proto::block_io::{EFI_BLOCK_IO_MEDIA, EFI_BLOCK_IO_PROTOCOL};
use crate::proto::device_path::*;
use crate::proto::disk_io::EFI_DISK_IO_PROTOCOL;
use crate::proto::file_io::File;
use crate::runtime::BS;
use crate::util::open_volume;

pub const XBOOTLDR_GUID: EFI_GUID = EFI_GUID::new(
    0xbc13c2ff,
    0x59e6,
    0x4262,
    [0xa3, 0x52, 0xb2, 0x75, 0xfd, 0x6f, 0x71, 0x72],
);
pub const ESP_GUID: EFI_GUID = EFI_GUID::new(
    0xc12a7328,
    0xf81f,
    0x11d2,
    [0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b],
);

const GPT_HEADER_SIZE: usize = 512;
const PARTITION_ENTRY_SIZE: usize = 128;

/// Where partitions are read from.
struct Disk {
    io: crate::firmware::Interface<EFI_DISK_IO_PROTOCOL>,
    media: EFI_BLOCK_IO_MEDIA,
}

/// What is needed of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Partition {
    /// Counted from 1
    number: u32,
    type_guid: EFI_GUID,
    unique_guid: EFI_GUID,
    starting_lba: EFI_LBA,
    ending_lba: EFI_LBA,
}

/// What is needed of the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gpt {
    entry_lba: EFI_LBA,
    n_entries: usize,
    entry_size: usize,
    entries_crc32: u32,
}

fn field<const N: usize>(data: &[u8], at: usize) -> [u8; N] {
    data.get(at..)
        .and_then(|d| d.first_chunk())
        .copied()
        .unwrap_or([0; N])
}

fn crc32(data: &[u8]) -> Result<u32> {
    let mut crc = 0;
    // SAFETY: there is a place for the result, and the firmware only reads the data.
    unsafe { (BS().CalculateCrc32)(data.as_ptr().cast(), data.len(), &raw mut crc) }.ok()?;
    Ok(crc)
}

fn verify_gpt(h: &[u8; GPT_HEADER_SIZE], lba_expected: EFI_LBA) -> Option<Gpt> {
    let u32_at = |at| u32::from_le_bytes(field(h, at));
    let u64_at = |at| u64::from_le_bytes(field(h, at));

    let header_size = u32_at(12) as usize;
    if !h.starts_with(b"EFI PART")
        || !(92..=GPT_HEADER_SIZE).contains(&header_size)
        || u32_at(8) != 0x00010000
    {
        return None;
    }
    // The checksum is that of the header with a zero in this place.
    let mut copy = *h;
    copy[16..20].fill(0);
    if crc32(&copy[..header_size]) != Ok(u32_at(16)) || u64_at(24) != lba_expected {
        return None;
    }
    let gpt = Gpt {
        entry_lba: u64_at(72),
        n_entries: u32_at(80) as usize,
        entry_size: u32_at(84) as usize,
        entries_crc32: u32_at(88),
    };
    (gpt.entry_size >= PARTITION_ENTRY_SIZE
        && gpt.entry_size.is_multiple_of(PARTITION_ENTRY_SIZE)
        && (1..=1024).contains(&gpt.n_entries))
    .then_some(gpt)
}

/// The entries of the GPT with its header at `lba`. `backup_lba` is where the other header is, also if this one is bad.
fn read_gpt_entries(
    disk: &Disk,
    block_size: u32,
    lba: EFI_LBA,
    backup_lba: &mut EFI_LBA,
) -> Result<Vec<Partition>> {
    let offset_of = |lba: EFI_LBA| lba.checked_mul(block_size.into());
    let read = |offset, buffer: &mut [u8]| disk.io.read_disk(disk.media.MediaId, offset, buffer);

    let offset = offset_of(lba).ok_or_else(|| {
        log_debug_status!(
            EFI_INVALID_PARAMETER,
            "LBA {lba} * block size {block_size} overflow"
        )
    })?;
    let mut header = [0; GPT_HEADER_SIZE];
    read(offset, &mut header)
        .map_err(|err| log_debug_status!(err, "Failed to read GPT header at LBA {lba}"))?;
    *backup_lba = u64::from_le_bytes(field(&header, 32));
    let gpt = verify_gpt(&header, lba)
        .ok_or_else(|| log_debug_status!(EFI_NOT_FOUND, "GPT header at LBA {lba} is not valid"))?;

    let entry_lba = gpt.entry_lba;
    let mut entries = Vec::new();
    // Up to 4 TiB, if somebody wants to annoy us.
    gpt.entry_size
        .checked_mul(gpt.n_entries)
        .and_then(|size| entries.try_reserve_exact(size).ok().map(|()| size))
        .map(|size| entries.resize(size, 0))
        .ok_or_else(|| {
            log_debug_status!(EFI_OUT_OF_RESOURCES, "GPT partition entries size overflow")
        })?;
    let offset = offset_of(entry_lba).ok_or_else(|| {
        log_debug_status!(
            EFI_INVALID_PARAMETER,
            "Partition entry LBA {entry_lba} * block size {block_size} overflow"
        )
    })?;
    read(offset, &mut entries).map_err(|err| {
        log_debug_status!(
            err,
            "Failed to read GPT partition entries at LBA {entry_lba}"
        )
    })?;

    let crc = crc32(&entries).map_err(|err| {
        log_debug_status!(err, "Failed to calculate CRC32 of GPT partition entries")
    })?;
    if crc != gpt.entries_crc32 {
        return Err(log_debug_status!(
            EFI_CRC_ERROR,
            "GPT partition entries CRC32 mismatch (got {crc:#010x}, expected {:#010x})",
            gpt.entries_crc32
        ));
    }
    let partitions = entries.chunks_exact(gpt.entry_size).zip(1..);
    Ok(partitions
        .map(|(e, number)| Partition {
            number,
            type_guid: EFI_GUID::from_bytes(&field(e, 0)),
            unique_guid: EFI_GUID::from_bytes(&field(e, 16)),
            starting_lba: u64::from_le_bytes(field(e, 32)),
            ending_lba: u64::from_le_bytes(field(e, 40)),
        })
        .collect())
}

/// `HARDDRIVE_DEVICE_PATH`
fn harddrive_node(partition: &Partition) -> Result<Vec<u8>> {
    let size = (partition.ending_lba - partition.starting_lba).wrapping_add(1);
    let mut data = Vec::new();
    data.extend(partition.number.to_le_bytes());
    data.extend(partition.starting_lba.to_le_bytes());
    data.extend(size.to_le_bytes());
    data.extend(partition.unique_guid.to_bytes());
    data.extend([MBR_TYPE_EFI_PARTITION_TABLE_HEADER, SIGNATURE_TYPE_GUID]);
    node(MEDIA_DEVICE_PATH, MEDIA_HARDDRIVE_DP, &data)
}

/// The disk that `path` is on without the node at `offset`, which is a partition.
fn find_disk(path: &DevicePath, offset: usize) -> Result<EFI_HANDLE> {
    let disk_path = device_path_replace_node(path, Some(offset), None);
    let guid = &<EFI_BLOCK_IO_PROTOCOL as Protocol>::GUID;
    let (disk, _) = locate_device_path(guid, &disk_path)?;
    // A firmware in a hurry may not have looked at the other partitions yet.
    // SAFETY: the firmware checks the handle.
    unsafe { (BS().ConnectController)(disk, core::ptr::null(), core::ptr::null(), true.into()) };
    Ok(disk)
}

/// The path of the first partition of this type on the disk that `device` is on.
fn find_device(kind: &EFI_GUID, device: EFI_HANDLE) -> Result<DevicePathBuf> {
    let partition_path = handle_device_path(device)
        .map_err(|err| log_debug_status!(err, "Failed to get device path"))?;
    let Some(part_node) = partition_path
        .nodes()
        .filter(|n| n.is(MEDIA_DEVICE_PATH, MEDIA_HARDDRIVE_DP))
        .last()
    else {
        log_debug!("No hard drive device path node found.");
        return Err(EFI_NOT_FOUND);
    };
    let disk_handle = find_disk(&partition_path, part_node.offset)
        .map_err(|err| log_debug_status!(err, "Failed to locate disk device"))?;

    let media = handle_protocol::<EFI_BLOCK_IO_PROTOCOL>(disk_handle)
        .map_err(|err| log_debug_status!(err, "Failed to get block I/O protocol"))?
        .media();
    // Only what can have a partition table.
    if media.LogicalPartition.get()
        || !media.MediaPresent.get()
        || media.LastBlock <= 1
        || !(512..=4096).contains(&media.BlockSize)
    {
        return Err(EFI_NOT_FOUND);
    }
    let io = handle_protocol::<EFI_DISK_IO_PROTOCOL>(disk_handle)
        .map_err(|err| log_debug_status!(err, "Failed to get disk I/O protocol"))?;
    let disk = Disk { io, media };

    // The first header, the other one that it mentions, and at last the end of the disk, where that should be.
    let mut backup_lba = 0;
    for nr in 0..3 {
        let lba = match nr {
            0 => 1,
            1 if backup_lba != 0 => backup_lba,
            2 if backup_lba != media.LastBlock => media.LastBlock,
            _ => continue,
        };
        let mut backup = 0;
        let r = read_gpt_entries(&disk, media.BlockSize, lba, &mut backup);
        if nr == 0 {
            backup_lba = backup;
        }
        let partitions = match r {
            Ok(partitions) => partitions,
            // Upstream does not tell a bad header from a good one without such a partition, and ends here for both.
            Err(EFI_NOT_FOUND) => break,
            Err(_) => continue,
        };
        let found = partitions
            .iter()
            .find(|p| p.type_guid == *kind && p.ending_lba >= p.starting_lba);
        return match found {
            Some(p) => Ok(device_path_replace_node(
                &partition_path,
                Some(part_node.offset),
                Some(&harddrive_node(p)?),
            )),
            None => Err(EFI_NOT_FOUND),
        };
    }
    Err(EFI_NOT_FOUND)
}

/// Opens the first partition of this type on the disk that `device` is on.
pub fn partition_open(kind: &EFI_GUID, device: EFI_HANDLE) -> Result<(EFI_HANDLE, File)> {
    let partition_path = find_device(kind, device)?;
    let guid = &<EFI_BLOCK_IO_PROTOCOL as Protocol>::GUID;
    let (new_device, _) = locate_device_path(guid, &partition_path)?;
    let root_dir = open_volume(new_device)?;
    Ok((new_device, root_dir))
}

/// The UUID of an ESP that was started like a CD. The path has no UUID then, but the disk may have a GPT in addition. Any disk can be
/// started like this, for example an ISO image on a USB stick (UEFI specification, 10.3.5.2 and 13.3.2).
fn disk_get_part_uuid_eltorito(dp: &DevicePath) -> Option<CString16> {
    let is_cdrom = |n: &Node<'_>| n.is(MEDIA_DEVICE_PATH, MEDIA_CDROM_DP) && n.data().len() >= 20;
    let Some(cdrom) = dp.nodes().filter(is_cdrom).last() else {
        log_debug!("No El Torito device path node found.");
        return None;
    };
    // In blocks of the medium
    let partition_start = u64::from_le_bytes(cdrom.field(4)?);

    let disk_handle = find_disk(dp, cdrom.offset)
        .map_err(|err| log_debug_status!(err, "Failed to locate disk device for El Torito boot"))
        .ok()?;
    let media = handle_protocol::<EFI_BLOCK_IO_PROTOCOL>(disk_handle)
        .map_err(|err| {
            log_debug_status!(err, "Failed to get block I/O protocol for El Torito disk")
        })
        .ok()?
        .media();
    let yes_no = |b: BOOLEAN| if b.get() { "yes" } else { "no" };
    if media.LogicalPartition.get() || !media.MediaPresent.get() || media.LastBlock <= 1 {
        log_debug!(
            "El Torito disk has unsuitable media (partition={}, present={}, lastblock={}).",
            yes_no(media.LogicalPartition),
            yes_no(media.MediaPresent),
            media.LastBlock
        );
        return None;
    }
    let block_size = media.BlockSize;
    if !(512..=4096).contains(&block_size) || !block_size.is_power_of_two() {
        log_debug!("Unexpected El Torito block size {block_size}, skipping.");
        return None;
    }
    let io = handle_protocol::<EFI_DISK_IO_PROTOCOL>(disk_handle)
        .map_err(|err| log_debug_status!(err, "Failed to get disk I/O protocol for El Torito disk"))
        .ok()?;
    let disk = Disk { io, media };

    // The GPT can have been made for another size of sectors than that of the medium.
    let Some((sector_size, partitions)) = [512, 1024, 2048, 4096]
        .into_iter()
        .find_map(|ss| Some((ss, read_gpt_any(&disk, ss)?)))
    else {
        log_debug!("No valid GPT found on El Torito disk at any sector size.");
        return None;
    };
    log_debug!(
        "Found GPT on El Torito disk with sector size {sector_size}, {} partition entries.",
        partitions.len()
    );

    let Some(cdrom_start) = partition_start.checked_mul(block_size.into()) else {
        log_debug!("El Torito start offset overflow.");
        return None;
    };
    let esp = partitions.iter().find(|p| {
        p.type_guid == ESP_GUID
            && p.starting_lba.checked_mul(sector_size.into()) == Some(cdrom_start)
    });
    if let Some(esp) = esp {
        return Some(xasprintf!("{}", esp.unique_guid));
    }
    log_debug!(
        "No ESP partition matches El Torito start offset {partition_start} (block size {block_size})."
    );
    None
}

/// The entries of the first header, or else of the other one that it mentions.
fn read_gpt_any(disk: &Disk, sector_size: u32) -> Option<Vec<Partition>> {
    let mut backup_lba = 0;
    let r = read_gpt_entries(disk, sector_size, 1, &mut backup_lba).inspect_err(|err| {
        if *err != EFI_NOT_FOUND {
            log_debug_status!(
                *err,
                "Failed to read primary GPT header at sector size {sector_size}, ignoring"
            );
        }
    });
    if r.is_ok() || backup_lba == 0 {
        return r.ok();
    }
    read_gpt_entries(disk, sector_size, backup_lba, &mut 0)
        .inspect_err(|err| {
            if *err != EFI_NOT_FOUND {
                log_debug_status!(
                    *err,
                    "Failed to read backup GPT header at sector size {sector_size}, ignoring"
                );
            }
        })
        .ok()
}

/// The UUID of the partition that is `handle`.
pub fn disk_get_part_uuid(handle: EFI_HANDLE) -> Option<CString16> {
    if handle.is_null() {
        return None;
    }
    let dp = handle_device_path(handle).ok()?;
    let gpt_node = dp
        .nodes()
        .filter(|n| n.is(MEDIA_DEVICE_PATH, MEDIA_HARDDRIVE_DP))
        // The number of the partition, its start and size, the signature, the types of the table and of the signature
        .find(|n| {
            n.field::<2>(36)
                .is_some_and(|t| t[1] == SIGNATURE_TYPE_GUID)
        });
    match gpt_node.and_then(|n| n.field(20)) {
        Some(guid) => Some(xasprintf!("{}", EFI_GUID::from_bytes(&guid))),
        None => disk_get_part_uuid_eltorito(&dp),
    }
}
