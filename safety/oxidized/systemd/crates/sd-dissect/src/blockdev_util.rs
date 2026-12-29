//! The part of `src/shared/blockdev-util.c` that image dissection needs.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{FallocateFlags, OFlag, fallocate, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::blockdev_util::{block_get_originating, block_get_whole_disk, get_block_device_fd};
use sd_basic::devnum_util::device_path_parse_major_minor;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::os_util::ImageClass;
use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::{path_join, path_split_prefix_filename};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full, log_full_errno};
use sd_device::{Device, DeviceEnumerator, device_open_from_devnum};

use crate::extension_util::extension_overlay_block;

const BLKPG: libc::Ioctl = 0x1269;
const BLKSSZGET: libc::Ioctl = 0x1268;
const BLKGETSIZE64: libc::Ioctl = 0x8008_1272;
const BLKPG_ADD_PARTITION: i32 = 1;
const BLKPG_DEL_PARTITION: i32 = 2;
const BLKPG_RESIZE_PARTITION: i32 = 3;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BlockDeviceLookupFlags: u32 {
        /// Rather the disk than its partition.
        const WHOLE_DISK = 1 << 0;
        /// The device that a file system is on, if it is a file or directory rather than a device.
        const BACKING = 1 << 1;
        /// The disk below a stacked device like LUKS, if there is one.
        const ORIGINATING = 1 << 2;
    }
}

/// `ioctl()` with a plain number or no argument.
pub(crate) fn ioctl_arg(fd: BorrowedFd, request: libc::Ioctl, arg: libc::c_ulong) -> Result<i32> {
    // SAFETY: the requests this is used for take no pointer.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request, arg) })
}

/// `ioctl()` with a structure of the type that the request is defined for.
pub(crate) fn ioctl_ptr<T>(fd: BorrowedFd, request: libc::Ioctl, arg: &mut T) -> Result<i32> {
    // SAFETY: callers pass the type that belongs to the request, and it outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request, std::ptr::from_mut(arg)) })
}

fn fd_get_devnum(fd: BorrowedFd, flags: BlockDeviceLookupFlags) -> Result<libc::dev_t> {
    let st = fstat(fd)?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFBLK => Ok(st.st_rdev),
        libc::S_IFREG | libc::S_IFDIR if flags.contains(BlockDeviceLookupFlags::BACKING) => {
            get_block_device_fd(fd)?.ok_or(Errno::ENOTBLK)
        }
        _ => Err(Errno::ENOTBLK),
    }
}

/// `ENOENT` if the device is not stacked on another.
pub fn block_device_get_originating(dev: &Device, recursive: bool) -> Result<Device> {
    Device::new_from_devnum('b', block_get_originating(dev.devnum()?, recursive)?)
}

pub fn block_device_is_whole_disk(dev: &Device) -> Result<bool> {
    if !dev.in_subsystem(&["block"])? {
        return Err(Errno::ENOTBLK);
    }
    dev.is_devtype(Some("disk"))
}

pub fn block_device_get_whole_disk(dev: &Device) -> Result<Device> {
    if block_device_is_whole_disk(dev)? {
        return Ok(dev.clone());
    }
    // It has been removed if it has no parent.
    let parent = dev
        .parent()
        .map_err(|e| if e == Errno::ENOENT { Errno::ENODEV } else { e })?;
    if block_device_is_whole_disk(&parent)? {
        Ok(parent)
    } else {
        Err(Errno::ENXIO)
    }
}

