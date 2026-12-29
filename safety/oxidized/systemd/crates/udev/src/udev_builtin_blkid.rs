//! `src/udev/udev-builtin-blkid.c`: probes disks for file systems and partitions.

use std::ffi::{CStr, CString, OsString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat};
use sd_basic::architecture::native_architecture;
use sd_basic::blockdev_util::{block_get_originating, block_get_whole_disk, get_block_device_fd};
use sd_basic::devnum_util::{device_path_parse_major_minor, format_devnum};
use sd_basic::efi_loader::efi_loader_get_device_part_uuid;
use sd_basic::errno::{errno_is_device_absent_or_empty, errno_is_not_supported};
use sd_basic::fs_util::readlink_malloc;
use sd_basic::gpt::{
    PartitionDesignator, gpt_partition_type_from_uuid, gpt_probe, gpt_read_entries,
};
use sd_basic::id128::Id128;
use sd_basic::initrd_util::in_initrd;
use sd_basic::os_util::ImageClass;
use sd_basic::parse_util::safe_atoi64;
use sd_basic::string_util::strverscmp_improved;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_blkid::{
    Filter, Hints, PartitionFlags, Probe, SuperblockFlags, Usage, encode_string, safe_string,
};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_error, log_device_error_errno,
};
use sd_dissect::blockdev_util::{
    block_device_is_whole_disk, blockdev_get_sector_size, blockdev_partscan_enabled,
};
use sd_dissect::extension_util::extension_overlay_block;
use sd_shared::options::{Opt, OptionParser, option, option_namespace};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_event::UdevEvent;

const SD_GPT_FLAG_NO_AUTO: u64 = 1 << 63;

fn add(event: &UdevEvent, key: &str, value: &str) {
    let _ = udev_builtin_add_property(event, key, Some(value));
}

fn print_property(event: &UdevEvent, name: &str, value: &[u8]) {
    let plain = String::from_utf8_lossy(value);
    let encoded = || encode_string(value, 256);
    match name {
        "TYPE" | "USAGE" | "VERSION" => add(event, &format!("ID_FS_{name}"), &plain),
        "UUID" | "UUID_SUB" | "LABEL" => {
            add(event, &format!("ID_FS_{name}"), &safe_string(value, 256));
            add(event, &format!("ID_FS_{name}_ENC"), &encoded());
        }
        "FSSIZE" | "FSLASTBLOCK" | "FSBLOCKSIZE" => {
            add(event, &format!("ID_FS_{}", &name[2..]), &plain)
        }
        "PTTYPE" => add(event, "ID_PART_TABLE_TYPE", &plain),
        "PTUUID" => add(event, "ID_PART_TABLE_UUID", &plain),
        "PART_ENTRY_NAME" | "PART_ENTRY_TYPE" => add(event, &format!("ID_{name}"), &encoded()),
        "SYSTEM_ID" | "PUBLISHER_ID" | "APPLICATION_ID" | "BOOT_SYSTEM_ID" | "VOLUME_ID"
        | "LOGICAL_VOLUME_ID" | "VOLUME_SET_ID" | "DATA_PREPARER_ID" => {
            add(event, &format!("ID_FS_{name}"), &encoded())
        }
        _ if name.starts_with("PART_ENTRY_") => add(event, &format!("ID_{name}"), &plain),
        _ => {}
    }
}

/// `get_block_device_harder()`: what is below encryption and the like, if a file system is on a single device.
fn get_block_device_harder(path: &str) -> Result<Option<libc::dev_t>> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let fd = nix::fcntl::open(path, flags, Mode::empty())?;
    let Some(devnum) = get_block_device_fd(fd.as_fd())? else {
        return Ok(None);
    };
    Ok(Some(block_get_originating(devnum, true).unwrap_or_else(
        |e| {
            log_debug_errno!(e, "Failed to chase block device, ignoring");
            devnum
        },
    )))
}

