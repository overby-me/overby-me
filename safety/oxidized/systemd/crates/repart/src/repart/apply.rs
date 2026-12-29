//! UUIDs and labels of new partitions, writing the partition table, and what comes along with that.

use super::table::{derive_salt, derive_uuid};
use super::types::*;
use crate::arguments::arg;
use crate::iso9660::{ISO9660_BLOCK_SIZE, ISO9660_SIZE, ISO9660_START, Names, write_eltorito};
use nix::fcntl::OFlag;
use nix::unistd::{Whence, lseek};
use sd_basic::chattr_util::{FS_NOCOW_FL, read_attr_fd};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::gpt::*;
use sd_basic::hmac::hmac_sha256;
use sd_basic::id128::{
    Id128, errno_is_machine_id_unset, id128_get_machine, id128_make_v4_uuid, sd_id128_randomize,
};
use sd_basic::io_util::{loop_read_exact, loop_write};
use sd_basic::path_util::{path_extract_directory, path_extract_filename_full};
use sd_basic::specifier::{
    Specifier, SpecifierData, common_system_specifiers, specifier_id128, specifier_printf,
    specifier_string, specifier_uint64,
};
use sd_basic::time::{USEC_INFINITY, now};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info, log_notice,
    log_warning, log_warning_errno,
};
use sd_dissect::blockdev_util::blockdev_partscan_enabled_fd;
use sd_dissect::fdisk_util::FdiskPartition;
use sd_dissect::reread_partition_table::{RereadPartitionTableFlags, reread_partition_table_fd};
use sd_shared::install_file::parse_source_date_epoch;
use sd_shared::log_error_synthetic;
use std::os::fd::AsFd;

/// File name without ".raw", and that suffix.
fn split_node(node: &str) -> Result<(String, &'static str)> {
    let base = match path_extract_filename_full(node) {
        Ok((base, false)) => base,
        Ok((_, true)) | Err(Errno::EADDRNOTAVAIL) => {
            return Err(log_error_errno_field!(
                Errno::EADDRNOTAVAIL,
                "Device node {node} cannot be a directory"
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to extract filename from {node}"
            ));
        }
    };
    Ok(match base.strip_suffix(".raw") {
        Some(stem) => (stem.to_owned(), ".raw"),
        None => (base, ""),
    })
}

impl Partition {
    fn split_name(&self, format: &str) -> Result<String> {
        let type_ = gpt_partition_type_uuid_to_string_harder(self.type_.uuid);
        let mut table: Vec<Specifier<'_>> = vec![
            Specifier::new('t', specifier_string, type_.as_str()),
            Specifier {
                specifier: 'T',
                lookup: specifier_id128,
                data: SpecifierData::Id128(self.type_.uuid),
            },
            Specifier {
                specifier: 'U',
                lookup: specifier_id128,
                data: SpecifierData::Id128(self.new_uuid),
            },
            Specifier {
                specifier: 'n',
                lookup: specifier_uint64,
                data: SpecifierData::U64(self.partno),
            },
        ];
        table.extend(common_system_specifiers());
        specifier_printf(format, 255, &table, arg().root.as_deref(), &())
    }

    /// `partition_merge_flags()`: the settings that stand for flags, on top of the literal ones.
    fn merge_flags(&self) -> u64 {
        let mut flags = self.gpt_flags;
        let mut merge = |setting: Option<bool>, name: &str, knows: bool, flag: u64| {
            let Some(b) = setting else { return };
            if !knows {
                log_warning!(
                    "Configured {name}={} for partition type '{}' that doesn't support it, ignoring.",
                    if b { "yes" } else { "no" },
                    gpt_partition_type_uuid_to_string_harder(self.type_.uuid)
                );
            } else if b {
                flags |= flag;
            } else {
                flags &= !flag;
            }
        };
        let t = &self.type_;
        merge(
            self.no_auto,
            "NoAuto",
            t.knows_no_auto(),
            SD_GPT_FLAG_NO_AUTO,
        );
        merge(
            self.read_only,
            "ReadOnly",
            t.knows_read_only(),
            SD_GPT_FLAG_READ_ONLY,
        );
        merge(
            self.growfs,
            "GrowFileSystem",
            t.knows_growfs(),
            SD_GPT_FLAG_GROWFS,
        );
        flags
    }
}

