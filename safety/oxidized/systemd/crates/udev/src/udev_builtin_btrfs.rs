// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin-btrfs.c`

use std::os::fd::AsRawFd;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::errno::errno_is_device_absent_or_empty;
use sd_basic::string_util::one_zero;
use sd_basic::{Errno, Result};
use sd_device::{
    log_device_debug, log_device_debug_errno, log_device_error, log_device_error_errno,
};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_def::EventMode;
use crate::udev_event::UdevEvent;

/// `struct btrfs_ioctl_vol_args`
#[repr(C)]
struct VolArgs {
    fd: i64,
    name: [u8; 4088],
}

nix::ioctl_read!(btrfs_ioc_devices_ready, 0x94, 39, VolArgs);

/// Whether all devices of the file system are there.
fn builtin_btrfs(event: &mut UdevEvent, argv: &[String]) -> Result {
    let dev = event.dev.clone();
    if !(2..=3).contains(&argv.len()) || argv[1] != "ready" {
        log_device_error!(&dev, "Invalid arguments.");
        return Err(Errno::EINVAL);
    }
    let node = dev
        .devname()
        .map_err(|e| log_device_error_errno!(&dev, e, "Failed to get device node"))?;
    if let Some(given) = argv.get(2).filter(|n| **n != node) {
        log_device_debug!(
            &dev,
            "Device node '{given}' is not owned by the device, it must be '{node}'."
        );
        return Err(Errno::EINVAL);
    }
    let mut args = VolArgs {
        fd: 0,
        name: [0; 4088],
    };
    if node.len() >= args.name.len() {
        log_device_debug!(
            &dev,
            "Device name too long for BTRFS_IOC_DEVICES_READY call: {node}"
        );
        return Err(Errno::EINVAL);
    }
    args.name[..node.len()].copy_from_slice(node.as_bytes());

    if event.event_mode != EventMode::UdevWorker {
        log_device_debug!(
            &dev,
            "Running in test mode, skipping execution of 'btrfs' builtin command."
        );
        return Ok(());
    }

    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = match open("/dev/btrfs-control", flags, Mode::empty()) {
        // Without the driver we are not ready. An initrd may lack it, and the device be triggered again on the host.
        Err(e) if errno_is_device_absent_or_empty(e) => {
            let _ = udev_builtin_add_property(event, "ID_BTRFS_READY", Some("0"));
            return Ok(());
        }
        r => {
            r.map_err(|e| log_device_debug_errno!(&dev, e, "Failed to open /dev/btrfs-control"))?
        }
    };
    // SAFETY: the structure is the one of the ioctl and outlives the call.
    let r = unsafe { btrfs_ioc_devices_ready(fd.as_raw_fd(), &raw mut args) }
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to call BTRFS_IOC_DEVICES_READY"))?;
    let _ = udev_builtin_add_property(event, "ID_BTRFS_READY", Some(one_zero(r == 0)));
    Ok(())
}

pub const UDEV_BUILTIN_BTRFS: UdevBuiltin = UdevBuiltin {
    name: "btrfs",
    cmd: builtin_btrfs,
    help: "btrfs volume management",
    init: None,
    exit: None,
    should_reload: None,
    run_once: false,
};
