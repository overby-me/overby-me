//! `src/shared/reread-partition-table.c`: makes the kernel take over a changed partition table.
//!
//! BLKRRPART fails as soon as a single partition is in use. So if the partition table is a GPT, only the partitions
//! that changed are touched.

use std::collections::HashSet;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::OFlag;
use sd_basic::fd_util::fd_reopen;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_blkid::{Partition, PartitionFlags, Probe};
use sd_device::{Device, DeviceAction, log_device_debug, log_device_debug_errno};

use crate::blockdev_util::{
    BlockDeviceLookupFlags, block_device_add_partition, block_device_new_from_fd,
    block_device_remove_partition, block_device_resize_partition, blockdev_partscan_enabled,
    partition_enumerator_new, partition_node_of,
};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RereadPartitionTableFlags: u32 {
        /// Cause a "change" uevent also for partitions that stay as they are.
        const FORCE_UEVENT = 1 << 0;
        /// Take a BSD lock on the device.
        const BSD_LOCK = 1 << 1;
    }
}

nix::ioctl_none_bad!(blkrrpart, nix::request_code_none!(0x12, 95));

fn trigger_change(d: &Device) -> Result {
    d.trigger(DeviceAction::Change)
        .map_err(|e| log_device_debug_errno!(d, e, "Failed to trigger 'change' uevent, proceeding"))
}

fn trigger_partitions(dev: &Device, blkrrpart_success: bool) -> Result {
    let mut e = partition_enumerator_new(dev).map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to initialize partition enumerator")
    })?;
    let partitions = e.devices();
    // The kernel sent events for all of them.
    if blkrrpart_success && !partitions.is_empty() {
        return Ok(());
    }
    std::iter::once(dev)
        .chain(&partitions)
        .map(trigger_change)
        .fold(Ok(()), Result::and)
}

fn fallback_ioctl(d: &Device, fd: BorrowedFd, flags: RereadPartitionTableFlags) -> Result {
    // SAFETY: takes no argument.
    let r = unsafe { blkrrpart(fd.as_raw_fd()) }.map(drop);
    match r {
        Err(e) => {
            log_device_debug_errno!(d, e, "Failed to reread partition table via BLKRRPART");
        }
        Ok(()) => log_device_debug!(d, "Successfully reread partition table via BLKRRPART."),
    }
    if flags.contains(RereadPartitionTableFlags::FORCE_UEVENT) {
        return r.and(trigger_partitions(d, r.is_ok()));
    }
    r
}

