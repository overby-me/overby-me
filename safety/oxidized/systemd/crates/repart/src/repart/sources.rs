//! Finding and opening what new partitions are copied from: `CopyBlocks=`, `BlockDeviceReplace=`.

use super::types::*;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::blockdev_util::{
    block_get_whole_disk, btrfs_get_block_device_at, btrfs_get_block_device_at_full,
    get_block_device,
};
use sd_basic::btrfs_util::btrfs_log_dev_root;
use sd_basic::chase::{ChaseFlags, chase, chase_and_open};
use sd_basic::devnum_util::{format_devnum, parse_devnum};
use sd_basic::errno::{errno_is_device_absent, errno_of};
use sd_basic::fd_util::{AT_FDCWD, fd_get_path};
use sd_basic::fileio::read_one_line_file;
use sd_basic::filesystems::BTRFS_SUPER_MAGIC;
use sd_basic::fs_util::xopenat;
use sd_basic::gpt::{
    GptPartitionType, PartitionDesignator as D, partition_designator_is_verity_hash,
    partition_designator_is_verity_sig,
};
use sd_basic::id128::Id128;
use sd_basic::log::LOG_ERR;
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::stat_util::{fd_is_fs_type, fd_verify_block};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno};
use sd_device::Device;
use sd_device::device_open_from_devnum;
use sd_dissect::blockdev_util::blockdev_get_device_size;
use sd_dissect::libblkid::{BLKID_PARTS_ENTRY_DETAILS, BlkidProbe};
use sd_shared::log_error_synthetic;
use std::os::fd::{AsFd, OwnedFd};

type Dev = libc::dev_t;

/// `CopyBlocks=auto` must not be a way out of `--root=` and `--image=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restrict {
    /// `--root=`: no access to devices at all.
    Everything,
    /// `--image=`: only to the loop device that we set up, and its partitions.
    To(Dev),
    /// Neither.
    Nothing,
}

const READ_BLOCK: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NONBLOCK);

/// Whether the partition has the type, and is on a device that we may look at. The former matters if
/// there is a Verity volume on top of two partitions, of which we need the right one.
fn resolve_copy_blocks_auto_candidate(
    partition_devno: Dev,
    partition_type: &GptPartitionType,
    restrict: Restrict,
) -> Result<Option<Id128>> {
    let name = format_devnum(partition_devno);
    let whole_devno = block_get_whole_disk(partition_devno).map_err(|e| {
        log_error_errno!(
            e,
            "Unable to determine containing block device of partition {name}"
        )
    })?;
    if let Restrict::To(devno) = restrict
        && devno != whole_devno
    {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Partition {name} is located outside of block device {}, refusing.",
            format_devnum(devno)
        ));
    }

    let (fd, p) = device_open_from_devnum(libc::S_IFBLK, whole_devno, READ_BLOCK).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to open block device {}",
            format_devnum(whole_devno)
        )
    })?;
    let b = BlkidProbe::new(LOG_ERR)?;
    b.set_device(fd.as_fd(), 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to open block device '{p}'"))?;
    let _ = b.enable_partitions(true);
    let _ = b.set_partitions_flags(BLKID_PARTS_ENTRY_DETAILS);
    match b.do_safeprobe() {
        Ok(true) => {}
        Ok(false) | Err(Errno::EUCLEAN) => {
            log_debug!("Didn't find partition table on block device '{p}'.");
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Unable to probe for partition table of '{p}'"
            ));
        }
    }
    if b.lookup_value(c"PTTYPE").as_deref() != Some("gpt") {
        log_debug!("Didn't find a GPT partition table on '{p}'.");
        return Ok(None);
    }

    let Some(pp) = b
        .partition_by_devnum(partition_devno)
        .map_err(|e| log_error_errno!(e, "Unable read partition table of '{p}'"))?
    else {
        log_debug!("Partition {name} has no matching partition table entry on '{p}'.");
        return Ok(None);
    };
    let type_id = match pp.type_id {
        Ok(id) => id,
        Err(e) => {
            log_debug_errno!(e, "Failed to read partition type UUID of partition {name}");
            return Ok(None);
        }
    };
    if type_id != partition_type.uuid {
        log_debug!(
            "Partition {name} has non-matching partition type {type_id} (needed: {}), ignoring.",
            partition_type.uuid
        );
        return Ok(None);
    }
    match pp.uuid {
        Ok(u) => {
            log_debug!("Automatically found partition {name} of right type {type_id}.");
            Ok(Some(u))
        }
        Err(Errno::ENXIO) => {
            log_debug_errno_field!(Errno::ENXIO, "Partition {name} has no UUID.");
            Ok(None)
        }
        Err(e) => {
            log_debug_errno!(e, "Failed to read partition UUID of {name}");
            Ok(None)
        }
    }
}

