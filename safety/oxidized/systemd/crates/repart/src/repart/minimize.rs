//! `Minimize=`: making file systems in advance, to find out how large the partition has to be.

use super::allocate::calculate_verity_hash_size;
use super::populate::TemporaryTree;
use super::types::*;
use crate::arguments::arg;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{Whence, ftruncate, lseek};
use sd_basic::chattr_util::{FS_NOCOW_FL, read_attr_fd};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{XOpenFlags, var_tmp_dir, xopenat_full};
use sd_basic::id128::{Id128, sd_id128_randomize};
use sd_basic::mountpoint_util::fstype_is_ro;
use sd_basic::tmpfile_util::{TmpfileCleanup, tempfn_random_child};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_warning, log_warning_errno,
};
use sd_dissect::loop_util::{LoopDevice, loop_device_make};
use sd_shared::log_error_synthetic;
use sd_shared::mkfs_util::{make_filesystem, mkfs_supports_root_option};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

/// How much of a sparse file is data.
fn fd_apparent_size(fd: BorrowedFd) -> Result<u64> {
    let initial = lseek(fd, 0, Whence::SeekCur)
        .map_err(|e| log_error_errno!(e, "Failed to get file offset"))?;
    let mut size = 0;
    let mut off = 0;
    loop {
        // ENXIO is the final hole, or the end of the file.
        off = match lseek(fd, off, Whence::SeekData) {
            Ok(data) => data,
            Err(Errno::ENXIO) => break,
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to seek data in file from offset {off}"
                ));
            }
        };
        let hole = match lseek(fd, off, Whence::SeekHole) {
            Ok(hole) => hole,
            Err(Errno::ENXIO) => break,
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to seek hole in file from offset {off}"
                ));
            }
        };
        size += (hole - off) as u64;
        off = hole;
    }
    lseek(fd, initial, Whence::SeekSet)
        .map_err(|e| log_error_errno!(e, "Failed to reset file offset"))?;
    Ok(size)
}

fn temporary_path() -> Result<String> {
    let vt = var_tmp_dir()
        .map_err(|e| log_error_errno!(e, "Could not determine temporary directory"))?;
    tempfn_random_child(Some(&vt), Some("repart"))
        .map_err(|e| log_error_errno!(e, "Failed to generate temporary file path"))
}

fn open_temporary(temp: &str, flags: OFlag, nocow: bool) -> Result<OwnedFd> {
    let xopen_flags = if nocow {
        XOpenFlags::NOCOW
    } else {
        XOpenFlags::empty()
    };
    xopenat_full(AT_FDCWD, temp, flags, xopen_flags, 0o600)
        .map_err(|e| log_error_errno!(e, "Failed to open temporary file {temp}"))
}