/// Makes the kernel's partition the same as the one in the table. `changed` is set if there was a uevent for the disk.
fn process_partition(
    d: &Device,
    node: &str,
    fd: BorrowedFd,
    p: &Partition,
    flags: RereadPartitionTableFlags,
    changed: &mut bool,
) -> Result {
    let nr = p.partno;
    let partno = u32::try_from(nr).or(Err(Errno::ERANGE))?;
    log_device_debug!(d, "Processing partition {nr}...");
    let (start, size) = (
        p.start.checked_mul(512).ok_or(Errno::ERANGE)?,
        p.size.checked_mul(512).ok_or(Errno::ERANGE)?,
    );
    let subnode = partition_node_of(node, partno).map_err(|e| {
        log_device_debug_errno!(d, e, "Failed to determine partition node {nr} for '{node}'")
    })?;

    match Device::new_from_devname(&subnode) {
        Err(Errno::ENODEV) => {}
        Err(e) => {
            return Err(log_device_debug_errno!(
                d,
                e,
                "Failed to acquire device '{subnode}'"
            ));
        }
        Ok(partition) => {
            let get = |what: &str| {
                partition.sysattr_u64(what).map_err(|e| {
                    log_device_debug_errno!(
                        &partition,
                        e,
                        "Failed to get {what} of kernel partition device '{subnode}'"
                    )
                })
            };
            let (start_kernel, size_kernel) = (get("start")?, get("size")?);

            if (start_kernel, size_kernel) == (p.start, p.size) {
                log_device_debug!(
                    &partition,
                    "Kernel partition device '{subnode}' already matches partition table, not modifying."
                );
                if flags.contains(RereadPartitionTableFlags::FORCE_UEVENT) {
                    // First for the disk, then for its partitions.
                    if !*changed {
                        d.trigger(DeviceAction::Change).map_err(|e| {
                            log_device_debug_errno!(
                                d,
                                e,
                                "Failed to issue 'change' uevent on device '{node}'"
                            )
                        })?;
                        log_device_debug!(
                            d,
                            "Successfully issued 'change' uevent on device '{node}'."
                        );
                        *changed = true;
                    }
                    partition.trigger(DeviceAction::Change).map_err(|e| {
                        log_device_debug_errno!(
                            &partition,
                            e,
                            "Failed to issue 'change' uevent on partition '{subnode}'"
                        )
                    })?;
                    log_device_debug!(
                        &partition,
                        "Successfully issued 'change' uevent on partition '{subnode}'."
                    );
                }
                return Ok(());
            }

            if start_kernel == p.start {
                log_device_debug!(&partition, "Resizing partition {nr}...");
                block_device_resize_partition(fd, nr, start, size).map_err(|e| {
                    log_device_debug_errno!(
                        &partition,
                        e,
                        "Failed to resize kernel partition device '{subnode}' to partition table values"
                    )
                })?;
                log_device_debug!(
                    &partition,
                    "Successfully resized kernel partition device '{subnode}' to match partition table."
                );
                *changed = true;
                return Ok(());
            }

            // The start of a partition cannot be changed.
            log_device_debug!(&partition, "Removing and recreating partition {nr}...");
            drop(partition);
            block_device_remove_partition(fd, nr).map_err(|e| {
                log_device_debug_errno!(
                    d,
                    e,
                    "Failed to remove kernel partition device '{subnode}' in order to recreate it"
                )
            })?;
            log_device_debug!(
                d,
                "Successfully removed kernel partition device '{subnode}' in order to recreate it."
            );
        }
    }

    log_device_debug!(d, "Adding partition {nr}...");
    block_device_add_partition(fd, nr, start, size).map_err(|e| {
        log_device_debug_errno!(
            d,
            e,
            "Failed to add kernel partition device {nr} to partition table values"
        )
    })?;
    log_device_debug!(
        d,
        "Successfully added kernel partition device {nr} to match partition table."
    );
    *changed = true;
    Ok(())
}

/// Removes the partitions that are not in the partition table.
fn remove_partitions(
    d: &Device,
    fd: BorrowedFd,
    known: Vec<Device>,
    partnos: &HashSet<u32>,
    changed: &mut bool,
) -> Result {
    let mut ret = Ok(());
    for partition in known {
        let devname = partition.devname().map_err(|e| {
            log_device_debug_errno!(&partition, e, "Failed to get name of partition")
        })?;
        let nr = partition.property_uint("PARTN").map_err(|e| {
            log_device_debug_errno!(&partition, e, "Failed to read partition number property")
        })?;
        if partnos.contains(&nr) {
            log_device_debug!(
                &partition,
                "Found kernel partition device {nr} in partition table, leaving around."
            );
            continue;
        }
        log_device_debug!(
            &partition,
            "Kernel knows partition {nr} which we didn't find, removing."
        );
        match block_device_remove_partition(fd, nr as i32) {
            Err(e) => {
                ret = ret.and(Err(log_device_debug_errno!(
                    d,
                    e,
                    "Failed to remove kernel partition device '{devname}' that vanished from partition table"
                )));
            }
            Ok(()) => {
                log_device_debug!(d, "Removed partition {nr} from kernel.");
                *changed = true;
            }
        }
    }
    ret
}