/// `blockdev_get_root()`: the device of the root file system, or of /usr/ if that has none.
fn blockdev_get_root() -> Result<Option<libc::dev_t>> {
    // After a volatile file system took the place of the root file system this is where the latter was.
    match readlink_malloc("/run/systemd/volatile-root") {
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to read symlink /run/systemd/volatile-root"
            ));
        }
        Ok(p) => {
            let (mode, devnum) = device_path_parse_major_minor(&p)
                .map_err(|e| log_debug_errno!(e, "Failed to parse major/minor device node"))?;
            if mode & libc::S_IFMT != libc::S_IFBLK {
                log_debug!("Volatile root device is of wrong type.");
                return Err(Errno::ENOTBLK);
            }
            return Ok(Some(devnum));
        }
    }
    for (path, what) in [("/", "root"), ("/usr", "/usr/")] {
        let devnum = get_block_device_harder(path).map_err(|e| {
            log_debug_errno!(e, "Failed to determine block device of {what} file system")
        })?;
        if devnum.is_some() {
            return Ok(devnum);
        }
    }
    match extension_overlay_block("/usr", ImageClass::Sysext) {
        Ok(Some(devnum)) => return Ok(Some(devnum)),
        Ok(None) | Err(Errno::ENOENT | Errno::ENOTTY) => {}
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to determine backing device of /usr/ extension overlay"
            ));
        }
    }
    log_debug!("Neither root nor /usr/ file system are on a (single) block device.");
    Ok(None)
}

/// Whether this is the partition type for the root file system of our architecture.
fn is_root_native(type_id: Id128) -> bool {
    let t = gpt_partition_type_from_uuid(type_id);
    t.designator == Some(PartitionDesignator::Root) && t.arch == Some(native_architecture())
}

fn is_esp_or_xbootldr(type_id: Id128) -> bool {
    matches!(
        gpt_partition_type_from_uuid(type_id).designator,
        Some(PartitionDesignator::Esp | PartitionDesignator::Xbootldr)
    )
}

/// Which disk has the root file system.
enum RootDisk {
    /// This is not it.
    Other,
    /// It is the one with this partition, from which we booted.
    WithPartition(Id128),
    /// It is this one, and the root file system is not known.
    This,
    /// It is this one, and the root file system is the device with this number.
    ThisWithRoot(libc::dev_t),
}

/// In the initrd the boot loader knows where it booted from. A loop device is the root disk if whoever set it up said
/// so. Later on the root file system is mounted.
fn find_root_disk(dev: &Device, loop_backing_fname: Option<&str>) -> Result<RootDisk> {
    if in_initrd() {
        match efi_loader_get_device_part_uuid() {
            Ok(id) => return Ok(RootDisk::WithPartition(id)),
            Err(e) if e != Errno::ENOENT && !errno_is_not_supported(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Unable to determine loader partition UUID"
                ));
            }
            Err(_) => {}
        }
        log_device_debug!(
            dev,
            "No loader partition UUID EFI variable set, not using partition data to search for default root block device."
        );
        if matches!(loop_backing_fname, Some("rootdisk" | "rootdisk.raw")) {
            return Ok(RootDisk::This);
        }
        log_device_debug!(
            dev,
            "Device is not a loopback block device with reference string 'root', not considering block device as default root block device."
        );
        return Ok(RootDisk::Other);
    }

    let root = match blockdev_get_root() {
        Ok(Some(devnum)) => devnum,
        Ok(None) => {
            log_device_debug!(
                dev,
                "Root block device not backed by a (single) whole block device, skipping gpt-auto probing."
            );
            return Ok(RootDisk::Other);
        }
        Err(e) => {
            log_device_debug_errno!(
                dev,
                e,
                "Unable to determine current root block device, skipping gpt-auto probing"
            );
            return Ok(RootDisk::Other);
        }
    };
    let disk = block_get_whole_disk(root).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to find whole block device for root block device"
        )
    })?;
    let this = dev.devnum().map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to get device major/minor of device")
    })?;
    if disk != this {
        log_device_debug!(dev, "This device is not the current root block device.");
        return Ok(RootDisk::Other);
    }
    Ok(RootDisk::ThisWithRoot(root))
}

