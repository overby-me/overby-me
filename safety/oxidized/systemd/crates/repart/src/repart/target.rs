//! Where the contents of a partition are written to: a loop device or partition block device if we
//! may have one, else a temporary file that is copied into the disk afterwards.

use super::types::*;
use crate::arguments::arg;
use nix::errno::Errno as E;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{Whence, fsync, ftruncate, lseek};
use sd_basic::chattr_util::{FS_NOCOW_FL, chattr_fd, read_attr_fd};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::errno::{errno_is_ioctl_not_supported, errno_is_not_supported, errno_is_privilege};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::var_tmp_dir;
use sd_basic::tmpfile_util::mkostemp_safe;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno_field, log_error_errno, log_info, log_warning_errno,
};
use sd_dissect::blockdev_util::{
    block_device_add_partition, block_device_remove_partition, block_device_resize_partition,
    blockdev_partscan_enabled_fd,
};
use sd_dissect::fdisk_util::fdisk_partname;
use sd_dissect::loop_util::{
    LoopDevice, loop_device_make, loop_device_refresh_size, loop_device_sync,
};
use sd_shared::cryptsetup_util::{CRYPT_DEACTIVATE_FORCE, CryptDevice};
use sd_shared::log_error_synthetic;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

/// An open dm-crypt device on top of a target.
pub struct DecryptedPartitionTarget {
    pub fd: Option<OwnedFd>,
    pub dm_name: String,
    pub volume: String,
    pub keep: bool,
    pub device: CryptDevice,
}

impl Drop for DecryptedPartitionTarget {
    fn drop(&mut self) {
        self.fd = None;
        if self.keep {
            log_debug!("Keeping encrypted device '{}' open.", self.dm_name);
            return;
        }
        // udev or so might access our block device in the background, hence force the detaching. We
        // synced before, hence this should be safe.
        if let Err(e) = self
            .device
            .deactivate_by_name(&self.dm_name, CRYPT_DEACTIVATE_FORCE)
        {
            log_warning_errno!(e, "Failed to deactivate LUKS device, ignoring");
        }
    }
}

/// A partition that was created with BLKPG. It is not removed again: if we succeed it is to stay, and
/// if not the rescan at the end removes it.
pub struct BlockPartition {
    pub fd: OwnedFd,
    pub nr: i32,
    pub offset: u64,
    pub size: u64,
    pub node: String,
}

/// With nothing set this is the place in the disk itself.
#[derive(Default)]
pub struct PartitionTarget {
    // First, as fields are dropped in this order.
    pub decrypted: Option<DecryptedPartitionTarget>,
    pub loop_: Option<Rc<LoopDevice>>,
    pub block_partition: Option<BlockPartition>,
    pub fd: Option<OwnedFd>,
    /// The temporary file.
    pub path: Option<String>,
}

impl Drop for PartitionTarget {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl PartitionTarget {
    /// `partition_target_path()`. Empty for a target that was requested without a path.
    pub fn path(&self) -> &str {
        if let Some(d) = &self.decrypted {
            &d.volume
        } else if let Some(l) = &self.loop_ {
            &l.node
        } else if let Some(b) = &self.block_partition {
            &b.node
        } else {
            self.path.as_deref().unwrap_or_default()
        }
    }

    pub fn is_block_device(&self) -> bool {
        self.loop_.is_some() || self.block_partition.is_some()
    }

    /// `partition_target_grow()`
    pub fn grow(&mut self, whole_fd: BorrowedFd, size: u64) -> Result {
        if let Some(l) = &self.loop_ {
            loop_device_refresh_size(l, u64::MAX, size)
                .map_err(|e| log_error_errno!(e, "Failed to refresh loopback device size"))?;
        } else if let Some(b) = &mut self.block_partition {
            block_device_resize_partition(whole_fd, b.nr, b.offset, size)
                .map_err(|e| log_error_errno!(e, "Failed to resize partition {}", b.nr))?;
            b.size = size;
        } else if let Some(fd) = &self.fd {
            ftruncate(fd, size as i64).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to grow '{}' to {} by truncation",
                    self.path.as_deref().unwrap_or("n/a"),
                    format_bytes(size)
                )
            })?;
        }
        Ok(())
    }
}