impl Context {
    /// We want a certain degree of reproducibility, hence the UUIDs are HMAC-SHA256(seed, type) for the
    /// first partition of a type, and HMAC-SHA256(seed, type || le64(instance)) for later ones.
    fn partition_acquire_uuid(&self, id: PartitionId) -> Id128 {
        let type_ = self.partitions[id].type_.uuid;
        let k = self
            .order
            .iter()
            .take_while(|&&q| q != id)
            .filter(|&&q| self.partitions[q].type_.uuid == type_)
            .count() as u64;
        let mut plaintext = type_.bytes.to_vec();
        if k > 0 {
            plaintext.extend_from_slice(&k.to_le_bytes());
        }
        let md = hmac_sha256(self.seed.bytes, &plaintext);
        let mut half = [0; 16];
        half.copy_from_slice(&md[..16]);
        let uuid = id128_make_v4_uuid(Id128::from_bytes(half));

        // There may be a partition from an earlier run.
        let used = self.order.iter().any(|&q| {
            let q_ = &self.partitions[q];
            q != id && (q_.current_uuid == uuid || q_.new_uuid == uuid)
        });
        if used {
            log_warning!(
                "Partition UUID calculated from seed for partition {} already used, reverting to randomized UUID.",
                self.partitions[id].partno
            );
            return sd_id128_randomize();
        }
        uuid
    }

    fn partition_acquire_label(&self, id: PartitionId) -> String {
        let prefix =
            gpt_partition_type_uuid_to_string(self.partitions[id].type_.uuid).unwrap_or("linux");
        let taken = |label: &str| {
            self.order.iter().take_while(|&&q| q != id).any(|&q| {
                let q = &self.partitions[q];
                q.current_label.as_deref() == Some(label) || q.new_label.as_deref() == Some(label)
            })
        };
        let mut label = prefix.to_owned();
        let mut k = 1;
        while taken(&label) {
            k += 1;
            label = format!("{prefix}-{k}");
        }
        label
    }

    pub fn context_acquire_partition_uuids_and_labels(&mut self) {
        for id in self.ids() {
            // Those of foreign partitions are set when loading them, and never touched.
            if self.partitions[id].is_foreign() {
                continue;
            }
            self.context_notify(
                ProgressPhase::AcquiringPartitionLabels,
                self.partitions[id].definition_path.as_deref(),
                None,
            );

            let p = &self.partitions[id];
            let uuid = if !p.current_uuid.is_null() {
                p.current_uuid // Never change initialized UUIDs
            } else if p.new_uuid_is_set {
                p.new_uuid
            } else {
                self.partition_acquire_uuid(id)
            };
            let seed = self.seed;
            let p = &mut self.partitions[id];
            if !p.current_uuid.is_null() {
                p.new_uuid = uuid;
            } else if !p.new_uuid_is_set && !matches!(p.verity, VerityMode::Data | VerityMode::Hash)
            {
                // Of verity partitions the final UUIDs are only known after formatting the hash
                // partition. This one still is what others are derived from.
                p.new_uuid = uuid;
                p.new_uuid_is_set = true;
            }

            p.fs_uuid = derive_uuid(uuid, "file-system-uuid");
            if p.encrypt != EncryptMode::Off {
                p.luks_uuid = derive_uuid(uuid, "luks-uuid");
            }
            if p.verity == VerityMode::Hash {
                p.verity_salt = derive_salt(seed, "verity-salt");
                p.verity_uuid = derive_uuid(seed, "verity-uuid");
            }

            if p.current_label.as_deref().is_some_and(|l| !l.is_empty()) {
                p.new_label.clone_from(&p.current_label); // Never change initialized labels
            } else if p.new_label.is_none() {
                self.partitions[id].new_label = Some(self.partition_acquire_label(id));
            }
        }
    }

