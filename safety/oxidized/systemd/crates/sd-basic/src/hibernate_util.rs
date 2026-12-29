//! `src/shared/hibernate-util.c`: where the image of the system goes when it hibernates.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};

use crate::blockdev_util::get_block_device_fd;
use crate::btrfs_util::btrfs_get_file_physical_offset_fd;
use crate::devnum_util::{device_path_make_canonical, format_devnum, parse_devnum};
use crate::efivars::{efi_set_variable, efi_systemd_variable, is_efi_boot};
use crate::env_util::getenv_bool;
use crate::fileio::{
    WriteStringFileFlags, get_proc_field, read_full_virtual_file_string, read_one_line_file,
    write_string_file,
};
use crate::memory_util::page_size;
use crate::parse_util::safe_atou64;
use crate::path_util::path_startswith;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_has_key};
use crate::stat_util::{fd_is_fs_type, stat_verify_block, stat_verify_regular};
use crate::{Errno, Result};

/// How much of the free swap space the image may take.
const HIBERNATION_SWAP_THRESHOLD: f64 = 0.98;
const BTRFS_SUPER_MAGIC: libc::c_long = 0x9123_683e;

/// What `/sys/power/resume` and `/sys/power/resume_offset` stand for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HibernationDevice {
    pub devno: libc::dev_t,
    /// In pages.
    pub offset: u64,
    pub path: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FiemapExtent {
    pub fe_logical: u64,
    pub fe_physical: u64,
    pub fe_length: u64,
    reserved64: [u64; 2],
    pub fe_flags: u32,
    reserved: [u32; 3],
}

const FIEMAP_FLAG_SYNC: u32 = 1;
const FIEMAP_EXTENT_LAST: u32 = 1;
/// How many extents to ask for at once.
const FIEMAP_COUNT: usize = 128;

#[repr(C)]
struct Fiemap {
    fm_start: u64,
    fm_length: u64,
    fm_flags: u32,
    fm_mapped_extents: u32,
    fm_extent_count: u32,
    fm_reserved: u32,
    fm_extents: [FiemapExtent; FIEMAP_COUNT],
}

/// `_IOWR('f', 11, struct fiemap)`, whose size does not include the extents.
const FS_IOC_FIEMAP: u64 = 0xc020_660b;

/// Where the parts of a file are on the disk.
pub fn read_fiemap(fd: BorrowedFd<'_>) -> Result<Vec<FiemapExtent>> {
    let st = fstat(fd).map_err(|e| log_debug_errno!(e, "Cannot determine file size"))?;
    stat_verify_regular(&st)?;

    let length = st.st_size as u64;
    let (mut start, mut extents) = (0, Vec::new());
    while start < length {
        let mut fiemap = Fiemap {
            fm_start: start,
            fm_length: length,
            fm_flags: FIEMAP_FLAG_SYNC,
            fm_mapped_extents: 0,
            fm_extent_count: FIEMAP_COUNT as u32,
            fm_reserved: 0,
            fm_extents: [FiemapExtent::default(); FIEMAP_COUNT],
        };
        // SAFETY: the kernel writes as many extents as the structure says it has space for.
        Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), FS_IOC_FIEMAP as _, &raw mut fiemap) })
            .map_err(|e| log_debug_errno!(e, "Failed to read extents"))?;

        let found = &fiemap.fm_extents[..fiemap.fm_mapped_extents as usize];
        extents.extend_from_slice(found);
        // Some file systems return fewer than there are, so go on after the last one.
        match found.last() {
            Some(last) if last.fe_flags & FIEMAP_EXTENT_LAST == 0 => {
                start = last.fe_logical + last.fe_length
            }
            _ => break,
        }
    }
    Ok(extents)
}

fn read_number(path: &str) -> Result<u64> {
    let s = read_one_line_file(path).map_err(|e| log_debug_errno!(e, "Failed to read {path}"))?;
    safe_atou64(&s).map_err(|e| log_debug_errno!(e, "Failed to parse {path} '{s}'"))
}

