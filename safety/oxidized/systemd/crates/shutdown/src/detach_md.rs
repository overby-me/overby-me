//! `src/shutdown/detach-md.c`

use std::fs::OpenOptions;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;

use sd_basic::blockdev_util::get_block_device;
use sd_basic::errno::{errno_is_device_absent, errno_of};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno, log_info};
use sd_device::{
    DeviceEnumerator, log_device_debug, log_device_full_errno, log_device_warning_errno,
};

use crate::detach_dm::BlockDevice;
use crate::sync_with_progress;

/// `_IO(MD_MAJOR, 0x32)`
const STOP_ARRAY: libc::Ioctl = 0x0932;

/// The last one first.
fn md_list_get() -> Result<Vec<BlockDevice>> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("block", true);
    e.add_match_sysname("md*");
    // Filter out partitions.
    e.add_match_property("DEVTYPE", Some("disk"));

    let mut l = Vec::new();
    for d in &e.devices() {
        let path = match d.devname() {
            Ok(path) => path,
            Err(e) => {
                log_device_warning_errno!(
                    d,
                    e,
                    "Failed to get name of enumerated device, ignoring"
                );
                continue;
            }
        };
        let devnum = match d.devnum() {
            Ok(devnum) => devnum,
            Err(e) => {
                log_device_warning_errno!(
                    d,
                    e,
                    "Failed to get devno of enumerated device '{path}', ignoring device"
                );
                continue;
            }
        };

        // MD "containers" are a special type of MD devices, used for external metadata. Since they
        // don't provide RAID functionality in themselves we don't need to stop them. The property
        // is set by mdadm in userspace, which is an optional package.
        match d.property_value("MD_LEVEL") {
            Ok(level) if level == "container" => {
                log_device_debug!(
                    d,
                    "Skipping MD device '{path}' because it is a container MD device."
                );
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                log_device_full_errno!(
                    d,
                    if e == Errno::ENOENT {
                        LOG_DEBUG
                    } else {
                        LOG_WARNING
                    },
                    e,
                    "Failed to get MD_LEVEL property for {path}, assuming regular MD device, not a container"
                );
            }
        }

        l.push(BlockDevice { path, devnum });
    }
    l.reverse();
    Ok(l)
}

/// Returns whether anything changed.
fn delete_md(m: &BlockDevice) -> Result<bool> {
    let fd = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(&m.path)
        .map_err(|e| errno_of(&e))
    {
        Ok(fd) => fd,
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(
                e,
                "Tried to open MD device '{}', but device disappeared by now, ignoring",
                m.path
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(log_debug_errno!(e, "Failed to open MD device '{}'", m.path));
        }
    };

    let _ = sync_with_progress(Some(fd.as_fd()));

    // SAFETY: the request takes no argument.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), STOP_ARRAY, 0) })
        .map_err(|e| log_debug_errno!(e, "Failed to issue STOP_ARRAY on MD device '{}'", m.path))?;
    Ok(true)
}

fn md_points_list_detach(list: &[BlockDevice], changed: &mut bool, last_try: bool) -> usize {
    let mut n_failed = 0;
    let os = ["/", "/usr"].map(|p| get_block_device(p).ok().flatten());

    for m in list {
        if m.is_os(&os) {
            log_debug!(
                "Not detaching MD {} that backs the OS itself, skipping.",
                m.path
            );
            n_failed += 1;
            continue;
        }

        log_info!(
            "Stopping MD {} ({}:{}).",
            m.path,
            libc::major(m.devnum),
            libc::minor(m.devnum)
        );
        match delete_md(m) {
            Ok(r) => *changed |= r,
            Err(e) => {
                log_full_errno!(
                    if last_try { LOG_ERR } else { LOG_INFO },
                    e,
                    "Could not stop MD {}",
                    m.path
                );
                n_failed += 1;
            }
        }
    }

    n_failed
}

/// Returns how many are left.
pub fn md_detach_all(changed: &mut bool, last_try: bool) -> Result<usize> {
    Ok(md_points_list_detach(&md_list_get()?, changed, last_try))
}
