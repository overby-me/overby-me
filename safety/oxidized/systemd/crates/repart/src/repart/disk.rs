//! Finding the disk, making its file larger, and fitting the partitions into it.

use super::types::*;
use crate::arguments::arg;
use nix::errno::Errno as E;
use nix::fcntl::{FallocateFlags, OFlag, fallocate, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::ftruncate;
use sd_basic::blockdev_util::{
    block_get_originating, block_get_whole_disk, btrfs_get_block_device_at,
};
use sd_basic::btrfs_util::btrfs_log_dev_root;
use sd_basic::chase::{ChaseFlags, chase_and_open_full};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{XOpenFlags, readlink_malloc, xopenat_full};
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_full,
    log_info,
};
use sd_device::devname_from_devnum;
use sd_dissect::blockdev_util::blockdev_get_device_size;
use sd_dissect::fdisk_util::FdiskContext;
use sd_dissect::loop_util::{LoopDevice, loop_device_refresh_size};
use sd_shared::log_error_synthetic;
use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

/// The disk that something is on, and a descriptor of it if there is one already. `ENODEV` if it is on
/// none.
pub fn acquire_root_devno(
    p: &str,
    root: Option<&str>,
    mode: OFlag,
) -> Result<(String, Option<OwnedFd>)> {
    let access = mode & OFlag::O_ACCMODE;
    let (found_path, mut fd) = chase_and_open_full(
        p,
        root,
        ChaseFlags::PREFIX_ROOT,
        (mode - OFlag::O_ACCMODE) | OFlag::O_RDONLY,
    )?;
    let st = fstat(&fd)?;
    let kind = st.st_mode & libc::S_IFMT;
    if matches!(kind, libc::S_IFREG | libc::S_IFBLK) && access != OFlag::O_RDONLY {
        fd = fd_reopen(fd.as_fd(), mode)?;
    }

    let mut devno = match kind {
        libc::S_IFREG => return Ok((found_path, Some(fd))),
        // We should not be able to leave the image that the root path constrains us to.
        libc::S_IFBLK if root.is_some() => return Err(Errno::EPERM),
        libc::S_IFBLK => st.st_rdev,
        libc::S_IFDIR if libc::major(st.st_dev) != 0 => st.st_dev,
        libc::S_IFDIR => match btrfs_get_block_device_at(fd.as_fd(), "") {
            Err(Errno::ENOTTY) => return Err(Errno::ENODEV),
            r => r?.unwrap_or(0),
        },
        _ => return Err(Errno::ENOTBLK),
    };
    let fd_devno = (kind == libc::S_IFBLK).then_some(devno);

    // From dm-crypt to the partition below it
    match block_get_originating(devno, false) {
        Ok(d) => devno = d,
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "Device '{p}' has no dm-crypt/dm-verity device, no need to look for underlying block device."
            );
        }
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to find underlying block device for '{p}', ignoring"
            );
        }
    }
    // From the partition to the disk
    match block_get_whole_disk(devno) {
        Ok(d) => devno = d,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to find whole disk block device for '{p}', ignoring"
            );
        }
    }
    let node = devname_from_devnum(libc::S_IFBLK, devno)
        .map_err(|e| log_debug_errno!(e, "Failed to determine canonical path for '{p}'"))?;

    // The descriptor can be used only if it still is the same device.
    if fd_devno != Some(devno) {
        return Ok((node, None));
    }
    let operation = if arg().dry_run {
        libc::LOCK_SH
    } else {
        libc::LOCK_EX
    };
    // SAFETY: plain system call on a descriptor of ours.
    E::result(unsafe { libc::flock(fd.as_raw_fd(), operation) })
        .map_err(|e| log_error_errno!(e, "Failed to lock device '{node}'"))?;
    Ok((node, Some(fd)))
}