/// Says so if this is the disk with the root file system, and which partition that is.
fn find_gpt_root(event: &UdevEvent, pr: &mut Probe, loop_backing_fname: Option<&str>) -> Result {
    let dev = &event.dev;
    let devnode = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?;

    let is_whole_disk = block_device_is_whole_disk(dev).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Unable to determine if device '{devnode}' is a whole-block device"
        )
    })?;
    if !is_whole_disk {
        log_device_debug!(
            dev,
            "Invoked on device '{devnode}' which is not a whole-disk block device, ignoring."
        );
        return Ok(());
    }
    let has_partscan = blockdev_partscan_enabled(dev).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to determine if block device '{devnode}' supports partitions"
        )
    })?;
    if !has_partscan {
        log_device_debug!(
            dev,
            "Invoked on block device '{devnode}' that lacks partition scanning, ignoring."
        );
        return Ok(());
    }

    let root_disk = find_root_disk(dev, loop_backing_fname)?;
    let failed = |e| log_device_debug_errno!(dev, e, "Failed to probe partitions");
    let log_ignored = |e: Errno, what: &str| {
        log_device_debug_errno!(dev, e, "Failed to get {what}, ignoring");
    };

    let mut root_id = None;
    let mut found_boot_partition = false;
    if matches!(root_disk, RootDisk::Other) {
        return Ok(());
    }
    let table = pr
        .partitions()
        .and_then(|table| table.ok_or(Errno::ENOMEM))
        .map_err(failed)?;
    match root_disk {
        RootDisk::Other => return Ok(()),
        RootDisk::ThisWithRoot(devnum) => {
            if let Some(p) = table.by_devnum(devnum) {
                match p.type_uuid() {
                    Err(e) => log_ignored(e, "root partition type UUID"),
                    Ok(t) if is_root_native(t) => match p.uuid() {
                        Err(e) => log_ignored(e, "partition UUID"),
                        Ok(id) => root_id = Some(id),
                    },
                    Ok(_) => {}
                }
            }
        }
        RootDisk::This | RootDisk::WithPartition(_) => {
            // The first suitable partition, or the one with the newest version according to the labels.
            let mut root_label: Option<String> = None;
            for p in &table.partitions {
                let (id, t) = match (p.uuid(), p.type_uuid()) {
                    (Err(e), _) => {
                        log_ignored(e, "partition UUID");
                        continue;
                    }
                    (_, Err(e)) => {
                        log_ignored(e, "partition type UUID");
                        continue;
                    }
                    (Ok(id), Ok(t)) => (id, t),
                };
                if is_esp_or_xbootldr(t) {
                    found_boot_partition |=
                        matches!(root_disk, RootDisk::WithPartition(boot) if boot == id);
                } else if is_root_native(t)
                    && p.flags & SD_GPT_FLAG_NO_AUTO == 0
                    // What systemd-sysupdate calls a partition that is free.
                    && p.name().as_deref() != Some("_empty")
                {
                    let label = p.name().unwrap_or_default();
                    let is_newer =
                        strverscmp_improved(&label, root_label.as_deref().unwrap_or_default())
                            .is_gt();
                    if root_id.is_none() || is_newer {
                        root_id = Some(id);
                        root_label = Some(label);
                    }
                }
            }
        }
    }

    if !matches!(root_disk, RootDisk::WithPartition(_)) || found_boot_partition {
        add(event, "ID_PART_GPT_AUTO_ROOT_DISK", "1");
        if let Some(id) = root_id {
            add(event, "ID_PART_GPT_AUTO_ROOT_UUID", &id.to_uuid_string());
        }
    }
    Ok(())
}

fn probe_superblocks(pr: &mut Probe, fd: &OwnedFd) -> Result {
    let st = fstat(fd)?;
    pr.enable_partitions(true);

    // On something as small as a floppy disk a partition table counts more than what looks like a file system.
    if st.st_mode & libc::S_IFMT != libc::S_IFCHR && pr.size() <= 1024 * 1440 && pr.is_wholedisk() {
        pr.enable_superblocks(false);
        pr.do_fullprobe()?;
        if pr.lookup_value("PTTYPE").is_some() {
            return Ok(());
        }
    }

    pr.set_partition_flags(PartitionFlags::ENTRY_DETAILS);
    pr.enable_superblocks(true);
    pr.do_safeprobe().map(drop).map_err(|e| match e {
        // C has no number for this, and takes the one that stands for all that is not known.
        Errno::EUCLEAN => Errno::EIO,
        e => e,
    })
}

/// `struct loop_info64`
#[repr(C)]
struct LoopInfo64 {
    lo_device: u64,
    lo_inode: u64,
    lo_rdevice: u64,
    lo_offset: u64,
    lo_sizelimit: u64,
    lo_number: u32,
    lo_encrypt_type: u32,
    lo_encrypt_key_size: u32,
    lo_flags: u32,
    lo_file_name: [u8; 64],
    lo_crypt_name: [u8; 64],
    lo_encrypt_key: [u8; 32],
    lo_init: [u64; 2],
}

nix::ioctl_read_bad!(loop_get_status64, 0x4c05, LoopInfo64);