pub fn block_device_new_from_fd(fd: BorrowedFd, flags: BlockDeviceLookupFlags) -> Result<Device> {
    let mut dev = Device::new_from_devnum('b', fd_get_devnum(fd, flags)?)?;
    if flags.contains(BlockDeviceLookupFlags::ORIGINATING) {
        match block_device_get_originating(&block_device_get_whole_disk(&dev)?, false) {
            Ok(origin) => dev = origin,
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    if flags.contains(BlockDeviceLookupFlags::WHOLE_DISK) {
        block_device_get_whole_disk(&dev)
    } else {
        Ok(dev)
    }
}

pub fn block_device_new_from_path(path: &str, flags: BlockDeviceLookupFlags) -> Result<Device> {
    let fd = open(path, OFlag::O_CLOEXEC | OFlag::O_PATH, Mode::empty())?;
    block_device_new_from_fd(fd.as_fd(), flags)
}

/// The device behind a file system, or behind the encryption if there is any. None if there is no device.
pub fn get_block_device_harder_fd(fd: BorrowedFd) -> Result<Option<libc::dev_t>> {
    let Some(devno) = get_block_device_fd(fd)? else {
        return Ok(None);
    };
    Ok(Some(block_get_originating(devno, true).unwrap_or_else(
        |e| {
            log_debug_errno!(e, "Failed to chase block device, ignoring");
            devno
        },
    )))
}

pub fn get_block_device_harder(path: &str) -> Result<Option<libc::dev_t>> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    get_block_device_harder_fd(open(path, flags, Mode::empty())?.as_fd())
}

/// Takes the BSD lock that <https://systemd.io/BLOCK_DEVICE_LOCKING> describes, until the descriptor is closed.
/// Only if `open_flags` are for writing does udev look at the partitions again after that.
pub fn lock_whole_block_device(
    devt: libc::dev_t,
    open_flags: OFlag,
    operation: i32,
) -> Result<OwnedFd> {
    let whole_devt = block_get_whole_disk(devt)?;
    let flags = open_flags | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let (fd, _) = device_open_from_devnum(libc::S_IFBLK, whole_devt, flags)?;
    // SAFETY: plain system call on a descriptor we own.
    Errno::result(unsafe { libc::flock(fd.as_raw_fd(), operation) })?;
    Ok(fd)
}

/// Whether the kernel looks for partitions on this device. Where it says so depends on its version.
pub fn blockdev_partscan_enabled(dev: &Device) -> Result<bool> {
    if !dev.in_subsystem(&["block"])? {
        return Err(Errno::ENOTBLK);
    }
    // Linux 6.10
    match dev.sysattr_bool("partscan") {
        Err(Errno::ENOENT) => {}
        r => return r,
    }
    if dev.is_devtype(Some("partition"))? {
        return Ok(false);
    }
    // Since 5.19 loop devices have a flag of their own, that is not part of the attributes below.
    if dev.sysattr_bool("loop/partscan") == Ok(false) {
        return Ok(false);
    }
    match dev.sysattr_int("ext_range") {
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => return Err(e),
        Ok(n) if n <= 1 => return Ok(false),
        Ok(_) => {}
    }
    match dev.sysattr_unsigned_full("capability", 16) {
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
        // GENHD_FL_NO_PART, before and after 5.17.
        Ok(capability) => Ok(capability & (0x0200 | 0x0004) == 0),
    }
}

pub fn blockdev_partscan_enabled_fd(fd: BorrowedFd) -> Result<bool> {
    blockdev_partscan_enabled(&block_device_new_from_fd(
        fd,
        BlockDeviceLookupFlags::empty(),
    )?)
}

#[repr(C)]
struct BlkpgPartition {
    start: i64,
    length: i64,
    pno: i32,
    devname: [u8; 64],
    volname: [u8; 64],
}

#[repr(C)]
struct BlkpgIoctlArg {
    op: i32,
    flags: i32,
    datalen: i32,
    data: *mut BlkpgPartition,
}

fn blkpg(fd: BorrowedFd, op: i32, nr: i32, start: u64, size: u64) -> Result {
    let mut bp = BlkpgPartition {
        start: start as i64,
        length: size as i64,
        pno: nr,
        devname: [0; 64],
        volname: [0; 64],
    };
    let mut ba = BlkpgIoctlArg {
        op,
        flags: 0,
        datalen: size_of::<BlkpgPartition>() as i32,
        data: &mut bp,
    };
    ioctl_ptr(fd, BLKPG, &mut ba).map(drop)
}

pub fn block_device_add_partition(fd: BorrowedFd, nr: i32, start: u64, size: u64) -> Result {
    blkpg(fd, BLKPG_ADD_PARTITION, nr, start, size)
}

pub fn block_device_remove_partition(fd: BorrowedFd, nr: i32) -> Result {
    blkpg(fd, BLKPG_DEL_PARTITION, nr, 0, 0)
}

pub fn block_device_resize_partition(fd: BorrowedFd, nr: i32, start: u64, size: u64) -> Result {
    blkpg(fd, BLKPG_RESIZE_PARTITION, nr, start, size)
}

/// `ENXIO` if this is a partition itself.
pub fn partition_enumerator_new(dev: &Device) -> Result<DeviceEnumerator> {
    if !block_device_is_whole_disk(dev)? {
        return Err(Errno::ENXIO);
    }
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_parent(dev);
    e.add_match_sysname(&format!("{}*", dev.sysname()?));
    e.add_match_subsystem("block", true);
    e.add_match_property("DEVTYPE", Some("partition"));
    Ok(e)
}

/// Whether there were any.
pub fn block_device_remove_all_partitions(
    dev: Option<&Device>,
    fd: Option<BorrowedFd>,
) -> Result<bool> {
    let own_dev;
    let dev = match (dev, fd) {
        (Some(dev), _) => dev,
        (None, Some(fd)) => {
            own_dev = block_device_new_from_fd(fd, BlockDeviceLookupFlags::empty())?;
            &own_dev
        }
        (None, None) => return Err(Errno::EINVAL),
    };
    let mut e = partition_enumerator_new(dev)?;
    let own_fd: OwnedFd;
    let fd = match fd {
        Some(fd) => fd,
        None => {
            own_fd =
                dev.open(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_RDONLY)?;
            own_fd.as_fd()
        }
    };

    let (mut has_partitions, mut failed) = (false, None);
    for part in e.devices() {
        has_partitions = true;
        let devname = part.devname()?;
        let nr = safe_atou(&part.property_value("PARTN")?)? as i32;
        if let Err(e) = btrfs_forget_device(&devname)
            && e != Errno::ENOENT
        {
            log_debug_errno!(e, "Failed to forget btrfs device {devname}, ignoring");
        }
        match block_device_remove_partition(fd, nr) {
            Ok(()) => log_debug!("Removed partition {devname}"),
            Err(Errno::ENODEV) => {
                log_debug!("Kernel removed partition {devname} before us, ignoring")
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to remove partition {devname}");
                failed.get_or_insert(e);
            }
        }
    }
    failed.map_or(Ok(has_partitions), Err)
}

/// Makes btrfs drop a device that is not mounted. `ENOENT` if it does not know it.
pub(crate) fn btrfs_forget_device(path: &str) -> Result {
    const BTRFS_IOC_FORGET_DEV: libc::Ioctl = 0x5000_9405;
    #[repr(C)]
    struct BtrfsIoctlVolArgs {
        fd: i64,
        name: [u8; 4088],
    }

    if path.len() > 4087 {
        return Err(Errno::E2BIG);
    }
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC;
    let control = match open("/dev/btrfs-control", flags, Mode::empty()) {
        Err(Errno::ENOENT) => return Err(Errno::ENOENT),
        r => r?,
    };
    let mut args = BtrfsIoctlVolArgs {
        fd: 0,
        name: [0; 4088],
    };
    args.name[..path.len()].copy_from_slice(path.as_bytes());
    ioctl_ptr(control.as_fd(), BTRFS_IOC_FORGET_DEV, &mut args).map(drop)
}

/// Disks and their partitions have separate caches, so that what was written to one is not necessarily seen through the
/// other.
pub(crate) fn blockdev_flush_cache(fd: BorrowedFd) -> Result {
    const BLKFLSBUF: libc::Ioctl = 0x1261;
    ioctl_arg(fd, BLKFLSBUF, 0).map(drop)
}

pub fn blockdev_get_sector_size(fd: BorrowedFd) -> Result<u32> {
    let mut ssz: libc::c_int = 0;
    ioctl_ptr(fd, BLKSSZGET, &mut ssz)?;
    if ssz <= 0 {
        log_debug!("Block device reported invalid sector size {ssz}.");
        return Err(Errno::EIO);
    }
    Ok(ssz as u32)
}

pub fn blockdev_get_device_size(fd: BorrowedFd) -> Result<u64> {
    let mut sz = 0u64;
    ioctl_ptr(fd, BLKGETSIZE64, &mut sz)?;
    Ok(sz)
}

fn write_zeroes(fd: BorrowedFd, mut offset: u64, mut size: u64) -> Result {
    const ZERO_OUT_BUFFER_SIZE: u64 = 64 * 1024;
    let buffer = vec![0u8; size.min(ZERO_OUT_BUFFER_SIZE) as usize];
    while size > 0 {
        let n = size.min(buffer.len() as u64) as usize;
        match nix::sys::uio::pwrite(fd, &buffer[..n], offset as libc::off_t) {
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
            Ok(0) => return Err(Errno::EIO),
            Ok(n) => {
                offset += n as u64;
                size -= n as u64;
            }
        }
    }
    Ok(())
}

/// Overwrites the range of a block device or regular file with zeroes. Files get a hole, and grow if the range ends
/// behind them. Not for descriptors with `O_DIRECT`: incomplete sectors are left to the page cache.
pub fn blockdev_zero_out(fd: BorrowedFd, offset: u64, size: u64) -> Result {
    const BLKZEROOUT: libc::Ioctl = 0x127f;
    let end = offset.checked_add(size).ok_or(Errno::EOVERFLOW)?;
    let st = fstat(fd)?;
    let kind = st.st_mode & libc::S_IFMT;
    if !matches!(kind, libc::S_IFREG | libc::S_IFBLK) {
        return Err(Errno::ENOTBLK);
    }
    if size == 0 {
        return Ok(());
    }

    if kind == libc::S_IFREG {
        let file_size = st.st_size as u64;
        if offset < file_size {
            let hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
            let len = size.min(file_size - offset);
            match fallocate(fd, hole, offset as libc::off_t, len as libc::off_t) {
                Err(e) if errno_is_not_supported(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to punch hole into regular file, writing zeroes manually"
                    );
                    return write_zeroes(fd, offset, size);
                }
                r => r?,
            }
        }
        if end > file_size {
            nix::unistd::ftruncate(fd, end as libc::off_t)?;
        }
        return Ok(());
    }

    let ssz = u64::from(blockdev_get_sector_size(fd)?);
    // Close to the end of the number range there is no next sector.
    let aligned_start = offset.checked_next_multiple_of(ssz).unwrap_or(u64::MAX);
    let aligned_end = end / ssz * ssz;
    if aligned_start >= aligned_end {
        return write_zeroes(fd, offset, size);
    }
    write_zeroes(fd, offset, aligned_start - offset)?;

    let mut range = [aligned_start, aligned_end - aligned_start];
    let mut r = ioctl_ptr(fd, BLKZEROOUT, &mut range);
    if r == Err(Errno::EBUSY) {
        // Dirty pages can be in the way if another partition is in use, those of our own writes for example.
        log_debug_errno!(
            Errno::EBUSY,
            "Failed to zero out block device via BLKZEROOUT, synchronizing and retrying"
        );
        nix::unistd::fdatasync(fd).map_err(|e| {
            log_debug_errno!(e, "Failed to synchronize block device before zeroing out")
        })?;
        r = ioctl_ptr(fd, BLKZEROOUT, &mut range);
    }
    if let Err(e) = r {
        if !errno_is_not_supported(e) && e != Errno::EBUSY {
            return Err(log_debug_errno!(
                e,
                "Failed to zero out block device via BLKZEROOUT"
            ));
        }
        log_debug_errno!(
            e,
            "Failed to zero out block device via BLKZEROOUT, writing zeroes manually"
        );
        write_zeroes(fd, aligned_start, aligned_end - aligned_start)?;
    }
    write_zeroes(fd, aligned_end, end - aligned_end)
}