    fn context_mangle_partitions(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.dropped || self.partition_defer(p) {
                continue;
            }
            self.context_notify(
                ProgressPhase::AdjustingPartition,
                p.definition_path.as_deref(),
                None,
            );
            match &p.current_partition {
                Some(current) => self.adjust_partition(p, current)?,
                None => {
                    let q = self.add_partition(p)?;
                    self.partitions[id].new_partition = Some(q);
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "a safety check of upstream: better crash than change what is not ours"
    )]
    fn adjust_partition(&self, p: &Partition, current: &FdiskPartition) -> Result {
        let mut changed = false;
        if p.new_size != p.current_size {
            current
                .size_explicit(true)
                .map_err(|e| log_error_errno!(e, "Failed to enable explicit sizing"))?;
            current
                .set_size(p.new_size / self.sector_size)
                .map_err(|e| log_error_errno!(e, "Failed to grow partition"))?;
            log_info!("Growing existing partition {}.", p.partno);
            changed = true;
        }
        if p.new_uuid != p.current_uuid {
            current
                .set_uuid(p.new_uuid)
                .map_err(|e| log_error_errno!(e, "Failed to set partition UUID"))?;
            log_info!("Initializing UUID of existing partition {}.", p.partno);
            changed = true;
        }
        if p.new_label != p.current_label {
            current
                .set_name(p.new_label.as_deref().unwrap_or_default())
                .map_err(|e| log_error_errno!(e, "Failed to set partition label"))?;
            log_info!(
                "Setting partition label of existing partition {}.",
                p.partno
            );
            changed = true;
        }
        if changed {
            assert!(!p.is_foreign(), "never touch foreign partitions");
            self.fdisk()
                .set_partition(p.partno as usize, current)
                .map_err(|e| log_error_errno!(e, "Failed to update partition"))?;
        }
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "upstream asserts the same, partitions would overlap otherwise"
    )]
    fn add_partition(&self, p: &Partition) -> Result<FdiskPartition> {
        assert!(
            p.new_size.is_multiple_of(self.sector_size)
                && p.offset.is_multiple_of(self.sector_size),
            "sizes and places are multiples of the grain, which is one of the sector size"
        );

        let q = FdiskPartition::new()?;
        q.set_type(p.type_.uuid)
            .map_err(|e| log_error_errno!(e, "Failed to set partition type"))?;
        q.size_explicit(true)
            .map_err(|e| log_error_errno!(e, "Failed to enable explicit sizing"))?;
        q.set_start(p.offset / self.sector_size)
            .map_err(|e| log_error_errno!(e, "Failed to position partition"))?;
        q.set_size(p.new_size / self.sector_size)
            .map_err(|e| log_error_errno!(e, "Failed to grow partition"))?;
        q.set_partno(p.partno as usize)
            .map_err(|e| log_error_errno!(e, "Failed to set partition number"))?;
        q.set_uuid(p.new_uuid)
            .map_err(|e| log_error_errno!(e, "Failed to set partition UUID"))?;
        q.set_name(p.new_label.as_deref().unwrap_or_default())
            .map_err(|e| log_error_errno!(e, "Failed to set partition label"))?;
        q.set_attrs(p.merge_flags())
            .map_err(|e| log_error_errno!(e, "Failed to set GPT partition flags"))?;

        log_info!("Adding new partition {} to partition table.", p.partno);
        self.fdisk()
            .add_partition(&q)
            .map_err(|e| log_error_errno!(e, "Failed to add partition"))?;
        Ok(q)
    }