/// For libfdisk opening the device and writing it again without changes suffices to have the partition
/// table take possession of the enlarged file.
fn resize_pt(fd: &OwnedFd, sector_size: u64) -> Result {
    let name = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let c = FdiskContext::new_at(fd.as_fd(), None, false, Some(sector_size as u32))
        .map_err(|e| log_error_errno!(e, "Failed to open device '{name}'"))?;
    if !c.has_label().map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether disk '{name}' has a disk label"
        )
    })? {
        log_debug!("Not resizing partition table, as there currently is none.");
        return Ok(());
    }
    c.write_disklabel()
        .map_err(|e| log_error_errno!(e, "Failed to write resized partition table"))?;
    log_info!("Resized partition table.");
    Ok(())
}

/// What the image needs, in bytes.
#[derive(Clone, Copy, Debug)]
pub struct AutoSize {
    pub current: u64,
    /// Of partitions that are not ours.
    pub foreign: u64,
    pub minimal: u64,
}

impl Context {
    pub fn find_root(&mut self) -> Result {
        let open_flags = OFlag::O_CLOEXEC
            | if self.dry_run {
                OFlag::O_RDONLY
            } else {
                OFlag::O_RDWR
            };
        if arg().node_none {
            return Ok(());
        }

        if let Some(node) = &arg().node {
            if self.empty == EmptyMode::Create {
                let xopen_flags = match arg().cow {
                    None => XOpenFlags::empty(),
                    Some(true) => XOpenFlags::COW,
                    Some(false) => XOpenFlags::NOCOW,
                };
                let flags = open_flags | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW;
                let fd = xopenat_full(AT_FDCWD, node, flags, xopen_flags, 0o666)
                    .map_err(|e| log_error_errno!(e, "Failed to create '{node}'"))?;
                self.node = Some(node.clone());
                self.node_is_our_file = true;
                self.backing_fd = Some(fd);
                return Ok(());
            }
            // Without the root directory: if configured explicitly it is relative to the host.
            return self.use_root(
                node,
                None,
                open_flags,
                "Failed to open file or determine backing device of",
            );
        }

        // If the root mount was replaced by some volatile file system, this links to the original one.
        match readlink_malloc("/run/systemd/volatile-root") {
            Ok(device) => {
                return self.use_root(
                    &device,
                    None,
                    open_flags,
                    "Failed to open file or determine backing device of",
                );
            }
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read symlink /run/systemd/volatile-root"
                ));
            }
        }

        // The latter for setups where / is a tmpfs and only /usr on a disk.
        let root = arg().root.as_deref();
        for p in ["/", "/usr"] {
            match acquire_root_devno(p, root, open_flags | OFlag::O_DIRECTORY) {
                Ok((node, fd)) => {
                    self.node = Some(node);
                    self.backing_fd = fd;
                    return Ok(());
                }
                Err(Errno::ENODEV) => {}
                Err(Errno::EUCLEAN) => {
                    return Err(btrfs_log_dev_root(LOG_ERR, Errno::EUCLEAN, p));
                }
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to determine backing device of {}{p}",
                        root.unwrap_or_default()
                    ));
                }
            }
        }
        Err(log_error_synthetic!(
            Errno::ENODEV,
            "Failed to discover root block device."
        ))
    }

    fn use_root(&mut self, p: &str, root: Option<&str>, flags: OFlag, message: &str) -> Result {
        let (node, fd) = acquire_root_devno(p, root, flags).map_err(|e| {
            if e == Errno::EUCLEAN {
                btrfs_log_dev_root(LOG_ERR, e, p)
            } else {
                log_error_errno!(e, "{message} {p}")
            }
        })?;
        self.node = Some(node);
        self.backing_fd = fd;
        Ok(())
    }

    /// Grows the file. If it is attached to a loop device of ours, `backing` has the file and the device.
    pub fn resize_backing_fd(&mut self, size: u64, backing: Option<(&str, &LoopDevice)>) -> Result {
        if size == u64::MAX {
            return Ok(());
        }
        let node = self.node().to_owned();
        if self.backing_fd.is_none() {
            // Just a reference to the file that can be passed around, hence read-only.
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
            self.backing_fd = Some(open(node.as_str(), flags, Mode::empty()).map_err(|e| {
                log_error_errno!(e, "Failed to open '{node}' in order to adjust size")
            })?);
        }
        let fd = self.backing_fd.as_ref().ok_or(Errno::EBADF)?;

        let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat '{node}'"))?;
        let is_block = st.st_mode & libc::S_IFMT == libc::S_IFBLK;
        let current_size = if is_block {
            if backing.is_none() {
                return Err(log_error_synthetic!(
                    Errno::EBADF,
                    "Cannot resize block device '{node}'."
                ));
            }
            blockdev_get_device_size(fd.as_fd()).map_err(|e| {
                log_error_errno!(e, "Failed to determine size of block device {node}")
            })?
        } else {
            stat_verify_regular(&st).map_err(|e| {
                log_error_errno!(
                    e,
                    "Specified path '{node}' is not a regular file or loopback block device, cannot resize"
                )
            })?;
            st.st_size as u64
        };
        if current_size >= size {
            log_info!(
                "File '{node}' already is of requested size or larger, not growing. ({} >= {})",
                format_bytes(current_size),
                format_bytes(size)
            );
            return Ok(());
        }

        let writable_fd = match backing.filter(|_| is_block) {
            // The loop device can't really be grown, but its file.
            Some((backing_file, _)) => {
                let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
                let fd = open(backing_file, flags, Mode::empty()).map_err(|e| {
                    log_error_errno!(e, "Failed to open backing file '{backing_file}'")
                })?;
                let st = fstat(&fd).map_err(|e| {
                    log_error_errno!(e, "Failed to stat() backing file '{backing_file}'")
                })?;
                stat_verify_regular(&st).map_err(|e| {
                    log_error_errno!(
                        e,
                        "Backing file '{backing_file}' of block device is not a regular file"
                    )
                })?;
                if st.st_size as u64 != current_size {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Size of backing file '{node}' of loopback block device '{backing_file}' don't match, refusing."
                    ));
                }
                fd
            }
            None => fd_reopen(fd.as_fd(), OFlag::O_WRONLY | OFlag::O_CLOEXEC).map_err(|e| {
                log_error_errno!(e, "Failed to reopen backing file '{node}' writable")
            })?,
        };

        let (from, to) = (format_bytes(current_size), format_bytes(size));
        let mut allocated = false;
        if !arg().discard {
            match fallocate(&writable_fd, FallocateFlags::empty(), 0, size as i64) {
                Ok(()) => {
                    allocated = true;
                    if current_size == 0 {
                        log_info!("Allocated {to} for '{node}'.");
                    } else {
                        log_info!("File '{node}' grown from {from} to {to} by allocation.");
                    }
                }
                Err(e) if errno_is_not_supported(e) => log_debug!(
                    "Backing file system does not support fallocate(), falling back to ftruncate()."
                ),
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to grow '{node}' from {from} to {to} by allocation"
                    ));
                }
            }
        }
        if !allocated {
            ftruncate(&writable_fd, size as i64).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to grow '{node}' from {from} to {to} by truncation"
                )
            })?;
            if current_size == 0 {
                log_info!("Sized '{node}' to {to}.");
            } else {
                log_info!("File '{node}' grown from {from} to {to} by truncation.");
            }
        }

        resize_pt(&writable_fd, self.sector_size)?;
        if let Some((_, device)) = backing {
            loop_device_refresh_size(device, u64::MAX, size)
                .map_err(|e| log_error_errno!(e, "Failed to update loop device size"))?;
        }
        Ok(())
    }

    pub fn determine_auto_size(&self, level: i32) -> Result<AutoSize> {
        // In front there are a protective MBR, the GPT header and a table of at least 16K. But fdisk
        // usually sets the first usable block to 1M, so we do that as well, which may be a bit more than
        // necessary. At the end there are another table and header.
        let mut minimal = round_up_size(U64_MB, self.grain_size) + 16 * U64_KB + self.sector_size;
        let mut current = if self.from_scratch { 0 } else { minimal };
        let mut foreign = 0;

        for &id in &self.order {
            let p = &self.partitions[id];
            if p.is_foreign() {
                foreign += p.current_size;
            }
            if p.exists() {
                current += p.current_size;
            }
            if p.dropped || self.suppressed(id) {
                continue;
            }
            minimal = minimal
                .checked_add(self.partition_min_size_with_padding(id))
                .ok_or_else(|| {
                    log_error_synthetic!(Errno::EOVERFLOW, "Image would grow too large, refusing.")
                })?;
        }

        if current != 0 {
            log_full!(
                level,
                "Automatically determined minimal disk image size as {}, current block device/image size is {}.",
                format_bytes(minimal),
                format_bytes(current)
            );
        } else {
            // The image is being created right now, hence it has no size yet.
            log_full!(
                level,
                "Automatically determined minimal disk image size as {}.",
                format_bytes(minimal)
            );
        }
        Ok(AutoSize {
            current,
            foreign,
            minimal,
        })
    }

    /// Orders the partitions as they are on the disk, with the dropped ones at the end.
    fn context_sort_partitions(&mut self) {
        let (mut new, mut existing, mut dropped) =
            (VecDeque::new(), VecDeque::new(), VecDeque::new());
        for id in std::mem::take(&mut self.order) {
            let p = &self.partitions[id];
            if p.allocated_to_area.is_some() {
                new.push_back(id);
            } else if p.dropped {
                dropped.push_back(id);
            } else {
                existing.push_back(id);
            }
        }

        // After the last one that is in front of it, for those of the same offset in reverse order.
        for id in existing {
            let offset = self.partitions[id].offset;
            let position = self
                .order
                .iter()
                .rposition(|&q| offset > self.partitions[q].offset)
                .map_or(0, |i| i + 1);
            self.order.insert(position, id);
        }
        // Into the free areas, after those that are there already
        for id in new {
            let area = self.partitions[id].allocated_to_area;
            let after = area.and_then(|a| self.areas[a].after);
            let position = self
                .order
                .iter()
                .rposition(|&q| self.partitions[q].allocated_to_area == area)
                .or_else(|| self.order.iter().position(|&q| Some(q) == after))
                .map_or(0, |i| i + 1);
            self.order.insert(position, id);
        }
        self.order.extend(dropped);
    }

    /// Decides which partitions there will be, how large, and where. `ENOSPC` if there is no way.
    pub fn context_ponder(&mut self) -> Result {
        self.context_notify(ProgressPhase::Placing, None, None);

        // Dropping by priority until it fits
        loop {
            let (fits, largest_free_area) = self.context_allocate_partitions();
            if fits || self.context_unmerge_and_allocate_partitions() {
                break;
            }
            if self.context_drop_or_foreignize_one_priority() {
                continue;
            }
            // A Varlink client gets a structured error.
            log_full!(
                if arg().varlink { LOG_DEBUG } else { LOG_ERR },
                "Can't fit requested partitions into available free space ({}), refusing.",
                format_bytes(largest_free_area)
            );
            return Err(Errno::ENOSPC);
        }

        for id in self.ids() {
            let Some(target) = self.partitions[id].supplement_for else {
                continue;
            };
            let suppressed = self.suppressed(id);
            let target = self.partitions[target].definition().to_owned();
            let p = &mut self.partitions[id];
            if suppressed {
                p.dropped = true;
                log_debug!(
                    "Partition {} can be merged into {target}, suppressing supplement.",
                    p.definition()
                );
            } else if p.exists() {
                log_info!(
                    "Partition {} already exists on disk, using supplement verbatim.",
                    p.definition()
                );
            } else {
                log_info!(
                    "Couldn't allocate partitions with {} merged into {target}, using supplement verbatim.",
                    p.definition()
                );
            }
        }

        self.context_sort_partitions();
        self.context_grow_partitions()?;
        self.context_place_partitions();
        Ok(())
    }
}