impl Context {
    /// Sets the block sizes of hash partitions, and their size if it can be calculated.
    pub fn context_update_verity_size(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.verity != VerityMode::Hash || p.dropped || p.exists() {
                continue;
            }
            let ss = self.partition_fs_sector_size(p);
            let dp = p.sibling(VerityMode::Data)?;
            let data_max = self.partitions[dp].size_max;
            let data_definition = self.partitions[dp].definition().to_owned();

            let p = &mut self.partitions[id];
            for block_size in [&mut p.verity_data_block_size, &mut p.verity_hash_block_size] {
                if *block_size == u64::MAX {
                    *block_size = ss;
                }
            }
            if data_max == u64::MAX {
                continue;
            }

            let sz = calculate_verity_hash_size(
                data_max,
                p.verity_hash_block_size,
                p.verity_data_block_size,
            )
            .map_err(|e| {
                log_error_errno!(e, "Failed to calculate size of dm-verity hash partition")
            })?;
            if sz > p.size_min || sz > p.size_max {
                log_warning!(
                    "The dm-verity hash partition {} may be too small for a data partition \
                     with SizeMaxBytes={}. The hash partition would require {} for a data \
                     partition of specified max size. Consider increasing the size of the \
                     hash partition, or decreasing SizeMaxBytes= of the data partition.",
                    p.definition(),
                    format_bytes(data_max),
                    format_bytes(sz)
                );
            } else if p.size_min == u64::MAX {
                log_debug!(
                    "Derived size {} of verity hash partition {} from verity data partition {data_definition}.",
                    format_bytes(sz),
                    p.definition()
                );
                p.size_min = sz;
            }
        }
        Ok(())
    }

    fn hint(&self, p: &Partition) -> String {
        p.partition_hint(self.node())
            .unwrap_or_else(|_| "n/a".into())
    }

    /// `None` if we may do without.
    fn minimize_loop_device(&self, fd: BorrowedFd, temp: &str) -> Result<Option<Rc<LoopDevice>>> {
        if arg().offline == Some(true) {
            return Ok(None);
        }
        let flags = Some(OFlag::O_RDWR);
        match loop_device_make(
            fd,
            flags,
            0,
            u64::MAX,
            self.sector_size as u32,
            0,
            libc::LOCK_EX,
        ) {
            Ok(d) => Ok(Some(d)),
            Err(e)
                if arg().offline == Some(false)
                    || !(e == Errno::ENOENT || errno_is_privilege(e)) =>
            {
                Err(log_error_errno!(
                    e,
                    "Failed to make loopback device of {temp}"
                ))
            }
            Err(_) => Ok(None),
        }
    }

    fn minimize_mkfs(
        &self,
        p: &Partition,
        node: &str,
        root: Option<&TemporaryTree>,
        fs_uuid: Id128,
    ) -> Result {
        make_filesystem(
            node,
            p.format(),
            p.new_label.as_deref().unwrap_or_default(),
            root.map(|r| r.0.as_str()),
            fs_uuid,
            p.partition_mkfs_flags(),
            self.partition_fs_sector_size(p),
            p.compression.as_deref(),
            p.compression_level.as_deref(),
            &self.finalize_extra_mkfs_options(p, root.is_some()),
        )
    }

    /// The file is what gets copied later on, and removed at the end.
    fn use_as_source(
        &mut self,
        id: PartitionId,
        fd: OwnedFd,
        temp: &str,
        mut cleanup: TmpfileCleanup<'_>,
    ) -> Result<u64> {
        let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat temporary file"))?;
        let p = &mut self.partitions[id];
        p.copy_blocks_path = Some(temp.to_owned());
        p.copy_blocks_path_is_our_file = true;
        cleanup.disarm();
        p.copy_blocks_fd = Some(fd);
        p.copy_blocks_size = st.st_size as u64;
        Ok(p.copy_blocks_size)
    }

    fn check_maximum(&self, id: PartitionId, size: u64, hint: &str) -> Result {
        let format = self.partitions[id].format();
        let max = self.partition_max_size(id);
        if size > max {
            return Err(log_error_synthetic!(
                Errno::E2BIG,
                "Minimal partition size of {format} filesystem of partition {hint} exceeds configured maximum size ({} > {})",
                format_bytes(size),
                format_bytes(max)
            ));
        }
        log_info!(
            "Minimal partition size of {format} filesystem of partition {hint} is {}",
            format_bytes(size)
        );
        Ok(())
    }

    fn minimize_filesystem(&mut self, id: PartitionId, nocow: bool) -> Result {
        let p = &self.partitions[id];
        self.context_notify(
            ProgressPhase::Minimizing,
            p.definition_path.as_deref(),
            None,
        );
        let format = p.format().to_owned();
        let hint = self.hint(p);
        log_info!(
            "Pre-populating {format} filesystem of partition {hint} to calculate minimal partition size"
        );

        let temp = temporary_path()?;
        let flags =
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_RDWR | OFlag::O_NOCTTY;
        let fd = open_temporary(&temp, flags, nocow)?;
        let cleanup = TmpfileCleanup::new(AT_FDCWD, Some(temp.clone()));

        // Read-only file systems, and mkfs.btrfs with --shrink, are minimal from the first try.
        let one_pass = fstype_is_ro(&format) || format == "btrfs";
        let mut d = None;
        let fs_uuid = if one_pass {
            p.fs_uuid
        } else {
            // Huge, but sparse, hence it takes no space until written to.
            const SIZE: u64 = 1024 * 1024 * U64_MB;
            ftruncate(&fd, SIZE as i64).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to truncate temporary file to {}",
                    format_bytes(SIZE)
                )
            })?;
            d = self.minimize_loop_device(fd.as_fd(), &temp)?;
            // There will be a second one, whose UUID must not conflict.
            sd_id128_randomize()
        };

        let mut root = None;
        if d.is_none() || fstype_is_ro(&format) {
            if !mkfs_supports_root_option(&format) {
                return Err(log_error_synthetic!(
                    Errno::ENODEV,
                    "Loop device access is required to populate {format} filesystems."
                ));
            }
            root = Some(self.partition_populate_directory(id)?);
        }
        let node = d.as_ref().map_or(temp.as_str(), |d| d.node.as_str());
        self.minimize_mkfs(p, node, root.as_ref(), fs_uuid)?;

        if one_pass {
            drop(fd);
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
            let fd = open(temp.as_str(), flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open temporary file {temp}"))?;
            let st =
                fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat temporary file"))?;
            self.check_maximum(id, st.st_size as u64, &hint)?;
            self.use_as_source(id, fd, &temp, cleanup)?;
            return Ok(());
        }
        if root.is_none() {
            self.partition_populate_filesystem(id, node)?;
        }

        // Others occupy all of the file they get. So this is done again with a file whose size is based
        // on the data in the first one, plus some more, as that alone isn't fool-proof.
        let mut fsz = fd_apparent_size(fd.as_fd())?;
        fsz += if format == "xfs" { fsz } else { fsz / 2 };
        let fsz = round_up_size(fsz, self.grain_size).max(self.partition_min_size(id));
        self.check_maximum(id, fsz, &hint)?;
        drop(d);

        ftruncate(&fd, 0).map_err(|e| log_error_errno!(e, "Failed to erase temporary file"))?;
        ftruncate(&fd, fsz as i64).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to truncate temporary file to {}",
                format_bytes(fsz)
            )
        })?;
        let d = self.minimize_loop_device(fd.as_fd(), &temp)?;
        let node = d.as_ref().map_or(temp.as_str(), |d| d.node.as_str());
        let p = &self.partitions[id];
        self.minimize_mkfs(p, node, root.as_ref(), p.fs_uuid)?;
        if root.is_none() {
            self.partition_populate_filesystem(id, node)?;
        }
        drop(d);
        self.use_as_source(id, fd, &temp, cleanup)?;
        Ok(())
    }

    pub fn context_minimize(&mut self) -> Result {
        let attrs = match self.backing_fd.as_ref().map(|fd| read_attr_fd(fd.as_fd())) {
            Some(Ok(attrs)) => attrs,
            Some(Err(e)) if !errno_is_not_supported(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read file attributes of {}, ignoring",
                    self.node()
                );
                0
            }
            _ => 0,
        };
        let nocow = attrs & FS_NOCOW_FL != 0;

        for id in self.ids() {
            let p = &self.partitions[id];
            if p.dropped
                || p.exists() // Never format existing partitions
                || p.format.is_none()
                || p.copy_blocks_fd.is_some()
                || p.minimize == MinimizeMode::Off
                || !self.partition_needs_populate(p)
            {
                continue;
            }
            self.minimize_filesystem(id, nocow)?;
        }

        // The hash partitions depend on the data partitions, whose files are there now.
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.dropped
                || p.exists()
                || p.copy_blocks_fd.is_some()
                || p.minimize == MinimizeMode::Off
                || p.verity != VerityMode::Hash
            {
                continue;
            }
            let dp = p.sibling(VerityMode::Data)?;
            let hint = self.hint(p);
            log_info!(
                "Pre-populating verity hash data of partition {hint} to calculate minimal partition size"
            );

            let temp = temporary_path()?;
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_NONBLOCK;
            let fd = open_temporary(&temp, flags, nocow)?;
            let cleanup = TmpfileCleanup::new(AT_FDCWD, Some(temp.clone()));

            let data_path = self.partitions[dp]
                .copy_blocks_path
                .clone()
                .ok_or(Errno::ENXIO)?; // The definitions were refused if there cannot be one.
            self.partition_format_verity_hash(id, Some(&temp), &data_path)?;
            let size = self.use_as_source(id, fd, &temp, cleanup)?;
            log_info!(
                "Minimal partition size of verity hash partition {hint} is {}",
                format_bytes(size)
            );
        }
        Ok(())
    }
}