/// Device and inode of the file behind a loop device, and the name that whoever set it up gave it. `None` for other
/// devices.
fn read_loopback_backing_inode(
    dev: &Device,
    fd: BorrowedFd,
) -> Result<Option<(libc::dev_t, u64, Option<CString>)>> {
    if dev.sysname_startswith(&["loop"])?.is_none() {
        return Ok(None);
    }
    // SAFETY: the structure consists of numbers, which may all be zero.
    let mut info: LoopInfo64 = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes a structure of this size.
    match unsafe { loop_get_status64(fd.as_raw_fd(), &raw mut info) } {
        Err(e) if errno_is_not_supported(e) => return Ok(None),
        r => r?,
    };
    // The kernel cuts off names that are too long without telling, so one that fills the field may be incomplete.
    let name = CStr::from_bytes_until_nul(&info.lo_file_name)
        .ok()
        .map(CStr::to_owned);
    let name = name.filter(|n| !n.is_empty() && n.count_bytes() < info.lo_file_name.len() - 1);
    Ok(Some((info.lo_device, info.lo_inode, name)))
}

/// The GUIDs of partition tables have their first three fields in little endian.
fn guid_at(entry: &[u8], at: usize) -> Id128 {
    const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    Id128::from_bytes(ORDER.map(|i| entry[at + i]))
}

/// Whether we booted from this disk, but the kernel cannot read its partition table: a CD-ROM has larger sectors than
/// the partition table on it may be made for, and some drives do not support partitions at all. Then a loop device
/// does. Also returns the sector size of the partition table, if there is one.
fn gpt_boot_disk_needs_loop(dev: &Device, fd: BorrowedFd) -> Result<(bool, Option<u32>)> {
    let Some((gpt_ssz, header)) =
        gpt_probe(fd).map_err(|e| log_device_debug_errno!(dev, e, "Failed to probe GPT"))?
    else {
        return Ok((false, None));
    };
    let entries = gpt_read_entries(fd, gpt_ssz, &header)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to probe GPT"))?;

    let device_ssz = blockdev_get_sector_size(fd)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device sector size"))?;
    if gpt_ssz != device_ssz {
        log_device_debug!(
            dev,
            "GPT sector size {gpt_ssz} does not match device sector size {device_ssz}."
        );
    } else {
        let has_partscan = blockdev_partscan_enabled(dev).map_err(|e| {
            log_device_debug_errno!(dev, e, "Failed to check if partition scanning is enabled")
        });
        match has_partscan {
            // The size is known nevertheless.
            Err(_) | Ok(true) => return Ok((false, has_partscan.is_ok().then_some(gpt_ssz))),
            Ok(false) => log_device_debug!(dev, "Device does not support partition scanning."),
        }
    }

    let loader_part_uuid = match efi_loader_get_device_part_uuid() {
        Err(e) if e == Errno::ENOENT || errno_is_not_supported(e) => {
            return Ok((false, Some(gpt_ssz)));
        }
        r => {
            r.map_err(|e| log_device_debug_errno!(dev, e, "Failed to get loader partition UUID"))?
        }
    };
    let is_boot_disk = entries
        .chunks_exact(header.size_of_partition_entry as usize)
        .any(|entry| {
            is_esp_or_xbootldr(guid_at(entry, 0)) && guid_at(entry, 16) == loader_part_uuid
        });
    if is_boot_disk {
        log_device_debug!(
            dev,
            "Found boot partition (ESP/XBOOTLDR) on disk where kernel cannot scan partitions."
        );
    }
    Ok((is_boot_disk, Some(gpt_ssz)))
}

const OPTIONS: &[Opt] = &[
    option_namespace("udev-builtin-blkid"),
    option("H", "hint", "HINT", ""),
    option("o", "offset", "OFFSET", ""),
    option("R", "noraid", "", ""),
];