fn read_resume_config() -> Result<(libc::dev_t, u64)> {
    let noresume = proc_cmdline_has_key("noresume", ProcCmdlineFlags::empty()).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if 'noresume' kernel command line option is set"
        )
    })?;
    if noresume {
        log_debug!(
            "'noresume' kernel command line option is set, refusing hibernation device lookup."
        );
        return Err(Errno::ENOTRECOVERABLE);
    }

    let devno = read_one_line_file("/sys/power/resume")
        .map_err(|e| log_debug_errno!(e, "Failed to read /sys/power/resume"))?;
    let devno = parse_devnum(&devno)
        .map_err(|e| log_debug_errno!(e, "Failed to parse /sys/power/resume devno '{devno}'"))?;
    let offset = read_number("/sys/power/resume_offset")?;

    if devno == 0 && offset > 0 {
        log_debug!(
            "Found populated /sys/power/resume_offset ({offset}) but /sys/power/resume is not set, refusing."
        );
        return Err(Errno::ENOMEDIUM);
    }
    Ok((devno, offset))
}

/// A line of `/proc/swaps`
#[derive(Clone, Debug, PartialEq, Eq)]
struct SwapEntry {
    path: String,
    swapfile: bool,
    size: u64,
    used: u64,
    priority: i32,
}

impl SwapEntry {
    fn free(&self) -> u64 {
        self.size.saturating_sub(self.used)
    }

    fn can_hold_image(&self, active: u64) -> bool {
        active > 0 && fits(active, self.free())
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "upstream compares as floating point too, and kilobytes only get this large with 8 EiB of memory"
)]
fn fits(active: u64, free: u64) -> bool {
    active as f64 <= free as f64 * HIBERNATION_SWAP_THRESHOLD
}

/// The device number and the offset in pages.
fn swap_entry_get_resume_config(swap: &SwapEntry) -> Result<(libc::dev_t, u64)> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = open(swap.path.as_str(), flags, Mode::empty())?;
    let st = fstat(&fd)?;
    if !swap.swapfile {
        stat_verify_block(&st)?;
        return Ok((st.st_rdev, 0));
    }

    stat_verify_regular(&st)?;
    let devno = get_block_device_fd(fd.as_fd())?.ok_or(Errno::EMEDIUMTYPE)?;

    let btrfs = fd_is_fs_type(fd.as_fd(), BTRFS_SUPER_MAGIC).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if swap file '{}' is on Btrfs",
            swap.path
        )
    })?;
    let offset = if btrfs {
        // Extents are in terms of a logical address space there.
        btrfs_get_file_physical_offset_fd(fd.as_fd())?
    } else {
        let extents = read_fiemap(fd.as_fd()).map_err(|e| {
            log_debug_errno!(e, "Failed to read extent map for swap file '{}'", swap.path)
        })?;
        extents.first().map_or(0, |e| e.fe_physical)
    };
    Ok((devno, offset / page_size() as u64))
}

fn parse_swaps(text: &str) -> Result<Vec<SwapEntry>> {
    let mut entries = Vec::new();
    for (i, line) in text.lines().enumerate().skip(1) {
        let bad = || {
            log_debug!("Failed to parse /proc/swaps line {i}.");
            Errno::EIO
        };
        let words: Vec<&str> = line.split_whitespace().collect();
        let &[path, type_, size, used, priority] = &words[..] else {
            return Err(bad());
        };

        let swapfile = match type_ {
            "file" if path.ends_with("\\040(deleted)") => {
                log_debug!("Swap file '{path}' has been deleted, ignoring.");
                continue;
            }
            "file" => true,
            "partition"
                if path_startswith(path, "/dev/").is_some_and(|node| node.starts_with("zram")) =>
            {
                log_debug!("Swap partition '{path}' is a zram device, ignoring.");
                continue;
            }
            "partition" => false,
            _ => {
                log_debug!(
                    "Swap type {type_} is not supported for hibernation, ignoring device: {path}"
                );
                continue;
            }
        };
        entries.push(SwapEntry {
            path: path.into(),
            swapfile,
            size: size.parse().map_err(|_e| bad())?,
            used: used.parse().map_err(|_e| bad())?,
            priority: priority.parse().map_err(|_e| bad())?,
        });
    }
    Ok(entries)
}