/// From a data partition to the one with its hashes or signature, by what udev knows about it.
fn resolve_copy_blocks_auto_candidate_harder(
    start_devno: Dev,
    partition_type: &GptPartitionType,
    restrict: Restrict,
) -> Result<Option<(Dev, Id128)>> {
    let property = match partition_type.designator {
        Some(d) if partition_designator_is_verity_hash(d) => "ID_DISSECT_PART_VERITY_DEVICE",
        Some(d) if partition_designator_is_verity_sig(d) => "ID_DISSECT_PART_VERITY_SIG_DEVICE",
        _ => return Ok(None),
    };
    let name = format_devnum(start_devno);
    let d = Device::new_from_devnum('b', start_devno)
        .map_err(|e| log_error_errno!(e, "Failed to allocate device object for {name}"))?;
    let node = match d.property_value(property) {
        Ok(node) => node,
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "Property {property} not set on {name}, skipping."
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to read property {property} from device {name}"
            ));
        }
    };
    let nd = match Device::new_from_devname(&node) {
        Ok(nd) => nd,
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(
                e,
                "Device {node} referenced in {property} property not found, skipping"
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to allocate device object for '{node}'"
            ));
        }
    };
    if !nd
        .in_subsystem(&["block"])
        .map_err(|e| log_error_errno!(e, "Failed to determine if '{node}' is a block device"))?
    {
        log_debug!(
            "Device referenced by {property} property of {node} does not refer to block device, refusing."
        );
        return Ok(None);
    }
    let found = nd
        .devnum()
        .map_err(|e| log_error_errno!(e, "Failed to get device number for '{node}'"))?;
    let uuid = resolve_copy_blocks_auto_candidate(found, partition_type, restrict)?;
    Ok(uuid.map(|u| (found, u)))
}

/// `ENOENT` unless there is a file system with a block device of its own.
fn find_backing_devno(path: &str, root: Option<&str>) -> Result<Dev> {
    let resolved = chase(path, root, ChaseFlags::PREFIX_ROOT)?.path;
    if !path_is_mount_point(&resolved)? {
        return Err(Errno::ENOENT);
    }
    get_block_device(&resolved)?.ok_or(Errno::ENOENT)
}

