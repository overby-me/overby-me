//! Formatting new partitions, and moving Btrfs file systems onto them.

use super::types::*;
use crate::arguments::arg;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::btrfs_util::{BtrfsSubvolFlags, btrfs_replace, btrfs_resize_max};
use sd_basic::copy::CopyFlags;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::mountpoint_util::fstype_is_ro;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_warning_errno};
use sd_shared::log_error_synthetic;
use sd_shared::mkfs_util::{
    MakeFileSystemFlags, make_filesystem, mkfs_find_or_warn, mkfs_options_from_env,
    mkfs_supports_root_option,
};
use std::os::fd::AsFd;

impl Partition {
    pub fn partition_mkfs_flags(&self) -> MakeFileSystemFlags {
        let mut flags = MakeFileSystemFlags::empty();
        if arg().discard && !self.discarded {
            flags |= MakeFileSystemFlags::DISCARD;
        }
        if self.format.as_deref() == Some("erofs")
            && log_get_max_level() < LOG_DEBUG
            && !isatty_safe(std::io::stderr().as_fd())
        {
            flags |= MakeFileSystemFlags::QUIET;
        }
        if self
            .copy_files
            .iter()
            .any(|f| f.flags.contains(CopyFlags::PRESERVE_FS_VERITY))
        {
            flags |= MakeFileSystemFlags::FS_VERITY;
        }
        flags
    }
}

/// For mkfs.btrfs, which creates the subvolumes itself if it gets the files.
fn append_btrfs_subvols(l: &mut Vec<String>, p: &Partition, default_subvolume: Option<&str>) {
    for (path, flags) in &p.subvolumes {
        let mut words = Vec::new();
        if Some(path.as_str()) == default_subvolume {
            words.push("default");
        }
        if flags.contains(BtrfsSubvolFlags::RO) {
            words.push("ro");
        }
        let kind = words.join("-");
        l.push("--subvol".into());
        l.push(if kind.is_empty() {
            path.clone()
        } else {
            format!("{kind}:{path}")
        });
    }
}

fn append_btrfs_inode_flags(l: &mut Vec<String>, p: &Partition) {
    for (path, flags) in &p.subvolumes {
        if flags.contains(BtrfsSubvolFlags::NODATACOW) {
            l.push("--inode-flags".into());
            l.push(format!("nodatacow:{path}"));
        }
    }
}

impl Context {
    pub fn finalize_extra_mkfs_options(&self, p: &Partition, has_root: bool) -> Vec<String> {
        let mut sv = mkfs_options_from_env("REPART", p.format());
        if self.partition_needs_populate(p) && has_root && p.format.as_deref() == Some("btrfs") {
            append_btrfs_subvols(&mut sv, p, p.default_subvolume.as_deref());
            append_btrfs_inode_flags(&mut sv, p);
            if let Some(s) = p.supplemented_by.filter(|_| p.suppressing_supplement) {
                append_btrfs_subvols(&mut sv, &self.partitions[s], None);
                append_btrfs_inode_flags(&mut sv, &self.partitions[s]);
            }
            if p.minimize != MinimizeMode::Off {
                sv.push("--shrink".into());
            }
        }
        sv
    }

    /// Whether we make a file system on it, as opposed to copying one that is complete.
    fn is_to_be_formatted(&self, p: &Partition) -> bool {
        // Never format existing partitions
        !p.dropped && !p.exists() && p.format.is_some() && !self.partition_defer(p)
    }

    /// Complains early if a tool is missing.
    pub fn check_mkfs(&self) -> Result {
        for p in self.iter() {
            // Minimized partitions use the copy blocks logic.
            if !self.is_to_be_formatted(p)
                || self.is_offline_signing(p)
                || p.copy_blocks_fd.is_some()
            {
                continue;
            }
            // We don't quite know yet whether there will be a source tree.
            mkfs_find_or_warn(p.format(), None)?;
        }
        Ok(())
    }