fn get_proc_meminfo_active() -> Result<u64> {
    let active = get_proc_field("/proc/meminfo", "Active(anon)")
        .map_err(|e| log_debug_errno!(e, "Failed to retrieve Active(anon) from /proc/meminfo"))?;
    let number = active.split_whitespace().next().unwrap_or_default();
    safe_atou64(number).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to parse Active(anon) '{active}' from /proc/meminfo"
        )
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuitableDevice {
    pub device: HibernationDevice,
    /// Whether it is the one that `/sys/power/resume` is set to. Else the kernel does not know yet where to resume from.
    pub resume_set: bool,
    /// In KiB, like `used`.
    pub size: u64,
    pub used: u64,
}

/// Only ever returns what somebody with full access to the system chose: the device to resume from, or a swap space
/// that is in use. Anything else might be a device that was attached to get hold of the contents of the memory.
pub fn find_suitable_hibernation_device() -> Result<SuitableDevice> {
    // Only for choosing between several.
    let active = get_proc_meminfo_active().unwrap_or(0);
    let (resume_devno, resume_offset) = read_resume_config()?;

    let swaps = read_full_virtual_file_string("/proc/swaps")
        .map_err(|e| log_debug_errno!(e, "Failed to open /proc/swaps"))?;
    let mut entry: Option<(SwapEntry, libc::dev_t, u64)> = None;
    for swap in parse_swaps(&swaps)? {
        let (devno, offset) = match swap_entry_get_resume_config(&swap) {
            Ok(config) => config,
            Err(Errno::EMEDIUMTYPE) => {
                log_debug_errno_field!(
                    Errno::EMEDIUMTYPE,
                    "Unable to acquire backing block device for swap file '{}' (maybe on a RAID btrfs?), ignoring.",
                    swap.path
                );
                continue;
            }
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to get devno and offset for swap '{}'",
                    swap.path
                ));
            }
        };

        if resume_devno > 0 {
            if devno == resume_devno && (!swap.swapfile || offset == resume_offset) {
                entry = Some((swap, devno, offset));
                break;
            }
            continue;
        }

        let rank = |s: &SwapEntry| (s.can_hold_image(active), s.priority, s.free());
        if entry
            .as_ref()
            .is_none_or(|(best, ..)| rank(&swap) > rank(best))
        {
            entry = Some((swap, devno, offset));
        }
    }

    let Some((swap, devno, offset)) = entry else {
        if resume_devno > 0 {
            log_debug!("Cannot find swap entry corresponding to /sys/power/resume.");
            return Err(Errno::ESTALE);
        }
        log_debug!("No swap space available for hibernation.");
        return Err(Errno::ENOSPC);
    };

    let path = if swap.swapfile {
        device_path_make_canonical(libc::S_IFBLK, devno).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to format canonical device path for devno '{}'",
                format_devnum(devno)
            )
        })?
    } else {
        swap.path
    };
    Ok(SuitableDevice {
        device: HibernationDevice {
            devno,
            offset,
            path,
        },
        resume_set: resume_devno > 0,
        size: swap.size,
        used: swap.used,
    })
}