/// The partition of the running system that has the type, which is looked for where it is mounted.
fn resolve_copy_blocks_auto(
    type_: &GptPartitionType,
    root: Option<&str>,
    restrict: Restrict,
) -> Result<(Dev, Id128)> {
    if restrict == Restrict::Everything {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Automatic discovery of backing block devices not permitted in --root= mode, refusing."
        ));
    }

    let designator = type_.designator.map_or("n/a", D::as_str);
    let (try1, try2) = match type_.designator {
        Some(D::Root | D::RootVerity | D::RootVeritySig) => ("/", None),
        Some(D::Usr | D::UsrVerity | D::UsrVeritySig) => ("/usr/", None),
        Some(D::Esp) => ("/efi/", Some("/boot/")),
        Some(D::Xbootldr) => ("/boot/", None),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Partition type {designator} not supported from automatic source block device discovery."
            ));
        }
    };
    let mut r = find_backing_devno(try1, root);
    if r == Err(Errno::ENOENT)
        && let Some(try2) = try2
    {
        r = find_backing_devno(try2, root);
    }
    let devno = r.map_err(|e| {
        log_error_errno!(
            e,
            "Failed to resolve automatic CopyBlocks= path for partition type {designator}, sorry"
        )
    })?;

    // A device mapper volume has the partitions it consists of as slaves.
    let mut found: Option<(Dev, Id128)> = None;
    let p = format!("/sys/dev/block/{}/slaves", format_devnum(devno));
    match std::fs::read_dir(&p) {
        Err(e) if errno_of(&e) == Errno::ENOENT => {
            found = resolve_copy_blocks_auto_candidate(devno, type_, restrict)?.map(|u| (devno, u));
        }
        Err(e) => return Err(log_error_errno!(errno_of(&e), "Failed to open {p}")),
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|e| {
                    log_error_errno!(errno_of(&e), "Failed to read directory '{p}'")
                })?;
                if !entry.file_type().is_ok_and(|t| t.is_symlink()) {
                    continue;
                }
                let q = format!("{p}/{}/dev", entry.file_name().to_string_lossy());
                let t = read_one_line_file(&q)
                    .map_err(|e| log_error_errno!(e, "Failed to read {q}"))?;
                let sl = match parse_devnum(&t) {
                    Ok(sl) => sl,
                    Err(e) => {
                        log_debug_errno!(e, "Failed to parse {q}, ignoring");
                        continue;
                    }
                };
                if libc::major(sl) == 0 {
                    log_debug!("Device backing {q} is special, ignoring.");
                    continue;
                }

                if let Some(u) = resolve_copy_blocks_auto_candidate(sl, type_, restrict)? {
                    if found.is_some_and(|(f, _)| f != sl) {
                        return Err(log_error_synthetic!(
                            Errno::ENOTUNIQ,
                            "Multiple matching partitions found for partition type {designator}, refusing."
                        ));
                    }
                    found = Some((sl, u));
                }
                if let Some((dev, u)) =
                    resolve_copy_blocks_auto_candidate_harder(sl, type_, restrict)?
                {
                    if found.is_some_and(|(f, _)| f != dev) {
                        return Err(log_error_synthetic!(
                            Errno::ENOTUNIQ,
                            "Multiple matching partitions found, refusing."
                        ));
                    }
                    found = Some((dev, u));
                }
            }
        }
    }
    found.ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENXIO,
            "Unable to automatically discover suitable partition to copy blocks from for partition type {designator}."
        )
    })
}

/// An opened source of blocks, `u64::MAX` for the size of a character device.
fn finish_source(fd: OwnedFd, opened: &str) -> Result<(OwnedFd, u64)> {
    let mut fd = fd;
    let mut st =
        fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat block copy file '{opened}'"))?;

    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        // Stands for the block device that it is on
        let devt = if libc::major(st.st_dev) != 0 {
            st.st_dev
        } else {
            match btrfs_get_block_device_at(fd.as_fd(), "") {
                Ok(devt) => devt.unwrap_or(0),
                Err(Errno::EUCLEAN) => {
                    return Err(btrfs_log_dev_root(LOG_ERR, Errno::EUCLEAN, opened));
                }
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Unable to determine backing block device of '{opened}'"
                    ));
                }
            }
        };
        let (device, bdev) = device_open_from_devnum(libc::S_IFBLK, devt, READ_BLOCK)
            .map_err(|e| log_error_errno!(e, "Failed to open block device backing '{opened}'"))?;
        fd = device;
        st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat block device '{bdev}'"))?;
    }

    let size = match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => st.st_size as u64,
        libc::S_IFBLK => blockdev_get_device_size(fd.as_fd()).map_err(|e| {
            log_error_errno!(e, "Failed to determine size of block device to copy from")
        })?,
        libc::S_IFCHR => return Ok((fd, u64::MAX)),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Specified path to copy blocks from '{opened}' is not a regular file, block device or directory, refusing."
            ));
        }
    };
    if size == 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "File to copy bytes from '{opened}' has zero size, refusing."
        ));
    }
    if !size.is_multiple_of(512) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "File to copy bytes from '{opened}' has size that is not multiple of 512, refusing."
        ));
    }
    Ok((fd, size))
}