    fn split_name_resolve(&mut self) -> Result {
        let node = self.node().to_owned();
        let parent = match path_extract_directory(&node) {
            Ok(parent) => format!("{parent}/"),
            Err(Errno::EDESTADDRREQ) => String::new(),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to extract directory from {node}"
                ));
            }
        };
        let (base, ext) = split_node(&node)?;

        for id in self.ids() {
            let p = &mut self.partitions[id];
            if p.dropped {
                continue;
            }
            let Some(format) = &p.split_name_format else {
                continue;
            };
            let resolved = p
                .split_name(format)
                .map_err(|e| log_error_errno!(e, "Failed to resolve specifiers in {format}"))?;
            p.split_path = Some(format!("{parent}{base}.{resolved}{ext}"));
        }

        for (i, &a) in self.order.iter().enumerate() {
            for &b in &self.order[i + 1..] {
                let (p, q) = (&self.partitions[a], &self.partitions[b]);
                if let Some(path) = &p.split_path
                    && p.split_path == q.split_path
                {
                    return Err(log_error_synthetic!(
                        Errno::ENOTUNIQ,
                        "{} and {} have the same resolved split name \"{path}\", refusing.",
                        p.definition(),
                        q.definition()
                    ));
                }
            }
        }
        Ok(())
    }

    /// `--split=`. Not earlier, since the UUIDs of verity partitions are only known now.
    pub fn context_split(&mut self) -> Result {
        if !arg().split {
            return Ok(());
        }
        self.split_name_resolve()?;

        let mut attrs = None;
        for id in self.ids() {
            let p = &self.partitions[id];
            let Some(split_path) = &p.split_path else {
                continue;
            };
            if p.dropped || self.partition_defer(p) {
                continue;
            }

            let fd = self.fdisk().get_devfd();
            let attrs = *attrs.get_or_insert_with(|| {
                read_attr_fd(fd).unwrap_or_else(|e| {
                    if !errno_is_not_supported(e) {
                        log_warning_errno!(
                            e,
                            "Failed to read file attributes of {}, ignoring",
                            self.node()
                        );
                    }
                    0
                })
            });

            let flags = OFlag::O_WRONLY
                | OFlag::O_NOCTTY
                | OFlag::O_CLOEXEC
                | OFlag::O_NOFOLLOW
                | OFlag::O_CREAT
                | OFlag::O_EXCL;
            let xopen_flags = if attrs & FS_NOCOW_FL != 0 {
                XOpenFlags::NOCOW
            } else {
                XOpenFlags::empty()
            };
            let fdt =
                xopenat_full(AT_FDCWD, split_path, flags, xopen_flags, 0o666).map_err(|e| {
                    log_error_errno!(e, "Failed to open split partition file {split_path}")
                })?;

            p.split_path_is_our_file.set(true);

            lseek(fd, p.offset as i64, Whence::SeekSet)
                .map_err(|e| log_error_errno!(e, "Failed to seek to partition offset"))?;
            let write_error =
                |e| log_error_errno!(e, "Failed to write to split partition {split_path}");
            if p.type_
                .designator
                .is_some_and(partition_designator_is_verity_sig)
            {
                // The partition is padded with zeros behind the JSON object, the file must not be:
                // jq stumbles over them.
                let mut buf = vec![0; p.new_size as usize];
                loop_read_exact(fd, &mut buf, false).map_err(|e| {
                    log_error_errno!(e, "Failed to read verity signature partition")
                })?;
                let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                if len == 0 {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Verity signature partition is empty"
                    ));
                }
                loop_write(fdt.as_fd(), &buf[..len]).map_err(write_error)?;
            } else {
                copy_bytes(
                    fd,
                    fdt.as_fd(),
                    p.new_size,
                    CopyFlags::HOLES | CopyFlags::TRUNCATE,
                )
                .map_err(|e| {
                    log_error_errno!(e, "Failed to copy to split partition {split_path}")
                })?;
            }
        }
        Ok(())
    }

    fn context_partscan(&mut self) -> Result {
        self.needs_rescan = false;
        let fd = self.fdisk().get_devfd();
        match blockdev_partscan_enabled_fd(fd) {
            Err(Errno::ENOTBLK) => log_debug!(
                "Not telling kernel to reread partition table, since we are not operating on a block device."
            ),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to check if block device supports partition scanning"
                ));
            }
            Ok(true) => {
                log_info!("Informing kernel about changed partitions...");
                self.context_notify(ProgressPhase::RereadingTable, None, None);
                reread_partition_table_fd(fd, RereadPartitionTableFlags::empty())
                    .map_err(|e| log_error_errno!(e, "Failed to reread partition table"))?;
            }
            Ok(false) => log_notice!(
                "Not telling kernel to reread partition table, because selected image does not support kernel partition block devices."
            ),
        }
        Ok(())
    }

    fn wipe_disk(&self) -> Result {
        self.context_notify(ProgressPhase::WipingDisk, None, None);
        self.context_wipe_range(0, self.total)?;
        log_info!("Wiped block device.");

        // Wiping the partition table does not remove the kernel's partition devices, which would
        // cause EBUSY later.
        let fd = self.fdisk().get_devfd();
        match reread_partition_table_fd(fd, RereadPartitionTableFlags::empty()) {
            Ok(()) | Err(Errno::ENOTBLK | Errno::ENOTTY) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to reread partition table after wiping, ignoring");
            }
        }

        if arg().discard {
            match self.context_discard_range(0, self.total) {
                Err(Errno::EOPNOTSUPP) => log_info!(
                    "Storage does not support discard, not discarding entire block device data."
                ),
                Err(e) => {
                    return Err(log_error_errno!(e, "Failed to discard entire block device"));
                }
                Ok(true) => log_info!("Discarded entire block device."),
                Ok(false) => {}
            }
        }
        Ok(())
    }

    fn write_contents_and_table(&mut self) -> Result {
        self.context_wipe_and_discard()?;
        self.context_copy_blocks()?;
        self.context_mkfs()?;

        // This moves file systems destructively before the partitions are written. That is OK, since
        // they mostly are volatile ones with little data. But we don't want a finished partition table
        // if we lose power now, and try to boot from an incomplete disk.
        self.context_block_device_replace()?;
        self.context_mangle_partitions()?;

        log_info!("Writing new partition table.");
        self.context_notify(ProgressPhase::WritingTable, None, None);
        self.fdisk()
            .write_disklabel()
            .map_err(|e| log_error_errno!(e, "Failed to write partition table"))
    }

    pub fn context_write_partition_table(&mut self) -> Result {
        if !self.from_scratch && !self.context_changed() {
            log_info!("No changes.");
            return Ok(());
        }
        if self.dry_run {
            log_notice!("Refusing to repartition, please re-run with --dry-run=no.");
            return Ok(());
        }
        log_info!("Applying changes to {}.", self.node());

        // An image that was just created is empty already.
        if self.from_scratch && self.empty != EmptyMode::Create {
            self.wipe_disk()?;
        }

        if let Err(e) = self.write_contents_and_table() {
            self.context_btrfs_replace_back();
            if self.needs_rescan {
                let _ = self.context_partscan();
            }
            return Err(e);
        }

        self.context_btrfs_replace_resize();
        self.context_partscan()?;
        log_info!("Partition table written.");
        Ok(())
    }

    /// Whether the partition table and the area for El Torito collide.
    pub fn context_verify_eltorito_overlap(&self) -> Result {
        if !arg().eltorito {
            return Ok(());
        }
        // A protective MBR, the header, and entries of 128 bytes each
        let nents = self.fdisk().get_npartitions() as u64;
        let first_free_offset = 2 * self.sector_size + round_up_size(nents * 128, self.sector_size);
        if first_free_offset > ISO9660_START * ISO9660_BLOCK_SIZE {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "The partition table is overlapping with the El Torito boot catalog."
            ));
        }
        // Also if there is no partition there yet, one could be added later.
        if self.fdisk().get_first_lba() * self.sector_size
            < (ISO9660_START + ISO9660_SIZE) * ISO9660_BLOCK_SIZE
        {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "El Torito is overlapping with the first partition block."
            ));
        }
        Ok(())
    }

    /// In blocks of ISO 9660.
    fn context_find_esp_offset(&self) -> Result<u32> {
        let esp = self.iter().find(|p| {
            !p.dropped && !p.is_foreign() && p.type_.designator == Some(PartitionDesignator::Esp)
        });
        let Some(esp) = esp.filter(|p| p.offset != u64::MAX) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "El Torito boot catalog requires an ESP."
            ));
        };
        let Ok(block) = u32::try_from(esp.offset / ISO9660_BLOCK_SIZE) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "ESP offset is farther than El Torito boot catalog can support."
            ));
        };
        if esp.offset % ISO9660_BLOCK_SIZE != 0 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "ESP offset not aligned on 2K blocks."
            ));
        }
        Ok(block)
    }

    pub fn context_write_eltorito(&self) -> Result {
        if !arg().eltorito || self.dry_run {
            return Ok(());
        }
        let (usec, utc) = match parse_source_date_epoch() {
            USEC_INFINITY => (now(libc::CLOCK_REALTIME), false),
            epoch => (epoch, true),
        };
        let esp_block = self.context_find_esp_offset()?;

        log_info!("Writing El Torito boot catalog.");
        let names = Names {
            system: arg().eltorito_system.as_deref(),
            volume: arg().eltorito_volume.as_deref(),
            publisher: arg().eltorito_publisher.as_deref(),
        };
        write_eltorito(self.fdisk().get_devfd(), usec, utc, esp_block, names)
            .map_err(|e| log_error_errno!(e, "Failed to write El Torito boot catalog"))
    }

    pub fn context_read_seed(&mut self, root: Option<&str>) -> Result {
        if !self.seed.is_null() {
            return Ok(());
        }
        if !arg().randomize {
            match id128_get_machine(root) {
                Ok(id) => {
                    self.seed = id;
                    return Ok(());
                }
                Err(e) if !errno_is_machine_id_unset(e) => {
                    return Err(log_error_errno!(e, "Failed to parse machine ID of image"));
                }
                Err(_) => {
                    log_info!("No machine ID set, using randomized partition UUIDs.");
                }
            }
        }
        self.seed = sd_id128_randomize();
        Ok(())
    }

    /// Returns whether partitions were removed, so that the table has to be loaded again.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "a safety check of upstream: better crash than delete another partition"
    )]
    pub fn context_factory_reset(&mut self) -> Result<bool> {
        if arg().factory_reset != Some(true) || self.from_scratch {
            return Ok(false);
        }
        if self.dry_run {
            log_notice!("Refusing to factory reset, please re-run with --dry-run=no.");
            return Ok(false);
        }

        log_info!("Applying factory reset.");
        let mut n = 0;
        for p in self.iter().filter(|p| p.factory_reset && p.exists()) {
            assert!(p.partno != u64::MAX, "existing partitions have a number");
            log_info!("Removing partition {} for factory reset.", p.partno);
            self.fdisk()
                .delete_partition(p.partno as usize)
                .map_err(|e| log_error_errno!(e, "Failed to remove partition {}", p.partno))?;
            n += 1;
        }
        if n == 0 {
            log_info!("Factory reset requested, but no partitions to delete found.");
            return Ok(false);
        }

        self.fdisk()
            .write_disklabel()
            .map_err(|e| log_error_errno!(e, "Failed to write disk label"))?;
        // Errors are no reason to stop.
        let _ = self.context_partscan();

        log_info!("Successfully deleted {n} partitions.");
        Ok(true)
    }

    pub fn context_can_factory_reset(&self) -> bool {
        self.iter().any(|p| p.factory_reset && p.exists())
    }
}