impl Context {
    /// `partition_target_fd()`
    pub fn target_fd<'a>(&'a self, t: &'a PartitionTarget) -> BorrowedFd<'a> {
        if let Some(fd) = t.decrypted.as_ref().and_then(|d| d.fd.as_ref()) {
            fd.as_fd()
        } else if let Some(l) = &t.loop_ {
            l.fd()
        } else if let Some(b) = &t.block_partition {
            b.fd.as_fd()
        } else if let Some(fd) = &t.fd {
            fd.as_fd()
        } else {
            self.fdisk().get_devfd()
        }
    }

    pub fn prepare_temporary_file(&self, t: &mut PartitionTarget, size: u64) -> Result {
        let vt = var_tmp_dir()
            .map_err(|e| log_error_errno!(e, "Could not determine temporary directory"))?;
        let (fd, temp) = mkostemp_safe(&format!("{vt}/repart-XXXXXX"))
            .map_err(|e| log_error_errno!(e, "Failed to create temporary file"))?;
        // From here on it gets removed.
        let temp = t.path.insert(temp).clone();

        if let Some(c) = &self.fdisk_context {
            let attrs = match read_attr_fd(c.get_devfd()) {
                Ok(attrs) => attrs,
                Err(e) => {
                    if !errno_is_not_supported(e) {
                        log_warning_errno!(
                            e,
                            "Failed to read file attributes of {}, ignoring",
                            self.node()
                        );
                    }
                    0
                }
            };
            if attrs & FS_NOCOW_FL != 0
                && let Err(e) = chattr_fd(fd.as_fd(), FS_NOCOW_FL, FS_NOCOW_FL)
                && !errno_is_ioctl_not_supported(e)
            {
                return Err(log_error_errno!(
                    e,
                    "Failed to disable copy-on-write on {temp}"
                ));
            }
        }

        ftruncate(&fd, size as i64).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to truncate temporary file to {}",
                format_bytes(size)
            )
        })?;
        t.fd = Some(fd);
        Ok(())
    }

    fn block_partition_new(&mut self, id: PartitionId, size: u64) -> Result<BlockPartition> {
        let p = &self.partitions[id];
        // BLKPG takes int for partition numbers.
        let Some(nr) = i32::try_from(p.partno).ok().and_then(|n| n.checked_add(1)) else {
            return Err(log_error_synthetic!(
                Errno::ERANGE,
                "Partition number {} is too large for blkpg.",
                p.partno
            ));
        };
        let offset = p.offset;
        let node = fdisk_partname(self.node(), nr as usize)?;
        let align = |v: u64| {
            if v == 0 {
                0
            } else {
                1u64 << v.trailing_zeros()
            }
        };
        log_debug!(
            "Adding partition '{node}' (nr={nr}, offset={offset} [align={}], size={size} [align={}])",
            align(offset),
            align(size)
        );
        block_device_add_partition(self.fdisk().get_devfd(), nr, offset, size)
            .map_err(|e| log_error_errno!(e, "Failed to create new partition '{node}'"))?;
        self.needs_rescan = true;

        // No need to flock for udev, the whole disk is locked already.
        let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        let fd = open(node.as_str(), flags, Mode::empty()).map_err(|e| {
            if let Err(q) = block_device_remove_partition(self.fdisk().get_devfd(), nr) {
                log_warning_errno!(
                    q,
                    "Error while removing block device partition '{node}', ignoring"
                );
            }
            log_error_errno!(e, "Failed to open new partition '{node}'")
        })?;
        Ok(BlockPartition {
            fd,
            nr,
            offset,
            size,
            node,
        })
    }

    pub fn partition_target_prepare(
        &mut self,
        id: PartitionId,
        size: u64,
        need_path: bool,
    ) -> Result<PartitionTarget> {
        let (offset, partno) = (self.partitions[id].offset, self.partitions[id].partno);
        let mut t = PartitionTarget::default();

        if !need_path {
            self.seek_to_partition(offset)?;
            return Ok(t);
        }

        if arg().offline != Some(true) {
            let partscan = blockdev_partscan_enabled_fd(self.fdisk().get_devfd());
            if partscan == Ok(true) {
                t.block_partition = Some(self.block_partition_new(id, size)?);
                return Ok(t);
            }
            if let Err(e) = partscan
                && e != Errno::ENOTBLK
            {
                log_warning_errno!(
                    e,
                    "Could not detect whether the device can be partitioned, assuming it cannot be"
                );
            }

            // Loopback block devices are not only useful to turn regular files into block devices,
            // but also to cut out sections of block devices into new block devices.
            match loop_device_make(
                self.fdisk().get_devfd(),
                Some(OFlag::O_RDWR),
                offset,
                size,
                self.sector_size as u32,
                0,
                libc::LOCK_EX,
            ) {
                Ok(d) => {
                    t.loop_ = Some(d);
                    return Ok(t);
                }
                Err(e)
                    if arg().offline == Some(false)
                        || !(e == Errno::ENOENT || errno_is_privilege(e)) =>
                {
                    return Err(log_error_errno!(
                        e,
                        "Failed to make loopback device of future partition {partno}"
                    ));
                }
                Err(e) => {
                    log_debug_errno_field!(
                        e,
                        "No access to loop devices, falling back to a regular file"
                    );
                }
            }
        }

        // So this works in containers and without root privileges. File systems with reflinks can
        // take over the result without copying.
        self.prepare_temporary_file(&mut t, size)?;
        Ok(t)
    }

    fn seek_to_partition(&self, offset: u64) -> Result {
        lseek(self.fdisk().get_devfd(), offset as i64, Whence::SeekSet)
            .map(drop)
            .map_err(|e| log_error_errno!(e, "Failed to seek to partition offset"))
    }

    pub fn partition_target_sync(&self, id: PartitionId, t: &PartitionTarget) -> Result {
        let p = &self.partitions[id];
        log_info!("Syncing future partition {} contents to disk.", p.partno);

        if let Some(d) = &t.decrypted
            && let Some(fd) = &d.fd
        {
            fsync(fd)
                .map_err(|e| log_error_errno!(e, "Failed to sync changes to '{}'", d.volume))?;
        }

        if let Some(l) = &t.loop_ {
            loop_device_sync(l)
                .map_err(|e| log_error_errno!(e, "Failed to sync loopback device"))?;
        } else if let Some(b) = &t.block_partition {
            fsync(&b.fd).map_err(|e| log_error_errno!(e, "Failed to sync blkpg partition"))?;
        } else if let Some(fd) = &t.fd {
            self.seek_to_partition(p.offset)?;
            let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat temporary file"))?;
            let size = st.st_size as u64;
            if size > p.new_size {
                return Err(log_error_synthetic!(
                    Errno::ENOSPC,
                    "Partition {}'s contents ({}) don't fit in the partition ({}).",
                    p.partno,
                    format_bytes(size),
                    format_bytes(p.new_size)
                ));
            }
            copy_bytes(
                fd.as_fd(),
                self.fdisk().get_devfd(),
                u64::MAX,
                CopyFlags::HOLES | CopyFlags::FSYNC | CopyFlags::SEEK0_SOURCE,
            )
            .map_err(|e| log_error_errno!(e, "Failed to copy bytes to partition"))?;
        } else {
            fsync(self.fdisk().get_devfd())
                .map_err(|e| log_error_errno!(e, "Failed to sync changes"))?;
        }
        Ok(())
    }
}

/// Opens the volume, and locks it so that udev leaves it alone.
pub fn open_and_lock_volume(vol: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = open(vol, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open LUKS volume '{vol}'"))?;
    // SAFETY: plain system call on a descriptor of ours.
    E::result(unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX) })
        .map_err(|e| log_error_errno!(e, "Failed to lock '{vol}'"))?;
    Ok(fd)
}