fn builtin_blkid(event: &mut UdevEvent, argv: &[String]) -> Result {
    let dev = event.dev.clone();
    let mut hints = Hints::default();
    let (mut offset, mut noraid) = (0, false);
    let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
    let mut opts = OptionParser::new(OPTIONS, argv).namespace("udev-builtin-blkid");
    while let Some(c) = opts.option_parse()? {
        match c {
            "hint" => hints.add(opts.arg()).map_err(|e| {
                log_device_error_errno!(&dev, e, "Failed to use '{}' probing hint", opts.arg())
            })?,
            "offset" => {
                offset = safe_atoi64(opts.arg()).map_err(|e| {
                    log_device_error_errno!(
                        &dev,
                        e,
                        "Failed to parse '{}' as an integer",
                        opts.arg()
                    )
                })?;
                if offset < 0 {
                    log_device_error!(&dev, "Invalid offset {offset}.");
                    return Err(Errno::EINVAL);
                }
            }
            _ => noraid = true,
        }
    }

    let devnode = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to get device name"))?;
    let fd =
        match dev.open(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY) {
            Err(e) => {
                let ignore = errno_is_device_absent_or_empty(e);
                let suffix = if ignore { ", ignoring" } else { "" };
                log_device_debug_errno!(&dev, e, "Failed to open block device {devnode}{suffix}");
                return if ignore { Ok(()) } else { Err(e) };
            }
            Ok(fd) => fd,
        };

    // The loop device that a rule sets up then has the partitions. What the device is as a whole is still ours to say,
    // and no partitions show up in that, as libblkid goes by the sector size of the device.
    if offset == 0
        && let Ok((needs_loop, sector_size)) = gpt_boot_disk_needs_loop(&dev, fd.as_fd())
    {
        if let Some(size) = sector_size {
            add(event, "ID_PART_GPT_SECTOR_SIZE", &size.to_string());
        }
        if needs_loop {
            add(event, "ID_PART_GPT_AUTO_ROOT_DISK_NEEDS_LOOP", "1");
        }
    }

    let mut pr = Probe::with_hints(fd.as_fd(), offset.cast_unsigned(), 0, hints)
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to set device to blkid prober"))?;
    pr.set_superblock_flags(
        SuperblockFlags::LABEL
            | SuperblockFlags::UUID
            | SuperblockFlags::TYPE
            | SuperblockFlags::SECTYPE
            | SuperblockFlags::FSINFO
            | SuperblockFlags::USAGE
            | SuperblockFlags::VERSION,
    );
    if noraid {
        pr.filter_superblocks_usage(Filter::NotIn, Usage::RAID);
    }

    log_device_debug!(
        &dev,
        "Probe {devnode} with {}raid and offset={offset}",
        if noraid { "no" } else { "" }
    );
    probe_superblocks(&mut pr, &fd)
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to probe superblocks"))?;

    // A partition has this from its parent.
    let root_partition = dev.property_value("ID_PART_GPT_AUTO_ROOT_UUID").ok();

    let mut is_gpt = false;
    for (name, data) in pr.values() {
        let data = data.split(|b| *b == 0).next().unwrap_or_default();
        print_property(event, name, data);
        is_gpt |= name == "PTTYPE" && data == b"gpt";
        if name == "PART_ENTRY_UUID"
            && root_partition
                .as_ref()
                .is_some_and(|r| r.as_bytes() == data)
        {
            add(event, "ID_PART_GPT_AUTO_ROOT", "1");
        }
    }

    let mut backing_fname = None;
    match read_loopback_backing_inode(&dev, fd.as_fd()) {
        Err(e) => {
            log_device_debug_errno!(&dev, e, "Failed to read loopback backing inode, ignoring");
        }
        Ok(None) => {}
        Ok(Some((devnum, inode, name))) => {
            add(event, "ID_LOOP_BACKING_DEVICE", &format_devnum(devnum));
            add(event, "ID_LOOP_BACKING_INODE", &inode.to_string());
            if let Some(name) = name {
                let text = name.to_string_lossy().into_owned();
                add(event, "ID_LOOP_BACKING_FILENAME", &text);
                // Each character may become four.
                add(
                    event,
                    "ID_LOOP_BACKING_FILENAME_ENC",
                    &encode_string(name.as_bytes(), 64 * 4 + 1),
                );
                backing_fname = Some(text);
            }
        }
    }

    if is_gpt {
        let _ = find_gpt_root(event, &mut pr, backing_fname.as_deref());
    }
    Ok(())
}

pub const UDEV_BUILTIN_BLKID: UdevBuiltin = UdevBuiltin {
    name: "blkid",
    cmd: builtin_blkid,
    help: "Filesystem and partition probing",
    init: None,
    exit: None,
    should_reload: None,
    run_once: true,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_have_the_size_of_the_kernel() {
        assert_eq!(size_of::<LoopInfo64>(), 232);
    }

    #[test]
    fn guids_are_in_mixed_endian() {
        // The ESP, c12a7328-f81f-11d2-ba4b-00a0c93ec93b.
        let disk = [
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ];
        assert_eq!(
            guid_at(&disk, 0).to_uuid_string(),
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
        );
        assert!(is_esp_or_xbootldr(guid_at(&disk, 0)));
    }
}