/// `/dev/sda1` for `/dev/sda`, but `/dev/loop0p1` for `/dev/loop0`.
pub fn partition_node_of(node: &str, nr: u32) -> Result<String> {
    let (dn, name, must_be_directory) = path_split_prefix_filename(node)?;
    if must_be_directory {
        return Err(Errno::EISDIR);
    }
    let p = if name.ends_with(|c: char| c.is_ascii_digit()) {
        "p"
    } else {
        ""
    };
    let sub = format!("{name}{p}{nr}");
    Ok(dn.map_or(sub.clone(), |dn| path_join(&[&dn, &sub])))
}

/// The block device that the root file system is on, or `/usr/` if the root file system is on none. `None` if there is
/// not exactly one.
pub fn blockdev_get_root(level: i32) -> Result<Option<libc::dev_t>> {
    // Where the root device was before it was replaced by an overlay.
    const VOLATILE_ROOT: &str = "/run/systemd/volatile-root";
    match nix::fcntl::readlink(VOLATILE_ROOT) {
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_full_errno!(
                level,
                e,
                "Failed to read symlink {VOLATILE_ROOT}"
            ));
        }
        Ok(p) => {
            let (m, devno) = device_path_parse_major_minor(&p.to_string_lossy()).map_err(|e| {
                log_full_errno!(level, e, "Failed to parse major/minor device node")
            })?;
            if m & libc::S_IFMT != libc::S_IFBLK {
                log_full!(level, "Volatile root device is of wrong type.");
                return Err(Errno::ENOTBLK);
            }
            return Ok(Some(devno));
        }
    }

    for (path, what, name) in [("/", "root file system", "root"), ("/usr", "/usr", "/usr/")] {
        let d = get_block_device_harder(path).map_err(|e| match e {
            Errno::EUCLEAN => log_full_errno_field!(
                level,
                e,
                "File system behind {what} is reported by btrfs to be backed by pseudo-device /dev/root, which is \
                 not a valid userspace accessible device node. Cannot determine correct backing block device."
            ),
            e => log_full_errno!(level, e, "Failed to determine block device of {name} file system"),
        })?;
        if d.is_some() {
            return Ok(d);
        }
    }

    let d = match extension_overlay_block("/usr", ImageClass::Sysext) {
        Err(Errno::ENOENT | Errno::ENOTTY) => None,
        r => r.map_err(|e| {
            log_full_errno!(
                level,
                e,
                "Failed to determine backing device of /usr/ extension overlay"
            )
        })?,
    };
    if d.is_none() {
        log_debug!("Neither root nor /usr/ file system are on a (single) block device.");
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify_range(fd: BorrowedFd, offset: u64, size: u64, expected: u8) {
        let mut buffer = vec![!expected; size as usize];
        assert_eq!(
            nix::sys::uio::pread(fd, &mut buffer, offset as i64),
            Ok(buffer.len())
        );
        assert!(
            buffer.iter().all(|b| *b == expected),
            "{offset}+{size} is not all {expected}"
        );
    }

    #[test]
    fn zero_out() {
        const FILE_SIZE: u64 = 200 * 1024;
        let file = sd_basic::memfd_util::memfd_new(Some("test-blockdev-zero-out")).unwrap();
        let fd = file.as_fd();
        let file_size = || fstat(fd).unwrap().st_size as u64;
        sd_basic::io_util::loop_write(fd, vec![0xaa; FILE_SIZE as usize]).unwrap();

        blockdev_zero_out(fd, 17, 0).unwrap();
        verify_range(fd, 0, FILE_SIZE, 0xaa);
        assert_eq!(file_size(), FILE_SIZE);

        assert_eq!(
            blockdev_zero_out(fd, u64::MAX - 5, 10),
            Err(Errno::EOVERFLOW)
        );
        assert_eq!(blockdev_zero_out(fd, u64::MAX, 1), Err(Errno::EOVERFLOW));
        verify_range(fd, 0, FILE_SIZE, 0xaa);

        let (offset, size) = (1234, 150 * 1024 + 77);
        blockdev_zero_out(fd, offset, size).unwrap();
        verify_range(fd, 0, offset, 0xaa);
        verify_range(fd, offset, size, 0);
        verify_range(fd, offset + size, FILE_SIZE - offset - size, 0xaa);
        assert_eq!(file_size(), FILE_SIZE);

        blockdev_zero_out(fd, FILE_SIZE - 100, 300).unwrap();
        verify_range(fd, offset + size, FILE_SIZE - offset - size - 100, 0xaa);
        verify_range(fd, FILE_SIZE - 100, 300, 0);
        assert_eq!(file_size(), FILE_SIZE + 200);

        blockdev_zero_out(fd, FILE_SIZE + 1000, 50).unwrap();
        verify_range(fd, FILE_SIZE - 100, 1150, 0);
        assert_eq!(file_size(), FILE_SIZE + 1050);

        let (_read, write) = nix::unistd::pipe().unwrap();
        assert_eq!(blockdev_zero_out(write.as_fd(), 0, 10), Err(Errno::ENOTBLK));
    }

    #[test]
    fn partition_nodes() {
        for (node, nr, expected) in [
            ("/dev/sda", 2, Ok("/dev/sda2")),
            ("sda", 3, Ok("sda3")),
            ("/dev/nvme0n1", 7, Ok("/dev/nvme0n1p7")),
            ("nvme0n1", 8, Ok("nvme0n1p8")),
            ("/dev/loop1", 3, Ok("/dev/loop1p3")),
            ("", 1, Err(Errno::EINVAL)),
            ("/", 1, Err(Errno::EADDRNOTAVAIL)),
            ("/dev/", 1, Err(Errno::EISDIR)),
            ("/sda", 1, Ok("/sda1")),
            (".", 1, Err(Errno::EADDRNOTAVAIL)),
        ] {
            assert_eq!(
                partition_node_of(node, nr),
                expected.map(str::to_owned),
                "{node}"
            );
        }
    }
}
