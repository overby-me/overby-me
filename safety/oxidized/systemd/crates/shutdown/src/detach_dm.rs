//! `src/shutdown/detach-dm.c`

use std::fs::OpenOptions;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;

use sd_basic::blockdev_util::get_block_device;
use sd_basic::errno::errno_of;
use sd_basic::log::{LOG_ERR, LOG_INFO};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno, log_info};
use sd_device::{Device, DeviceEnumerator};

use crate::sync_with_progress;

/// A device node and its number, for all kinds of block devices we detach.
pub struct BlockDevice {
    pub path: String,
    pub devnum: libc::dev_t,
}

impl BlockDevice {
    /// Nothing for a device without a node.
    pub fn new(d: &Device) -> Option<Self> {
        Some(Self {
            devnum: d.devnum().ok()?,
            path: d.devname().ok()?,
        })
    }

    /// Whether it backs / or /usr, of which `None` stands for "not a single block device".
    pub fn is_os(&self, os: &[Option<libc::dev_t>; 2]) -> bool {
        os.iter()
            .flatten()
            .any(|d| libc::major(*d) != 0 && *d == self.devnum)
    }
}

/// `struct dm_ioctl`
#[repr(C)]
#[derive(Default)]
struct DmIoctl {
    version: [u32; 3],
    data_size: u32,
    data_start: u32,
    target_count: u32,
    open_count: i32,
    flags: u32,
    event_nr: u32,
    padding: u32,
    dev: u64,
    name: Name,
    uuid: Uuid,
    data: [u8; 7],
}

#[repr(transparent)]
struct Name([u8; 128]);

impl Default for Name {
    fn default() -> Self {
        Self([0; 128])
    }
}

#[repr(transparent)]
struct Uuid([u8; 129]);

impl Default for Uuid {
    fn default() -> Self {
        Self([0; 129])
    }
}

const _: () = assert!(size_of::<DmIoctl>() == 312, "the size is part of the ioctl");

/// `_IOWR(0xfd, 4, struct dm_ioctl)`
const DM_DEV_REMOVE: libc::Ioctl = 0xc138_fd04;

/// The last one first.
fn dm_list_get() -> Result<Vec<BlockDevice>> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("block", true);
    e.add_match_sysname("dm-*");

    let mut l: Vec<_> = e.devices().iter().filter_map(BlockDevice::new).collect();
    l.reverse();
    Ok(l)
}

fn delete_dm(m: &BlockDevice) -> Result {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&m.path)
    {
        Ok(fd) => {
            let _ = sync_with_progress(Some(fd.as_fd()));
        }
        Err(e) => {
            log_debug_errno!(
                errno_of(&e),
                "Failed to open DM block device {} for syncing, ignoring",
                m.path
            );
        }
    }

    let fd = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/mapper/control")
        .map_err(|e| log_debug_errno!(errno_of(&e), "Failed to open /dev/mapper/control"))?;

    let mut args = DmIoctl {
        version: [4, 0, 0],
        data_size: size_of::<DmIoctl>() as u32,
        dev: m.devnum,
        ..DmIoctl::default()
    };
    // SAFETY: the structure has the size that both the request and data_size say.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), DM_DEV_REMOVE, &raw mut args) }).map(drop)
}

fn dm_points_list_detach(list: &[BlockDevice], changed: &mut bool, last_try: bool) -> usize {
    let mut n_failed = 0;
    let os = ["/", "/usr"].map(|p| get_block_device(p).ok().flatten());

    for m in list {
        if m.is_os(&os) {
            log_debug!(
                "Not detaching DM {} that backs the OS itself, skipping.",
                m.path
            );
            n_failed += 1;
            continue;
        }

        log_info!(
            "Detaching DM {} ({}:{}).",
            m.path,
            libc::major(m.devnum),
            libc::minor(m.devnum)
        );
        if let Err(e) = delete_dm(m) {
            log_full_errno!(
                if last_try { LOG_ERR } else { LOG_INFO },
                e,
                "Could not detach DM {}",
                m.path
            );
            n_failed += 1;
            continue;
        }

        *changed = true;
    }

    n_failed
}

/// Returns how many are left.
pub fn dm_detach_all(changed: &mut bool, last_try: bool) -> Result<usize> {
    Ok(dm_points_list_detach(&dm_list_get()?, changed, last_try))
}