/// Returns whether the device to resume from is set, as opposed to one that would have to be passed on through EFI.
pub fn hibernation_is_safe() -> Result<bool> {
    let bypass_space_check = getenv_bool("SYSTEMD_BYPASS_HIBERNATION_MEMORY_CHECK") == Ok(true);

    let d = match find_suitable_hibernation_device() {
        // Swap space may only be added right before, and then this is not the moment to check anything.
        Err(Errno::ENOSPC | Errno::ESTALE) if bypass_space_check => return Ok(false),
        d => d?,
    };
    if !d.resume_set && !is_efi_boot() {
        log_debug!("Not running on EFI and resume= is not set. Hibernation is not safe.");
        return Err(Errno::ENOTRECOVERABLE);
    }
    if bypass_space_check {
        return Ok(false);
    }

    let active = get_proc_meminfo_active()?;
    let enough = fits(active, d.size - d.used);
    log_debug!(
        "Detected {} swap for hibernation: Active(anon)={active} kB, size={} kB, used={} kB, threshold={}%",
        if enough { "enough" } else { "not enough" },
        d.size,
        d.used,
        100.0 * HIBERNATION_SWAP_THRESHOLD
    );
    if enough {
        Ok(d.resume_set)
    } else {
        Err(Errno::ENOSPC)
    }
}

pub fn write_resume_config(devno: libc::dev_t, offset: u64, device: &str) -> Result {
    let flags = WriteStringFileFlags::DISABLE_BUFFER;
    write_string_file("/sys/power/resume_offset", &offset.to_string(), flags).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to write swap file offset {offset} to /sys/power/resume_offset for device '{device}'"
        )
    })?;
    log_debug!("Wrote resume_offset={offset} for device '{device}' to /sys/power/resume_offset.");

    let devno = format_devnum(devno);
    write_string_file("/sys/power/resume", &devno, flags).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to write device '{device}' ({devno}) to /sys/power/resume"
        )
    })?;
    log_debug!("Wrote resume={devno} for device '{device}' to /sys/power/resume.");
    Ok(())
}

/// Returns whether there was one.
pub fn clear_efi_hibernate_location_and_warn() -> Result<bool> {
    if !is_efi_boot() {
        return Ok(false);
    }
    match efi_set_variable(&efi_systemd_variable("HibernateLocation"), &[]) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(log_warning_errno!(
            e,
            "Failed to clear HibernateLocation EFI variable"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SWAPS: &str = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
        /dev/dm-1                               partition\t8388604\t\t100\t\t-2\n\
        /swap/file\\040(deleted)                 file\t\t1024\t\t0\t\t-3\n\
        /dev/zram0                              partition\t4194300\t\t0\t\t100\n\
        /swap/file                              file\t\t1024\t\t1024\t\t5\n";

    #[test]
    fn swap_spaces_that_cannot_hold_an_image_are_left_out() {
        let l = parse_swaps(SWAPS).unwrap();
        assert_eq!(
            l.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            ["/dev/dm-1", "/swap/file"]
        );
        assert_eq!(
            (l[0].swapfile, l[0].free(), l[0].priority),
            (false, 8_388_504, -2)
        );
        assert_eq!((l[1].swapfile, l[1].free()), (true, 0));
        assert!(
            l[0].can_hold_image(8_000_000)
                && !l[0].can_hold_image(8_388_000)
                && !l[0].can_hold_image(0)
        );
        assert_eq!(parse_swaps("header\nfoo bar\n"), Err(Errno::EIO));
    }

    #[test]
    fn a_file_has_extents() {
        let template = crate::fs_util::var_tmp_dir().unwrap() + "/fiemap-test.XXXXXX";
        let (fd, path) = crate::tmpfile_util::mkostemp_safe(&template).unwrap();
        std::fs::remove_file(&path).unwrap();
        crate::io_util::loop_write(fd.as_fd(), vec![1u8; 100_000]).unwrap();
        let r = read_fiemap(fd.as_fd());
        // Not every file system can tell.
        if let Ok(l) = r {
            assert!(!l.is_empty() && l.iter().map(|e| e.fe_length).sum::<u64>() >= 100_000);
        }
    }
}