    pub fn context_mkfs(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            if !self.is_to_be_formatted(p) {
                continue;
            }
            if self.is_offline_signing(p) {
                return self.partition_format_verity_sig(id);
            }
            if p.copy_blocks_fd.is_some() {
                continue;
            }
            self.mkfs_one(id)?;
        }
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "upstream asserts the same, the subtraction below would overflow"
    )]
    fn mkfs_one(&mut self, id: PartitionId) -> Result {
        let p = &self.partitions[id];
        self.context_notify(
            ProgressPhase::FormattingPartition,
            p.definition_path.as_deref(),
            None,
        );

        let (new_size, partno) = (p.new_size, p.partno);
        let encrypted = p.encrypt != EncryptMode::Off;
        assert!(
            !encrypted || new_size > LUKS2_METADATA_KEEP_FREE,
            "the minimum size of encrypted partitions has room for the header"
        );

        // Offline encryption needs free space at the end.
        let keep_free = if encrypted {
            LUKS2_METADATA_KEEP_FREE
        } else {
            0
        };
        let mut t = self.partition_target_prepare(id, new_size - keep_free, true)?;

        if encrypted && t.is_block_device() {
            t.grow(self.fdisk().get_devfd(), new_size)?;
            self.partition_encrypt(id, &mut t, false, true)
                .map_err(|e| log_error_errno!(e, "Failed to encrypt device"))?;
        }

        log_info!("Formatting future partition {partno}.");

        // Without a block device, and for read-only file systems, mkfs has to put the files there.
        let p = &self.partitions[id];
        let format = p.format();
        let populate = self.partition_needs_populate(p);
        let mut root = None;
        if populate
            && (!t.is_block_device()
                || fstype_is_ro(format)
                || (format == "btrfs" && p.compression.is_some()))
        {
            if !mkfs_supports_root_option(format) {
                return Err(log_error_synthetic!(
                    Errno::ENODEV,
                    "Loop device or block partition access is required to populate {format} filesystems."
                ));
            }
            root = Some(self.partition_populate_directory(id)?);
        }

        make_filesystem(
            t.path(),
            format,
            p.new_label.as_deref().unwrap_or_default(),
            root.as_ref().map(|r| r.0.as_str()),
            p.fs_uuid,
            p.partition_mkfs_flags(),
            self.partition_fs_sector_size(p),
            p.compression.as_deref(),
            p.compression_level.as_deref(),
            &self.finalize_extra_mkfs_options(p, root.is_some()),
        )?;

        // The tool might have replaced our temporary file.
        if !t.is_block_device()
            && t.fd.is_some()
            && let Some(path) = &t.path
        {
            let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC;
            t.fd = Some(
                open(path.as_str(), flags, Mode::empty())
                    .map_err(|e| log_error_errno!(e, "Failed to reopen temporary file"))?,
            );
        }
        log_info!("Successfully formatted future partition {partno}.");

        if populate && root.is_none() {
            self.partition_populate_filesystem(id, t.path())?;
        }
        drop(root);

        if encrypted && !t.is_block_device() {
            t.grow(self.fdisk().get_devfd(), new_size)?;
            self.partition_encrypt(id, &mut t, true, true)
                .map_err(|e| log_error_errno!(e, "Failed to encrypt device"))?;
        }

        // Always, since mkfs.fat doesn't sync on its own, and what is in flight when a block device
        // gets detached possibly won't hit the disk.
        self.partition_target_sync(id, &t)?;
        self.format_verity_siblings(id, &mut t)
    }

    pub fn context_block_device_replace(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.dropped || p.exists() || p.btrfs_replaced.is_none() || self.partition_defer(p) {
                continue;
            }
            self.context_notify(
                ProgressPhase::ReplacingDevice,
                p.definition_path.as_deref(),
                None,
            );

            let (new_size, partno, encrypted) =
                (p.new_size, p.partno, p.encrypt != EncryptMode::Off);
            let mut t = self.partition_target_prepare(id, new_size, true)?;
            if encrypted {
                self.partition_encrypt(id, &mut t, false, false)
                    .map_err(|e| log_error_errno!(e, "Failed to encrypt device"))?;
            }

            log_info!("Replacing partition {partno}.");
            let Some(b) = &mut self.partitions[id].btrfs_replaced else {
                continue;
            };
            btrfs_replace(b.mountpoint_fd.as_fd(), b.devid, t.path()).map_err(|e| {
                log_error_errno!(e, "Failed to replace btrfs device on partition {partno}")
            })?;
            b.done = true;
            if let Some(d) = &mut t.decrypted {
                d.keep = true;
            }
            log_info!("Successfully replaced partition {partno}.");
        }
        Ok(())
    }

    /// The file systems that were moved, with the number of the partition.
    fn replaced(&self) -> impl Iterator<Item = (u64, &BtrfsReplacement)> {
        self.iter()
            .filter_map(|p| Some((p.partno, p.btrfs_replaced.as_ref()?)))
            .filter(|(_, b)| b.done)
    }

    pub fn context_btrfs_replace_resize(&self) {
        for (partno, b) in self.replaced() {
            match btrfs_resize_max(b.mountpoint_fd.as_fd(), b.devid) {
                Ok(()) => log_info!("Successfully resized partition {partno}."),
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Could not resize btrfs filesystem moved to partition {partno}, proceeding without resizing"
                    );
                }
            }
        }
    }

    pub fn context_btrfs_replace_back(&self) {
        for (partno, b) in self.replaced() {
            if let Err(e) = btrfs_replace(b.mountpoint_fd.as_fd(), b.devid, &b.source_path) {
                log_warning_errno!(
                    e,
                    "Could not move back btrfs filesystem from partition {partno}, leaving it on new device"
                );
            }
        }
    }
}