impl Context {
    pub fn context_open_copy_block_paths(&mut self, restrict: Restrict) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            // Never copy over partitions that already exist
            if p.copy_blocks_fd.is_some() || p.exists() {
                continue;
            }

            let root = p.copy_blocks_root.as_deref();
            let (source_fd, opened, uuid) = if let Some(path) = &p.copy_blocks_path {
                let fd = chase_and_open(path, root, ChaseFlags::PREFIX_ROOT, READ_BLOCK)
                    .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
                let opened = fd_get_path(fd.as_fd()).unwrap_or_else(|_| path.clone());
                let st = fstat(&fd).map_err(|e| {
                    log_error_errno!(e, "Failed to stat block copy file '{opened}'")
                })?;
                if st.st_mode & libc::S_IFMT != libc::S_IFREG && restrict != Restrict::Nothing {
                    return Err(log_error_synthetic!(
                        Errno::EPERM,
                        "Copying from block device node is not permitted in --image=/--root= mode, refusing."
                    ));
                }
                (fd, opened, Id128::NULL)
            } else if p.copy_blocks_auto {
                let (devno, uuid) = resolve_copy_blocks_auto(&p.type_, root, restrict)?;
                let (fd, opened) = device_open_from_devnum(libc::S_IFBLK, devno, READ_BLOCK)
                    .map_err(|e| {
                        log_error_errno!(
                            e,
                            "Failed to open automatically determined source block copy device {}",
                            format_devnum(devno)
                        )
                    })?;
                (fd, opened, uuid)
            } else {
                continue;
            };

            self.context_notify(
                ProgressPhase::OpeningCopyBlockSources,
                p.definition_path.as_deref(),
                None,
            );
            let (fd, size) = finish_source(source_fd, &opened)?;

            let p = &mut self.partitions[id];
            p.copy_blocks_fd = Some(fd);
            p.copy_blocks_size = size;
            p.copy_blocks_path = Some(opened);
            // Of an existing partition the UUID gets copied as well, unless one is configured.
            if !p.new_uuid_is_set && !uuid.is_null() {
                p.new_uuid = uuid;
                p.new_uuid_is_set = true;
            }
        }
        Ok(())
    }

    pub fn context_open_btrfs_filesystems(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            let Some(path) = &p.block_device_replace else {
                continue;
            };
            if p.dropped || p.exists() || self.partition_defer(p) {
                continue;
            }
            self.context_notify(
                ProgressPhase::OpeningBlockDeviceReplaceSources,
                p.definition_path.as_deref(),
                None,
            );

            let mountpoint_fd =
                xopenat(AT_FDCWD, path, READ_BLOCK | OFlag::O_NOCTTY).map_err(|e| {
                    log_error_errno!(e, "Failed to open mountpoint {path} for btrfs filesystem")
                })?;
            if !fd_is_fs_type(mountpoint_fd.as_fd(), BTRFS_SUPER_MAGIC).map_err(|e| {
                log_error_errno!(e, "Failed to check filesystem for mountpoint {path}")
            })? {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Mountpoint {path} is not a btrfs filesystem"
                ));
            }
            let Some(device) =
                btrfs_get_block_device_at_full(mountpoint_fd.as_fd(), "").map_err(|e| {
                    log_error_errno!(e, "Failed to find device id for btrfs filesystem")
                })?
            else {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Btrfs filesystem has multiple devices."
                ));
            };
            let source_path = device.path;

            // To be kept open, or it might be collected.
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
            let source_fd = open(source_path.as_str(), flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open source device {source_path}"))?;
            fd_verify_block(source_fd.as_fd())
                .map_err(|e| log_error_errno!(e, "Device {source_path} is not a block device"))?;
            let source_size = blockdev_get_device_size(source_fd.as_fd())
                .map_err(|e| log_error_errno!(e, "Failed to get device size {source_path}"))?;

            self.partitions[id].btrfs_replaced = Some(BtrfsReplacement {
                devid: device.devid,
                mountpoint_fd,
                _source_fd: source_fd,
                source_path,
                source_size,
                done: false,
            });
        }
        Ok(())
    }
}