fn reread_partition_table_full(
    dev: &Device,
    fd: BorrowedFd,
    flags: RereadPartitionTableFlags,
) -> Result {
    let force_uevent = flags.contains(RereadPartitionTableFlags::FORCE_UEVENT);
    let p = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get block device name"))?;

    let mut _lock = None;
    if flags.contains(RereadPartitionTableFlags::BSD_LOCK) {
        let lock_fd =
            fd_reopen(fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY).map_err(|e| {
                log_device_debug_errno!(dev, e, "Failed to open lock fd for block device '{p}'")
            })?;
        // SAFETY: takes no pointers.
        let r = Errno::result(unsafe {
            libc::flock(lock_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
        });
        if let Err(e) = r {
            log_device_debug_errno!(dev, e, "Failed to take BSD lock on block device '{p}'");
            if e == Errno::EAGAIN && force_uevent {
                log_device_debug!(
                    dev,
                    "Giving up rereading partition table of '{p}'. Triggering change events for the device and its partitions."
                );
                let _ = trigger_partitions(dev, false);
            }
            return Err(e);
        }
        _lock = Some(lock_fd);
    }

    let has_partscan = blockdev_partscan_enabled(dev).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to test if block device '{p}' knows partition scanning"
        )
    })?;
    if !has_partscan {
        if force_uevent {
            return trigger_change(dev);
        }
        log_device_debug!(
            dev,
            "Block device '{p}' does not support partition scanning."
        );
        return Err(Errno::ENOTTY);
    }

    let mut b = Probe::new(fd, 0, 0)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to open block device '{p}'"))?;
    b.enable_partitions(true);
    b.set_partition_flags(PartitionFlags::ENTRY_DETAILS);
    match b.do_safeprobe() {
        Ok(true) => {}
        Ok(false) | Err(Errno::EUCLEAN) => {
            log_device_debug!(
                dev,
                "Didn't find partition table on block device '{p}', falling back to BLKRRPART."
            );
            return fallback_ioctl(dev, fd, flags);
        }
        Err(e) => {
            return Err(log_device_debug_errno!(
                dev,
                e,
                "Unable to probe for partition table of '{p}'"
            ));
        }
    }
    if b.lookup_value("PTTYPE") != Some(b"gpt") {
        log_device_debug!(
            dev,
            "Didn't find a GPT partition table on '{p}', falling back to BLKRRPART."
        );
        return fallback_ioctl(dev, fd, flags);
    }
    let table = b
        .partitions()
        .and_then(|table| table.ok_or(Errno::EIO))
        .map_err(|e| log_device_debug_errno!(dev, e, "Unable to read partition table of '{p}'"))?;

    let known = partition_enumerator_new(dev)
        .map_err(|e| {
            log_device_debug_errno!(dev, e, "Failed to enumerate kernel partition devices")
        })?
        .devices();

    log_device_debug!(dev, "Updating/adding kernel partition devices...");
    let mut changed = false;
    table
        .partitions
        .iter()
        .map(|partition| process_partition(dev, &p, fd, partition, flags, &mut changed))
        .fold(Ok(()), Result::and)?;

    // Only if everything else worked.
    log_device_debug!(dev, "Removing old kernel partition devices...");
    let partnos = table.partitions.iter().map(|p| p.partno.cast_unsigned());
    let partnos = partnos.collect();
    remove_partitions(dev, fd, known, &partnos, &mut changed)?;

    if !changed && force_uevent {
        dev.trigger(DeviceAction::Change).map_err(|e| {
            log_device_debug_errno!(dev, e, "Failed to issue 'change' uevent on device '{p}'")
        })?;
    }
    Ok(())
}

pub fn reread_partition_table(dev: &Device, flags: RereadPartitionTableFlags) -> Result {
    let fd = dev
        .open(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY)
        .map_err(|e| log_debug_errno!(e, "Failed to open block device"))?;
    reread_partition_table_full(dev, fd.as_fd(), flags)
}

pub fn reread_partition_table_fd(fd: BorrowedFd, flags: RereadPartitionTableFlags) -> Result {
    let dev = block_device_new_from_fd(fd, BlockDeviceLookupFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to get block device object"))?;
    reread_partition_table_full(&dev, fd, flags)
}
