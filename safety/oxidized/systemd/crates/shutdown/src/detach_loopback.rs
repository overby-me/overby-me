//! `src/shutdown/detach-loopback.c`

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};

use sd_basic::blockdev_util::block_get_whole_disk;
use sd_basic::errno::{errno_is_device_absent, errno_of};
use sd_basic::log::{LOG_ERR, LOG_INFO};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno, log_info};
use sd_device::DeviceEnumerator;
use sd_dissect::blockdev_util::get_block_device_harder;

use crate::detach_dm::BlockDevice;
use crate::sync_with_progress;

const LOOP_CLR_FD: libc::Ioctl = 0x4C01;
const LOOP_SET_STATUS64: libc::Ioctl = 0x4C04;
const LOOP_GET_STATUS64: libc::Ioctl = 0x4C05;

const LO_FLAGS_AUTOCLEAR: u32 = 4;

/// `struct loop_info64`
#[repr(C)]
struct LoopInfo64 {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    sizelimit: u64,
    number: u32,
    encrypt_type: u32,
    encrypt_key_size: u32,
    flags: u32,
    file_name: [u8; 64],
    crypt_name: [u8; 64],
    encrypt_key: [u8; 32],
    init: [u64; 2],
}

const _: () = assert!(size_of::<LoopInfo64>() == 232, "the size of the kernel's");

fn loop_get_status(fd: &File) -> Result<LoopInfo64> {
    let mut info = LoopInfo64 {
        device: 0,
        inode: 0,
        rdevice: 0,
        offset: 0,
        sizelimit: 0,
        number: 0,
        encrypt_type: 0,
        encrypt_key_size: 0,
        flags: 0,
        file_name: [0; 64],
        crypt_name: [0; 64],
        encrypt_key: [0; 32],
        init: [0; 2],
    };
    // SAFETY: the kernel writes a structure of exactly this size.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), LOOP_GET_STATUS64, &raw mut info) })?;
    Ok(info)
}

/// The last one first.
fn loopback_list_get() -> Result<Vec<BlockDevice>> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("block", true);
    e.add_match_sysname("loop*");
    e.add_match_sysattr("loop/backing_file", None, true);

    let mut l: Vec<_> = e.devices().iter().filter_map(BlockDevice::new).collect();
    l.reverse();
    Ok(l)
}

/// Returns whether anything changed. `EBUSY` if the device is still attached.
fn delete_loopback(device: &str) -> Result<bool> {
    let fd = match File::open(device).map_err(|e| errno_of(&e)) {
        Ok(fd) => fd,
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(
                e,
                "Tried to open loopback device '{device}', but device disappeared by now, ignoring"
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to open loopback device '{device}'"
            ));
        }
    };

    // Loopback block devices don't sync in-flight blocks when we clear the fd, hence sync
    // explicitly first.
    let _ = sync_with_progress(Some(fd.as_fd()));

    // SAFETY: the request takes no argument.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), LOOP_CLR_FD, 0) }) {
        Ok(_) => {}
        Err(Errno::ENXIO) => return Ok(false), // Nothing bound, didn't do anything.
        Err(Errno::EBUSY) => return set_autoclear(&fd, device),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to clear loopback device {device}"
            ));
        }
    }

    let info = match loop_get_status(&fd) {
        Ok(info) => info,
        // If the LOOP_CLR_FD above succeeded we'll see ENXIO here.
        Err(Errno::ENXIO) => {
            log_debug!("Successfully detached loopback device {device}.");
            return Ok(true);
        }
        Err(e) => {
            // The LOOP_CLR_FD at least worked, let's hope for the best.
            log_debug_errno!(
                e,
                "Failed to invoke LOOP_GET_STATUS64 on loopback device {device}, ignoring"
            );
            return Ok(true);
        }
    };

    // Linux makes LOOP_CLR_FD succeed whenever LO_FLAGS_AUTOCLEAR is set without actually doing
    // anything. Let's hence not claim we did anything in this case.
    if info.flags & LO_FLAGS_AUTOCLEAR != 0 {
        log_debug!(
            "Successfully called LOOP_CLR_FD on a loopback device {device} with autoclear set, which is a NOP."
        );
    } else {
        log_debug!("Weird, LOOP_CLR_FD succeeded but the device is still attached on {device}.");
    }
    Err(Errno::EBUSY)
}

/// Lets the kernel detach a busy device as soon as nobody uses it anymore.
fn set_autoclear(fd: &File, device: &str) -> Result<bool> {
    let mut info = match loop_get_status(fd) {
        Ok(info) => info,
        Err(Errno::ENXIO) => return Ok(true), // Suddenly detached after all? Fine by us then.
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to invoke LOOP_GET_STATUS64 on loopback device {device}, ignoring"
            );
            return Err(Errno::EBUSY);
        }
    };
    if info.flags & LO_FLAGS_AUTOCLEAR != 0 {
        return Err(Errno::EBUSY);
    }

    info.flags |= LO_FLAGS_AUTOCLEAR;
    // SAFETY: the kernel reads a structure of exactly this size.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), LOOP_SET_STATUS64, &raw const info) })
    {
        Ok(_) => {
            log_debug!("Successfully set LO_FLAGS_AUTOCLEAR flag for loop device {device}.");
        }
        Err(Errno::ENXIO) => return Ok(true),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to set LO_FLAGS_AUTOCLEAR flag for loop device {device}, ignoring"
            );
        }
    }
    Err(Errno::EBUSY)
}

fn loopback_points_list_detach(list: &[BlockDevice], changed: &mut bool, last_try: bool) -> usize {
    let mut n_failed = 0;
    let os = ["/", "/usr"].map(|p| {
        let d = get_block_device_harder(p).ok().flatten()?;
        Some(block_get_whole_disk(d).unwrap_or(d))
    });

    for m in list {
        if m.is_os(&os) {
            log_debug!(
                "Not detaching loopback device {} that backs the OS itself, skipping.",
                m.path
            );
            n_failed += 1;
            continue;
        }

        log_info!("Detaching loopback {}.", m.path);
        match delete_loopback(&m.path) {
            Ok(r) => *changed |= r,
            Err(e) => {
                log_full_errno!(
                    if last_try { LOG_ERR } else { LOG_INFO },
                    e,
                    "Could not detach loopback {}",
                    m.path
                );
                n_failed += 1;
            }
        }
    }

    n_failed
}

/// Returns how many are left.
pub fn loopback_detach_all(changed: &mut bool, last_try: bool) -> Result<usize> {
    Ok(loopback_points_list_detach(
        &loopback_list_get()?,
        changed,
        last_try,
    ))
}
