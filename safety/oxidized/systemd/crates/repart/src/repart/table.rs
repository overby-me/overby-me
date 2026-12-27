//! Reading partition tables: the one of the disk, and those of `--copy-from=`.

use super::types::*;
use crate::arguments::arg;
use nix::errno::Errno as E;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::fd_util::fd_dup;
use sd_basic::gpt::gpt_partition_type_from_uuid;
use sd_basic::hmac::hmac_sha256;
use sd_basic::id128::{Id128, id128_make_v4_uuid};
use sd_basic::sha256::SHA256_DIGEST_SIZE;
use sd_basic::stat_util::fd_verify_regular_or_block;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_notice};
use sd_dissect::dissect_image::probe_sector_size_prefer_ioctl;
use sd_dissect::fdisk_util::{FDISK_DISKLABEL_GPT, FdiskContext, FdiskPartition};
use sd_shared::log_error_synthetic;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

/// Derives a UUID from the seed in a stable and reasonably safe way: the seed, often the machine
/// ID, is the key and not the text, since it must not leak.
pub fn derive_uuid(base: Id128, token: &str) -> Id128 {
    let md = hmac_sha256(base.bytes, token);
    let mut half = [0; 16];
    half.copy_from_slice(&md[..16]);
    id128_make_v4_uuid(Id128::from_bytes(half))
}

pub fn derive_salt(base: Id128, token: &str) -> [u8; SHA256_DIGEST_SIZE] {
    hmac_sha256(base.bytes, token)
}

/// Opens and locks the device, which tells udev not to interfere while we are processing it.
pub fn context_open_and_lock_backing_fd(
    node: &str,
    operation: libc::c_int,
    mode: OFlag,
) -> Result<OwnedFd> {
    let fd = open(node, mode | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open device '{node}'"))?;
    // SAFETY: plain system call on a descriptor of ours.
    E::result(unsafe { libc::flock(fd.as_raw_fd(), operation) })
        .map_err(|e| log_error_errno!(e, "Failed to lock device '{node}'"))?;
    log_debug!("Device {node} opened and locked.");
    Ok(fd)
}

/// A power of two and a multiple of 512, i.e. the traditional sector size, is what we insist on.
fn verify_sector_size(secsz: u64) -> Result {
    if secsz < 512 || !secsz.is_power_of_two() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Sector size {secsz} is not a power of two larger than 512? Refusing."
        ));
    }
    Ok(())
}

/// The space after a partition, and whether it is the last one.
fn determine_current_padding(
    c: &FdiskContext,
    t: &[FdiskPartition],
    p: &FdiskPartition,
    secsz: u64,
    grainsz: u64,
) -> Result<(u64, bool)> {
    if !p.has_end() {
        return Err(log_error_synthetic!(Errno::EIO, "Partition has no end."));
    }
    // The end is one sector before the next partition or padding.
    let offset = (p.get_end() + 1) * secsz;

    let next = t
        .iter()
        .filter(|q| q.is_used() && q.has_start())
        .map(|q| q.get_start() * secsz)
        .filter(|&start| start >= offset)
        .min();
    let is_last_partition = next.is_none();
    let next = match next {
        Some(next) => next,
        None => {
            // No later partition? In that case check the end of the usable area.
            let end = (c.get_last_lba() + 1) * secsz;
            if offset > end {
                return Err(log_error_synthetic!(
                    Errno::EIO,
                    "Partition end beyond disk end."
                ));
            }
            end
        }
    };

    // Rounding may turn them around.
    let padding = round_down_size(next, grainsz).saturating_sub(round_up_size(offset, grainsz));
    Ok((padding, is_last_partition))
}

/// What is needed of a used entry of a partition table, in bytes.
struct TableEntry {
    type_: Id128,
    uuid: Id128,
    label: Option<String>,
    size: u64,
    start: u64,
}

fn read_partitions(c: &FdiskContext) -> Result<Vec<FdiskPartition>> {
    c.get_partitions()
        .map_err(|e| log_error_errno!(e, "Failed to acquire partition table"))?
        .into_iter()
        .map(|p| {
            p.ok().ok_or_else(|| {
                log_error_synthetic!(Errno::EIO, "Failed to read partition metadata.")
            })
        })
        .collect()
}

fn read_entry(p: &FdiskPartition, secsz: u64) -> Result<TableEntry> {
    if !p.has_start() || !p.has_size() || !p.has_partno() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Found a partition without a position, size or number."
        ));
    }
    Ok(TableEntry {
        type_: p
            .get_type()
            .map_err(|e| log_error_errno!(e, "Failed to query partition type UUID"))?,
        uuid: p
            .get_uuid()
            .map_err(|e| log_error_errno!(e, "Failed to query partition UUID"))?,
        label: p.get_name(),
        size: p.get_size() * secsz,
        start: p.get_start() * secsz,
    })
}

impl Context {
    fn context_copy_from_one(&mut self, src: &str) -> Result {
        let fd = context_open_and_lock_backing_fd(src, libc::LOCK_SH, OFlag::O_RDONLY)?;
        fd_verify_regular_or_block(fd.as_fd())
            .map_err(|e| log_error_errno!(e, "'{src}' is not a file nor a block device"))?;

        let c = FdiskContext::new_at(fd.as_fd(), None, true, None)
            .map_err(|e| log_error_errno!(e, "Failed to create fdisk context"))?;
        let secsz = c.get_sector_size();
        verify_sector_size(secsz)?;

        if !c.is_labeltype(FDISK_DISKLABEL_GPT) {
            return Err(log_error_synthetic!(
                Errno::EHWPOISON,
                "Cannot copy from disk {src} with no GPT disk label."
            ));
        }

        let t = read_partitions(&c)?;
        // Those of the last image come first.
        let mut position = 0;
        for p in t.iter().filter(|p| p.is_used()) {
            let e = read_entry(p, secsz)?;
            let type_ = gpt_partition_type_from_uuid(e.type_);
            if partition_type_exclude(&type_) {
                continue;
            }

            let mut np = Partition::new();
            np.type_ = type_;
            np.new_uuid = e.uuid;
            np.new_uuid_is_set = true;
            (np.size_min, np.size_max) = (e.size, e.size);
            np.new_label = e.label;
            np.definition_path = Some(src.to_owned());
            np.split_name_format = Some("%t".into());

            // Not rounded, as we don't know the grain size of the old image. Paddings get rounded to
            // the grain size of the new one later.
            let (padding, is_last) = determine_current_padding(&c, &t, p, secsz, 1)?;
            if !is_last {
                (np.padding_min, np.padding_max) = (padding, padding);
            }

            np.copy_blocks_path = Some(src.to_owned());
            np.copy_blocks_fd = Some(fd_dup(fd.as_fd()).map_err(|e| {
                log_error_errno!(e, "Failed to duplicate file descriptor of {src}")
            })?);
            np.copy_blocks_offset = e.start;
            np.copy_blocks_size = e.size;
            np.gpt_flags = p
                .get_attrs()
                .map_err(|e| log_error_errno!(e, "Failed to get partition flags"))?;

            self.insert(position, np);
            position += 1;
        }
        Ok(())
    }

    pub fn context_copy_from(&mut self) -> Result {
        for src in &arg().copy_from {
            self.context_copy_from_one(src)?;
        }
        Ok(())
    }

    /// Without a disk everything starts from scratch.
    pub fn context_load_fallback_metrics(&mut self) {
        let size = arg().sector_size;
        self.sector_size = if size > 0 { size } else { 512 };
        self.grain_size = determine_grain_size(self.sector_size);
        self.default_fs_sector_size = if size > 0 {
            size
        } else {
            DEFAULT_FILESYSTEM_SECTOR_SIZE
        };
    }

    fn context_open_mode(&self) -> OFlag {
        if self.dry_run {
            OFlag::O_RDONLY
        } else {
            OFlag::O_RDWR
        }
    }

    fn lock_operation(&self) -> libc::c_int {
        if self.dry_run {
            libc::LOCK_SH
        } else {
            libc::LOCK_EX
        }
    }

    fn open_and_lock(&mut self, node: &str) -> Result {
        if self.backing_fd.is_none() {
            self.backing_fd = Some(context_open_and_lock_backing_fd(
                node,
                self.lock_operation(),
                self.context_open_mode(),
            )?);
        }
        Ok(())
    }

    fn backing_fd_stat(&self) -> Result<nix::sys::stat::FileStat> {
        let fd = self.backing_fd.as_ref().ok_or(Errno::EBADF)?;
        fstat(fd)
    }

    /// The sector sizes for libfdisk and for file systems.
    fn detect_sector_size(&mut self) -> Result<(u32, u64)> {
        let node = self.node().to_owned();
        self.open_and_lock(&node)?;
        let st = self
            .backing_fd_stat()
            .map_err(|e| log_error_errno!(e, "Failed to stat {node}"))?;
        let kind = st.st_mode & libc::S_IFMT;

        // Don't probe the partition table if we are supposed to start from an empty disk.
        let from_empty = matches!(
            self.empty,
            EmptyMode::Require | EmptyMode::Force | EmptyMode::Create
        );
        if from_empty && kind == libc::S_IFREG {
            return Ok((512, DEFAULT_FILESYSTEM_SECTOR_SIZE));
        }

        let fd = self.backing_fd.as_ref().ok_or(Errno::EBADF)?;
        let (ssz, found) = probe_sector_size_prefer_ioctl(fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to probe sector size of '{node}'"))?;
        // Of a block device we know that it is its actual sector size, and not just the offset at
        // which we found the GPT header.
        if found && kind == libc::S_IFBLK {
            log_debug!("Probed sector size of {node} is {ssz} bytes.");
            return Ok((ssz, ssz.into()));
        }
        Ok((ssz, DEFAULT_FILESYSTEM_SECTOR_SIZE))
    }

    /// Whether the partition table is to be created, according to `--empty=`.
    #[expect(
        clippy::unreachable,
        reason = "the command line has a default, and the Varlink interface refuses \"unset\""
    )]
    fn starts_from_scratch(&self, c: &FdiskContext) -> Result<bool> {
        let node = self.node();
        let has_label = || {
            c.has_label().map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to determine whether disk {node} has a disk label"
                )
            })
        };
        let is_gpt = c.is_labeltype(FDISK_DISKLABEL_GPT);
        match self.empty {
            EmptyMode::Refuse if !is_gpt => {
                log_notice!("Disk {node} has no GPT disk label, not repartitioning.");
                Err(Errno::EHWPOISON)
            }
            EmptyMode::Refuse => Ok(false),
            EmptyMode::Require if has_label()? => {
                log_notice!("Disk {node} already has a disk label, refusing.");
                Err(Errno::EHWPOISON)
            }
            EmptyMode::Require => Ok(true),
            EmptyMode::Allow if !has_label()? => Ok(true),
            EmptyMode::Allow if !is_gpt => {
                log_notice!("Disk {node} has non-GPT disk label, not repartitioning.");
                Err(Errno::EHWPOISON)
            }
            EmptyMode::Allow => Ok(false),
            EmptyMode::Force | EmptyMode::Create => Ok(true),
            EmptyMode::Unset => unreachable!("the mode has a default by now"),
        }
    }

    /// Returns whether we start from scratch.
    pub fn context_load_partition_table(&mut self) -> Result<bool> {
        self.context_notify(ProgressPhase::LoadingTable, None, None);

        let node = self.node().to_owned();
        let c = FdiskContext::new()
            .map_err(|e| log_error_errno!(e, "Failed to create fdisk context"))?;

        let (secsz, fs_secsz) = match u32::try_from(arg().sector_size) {
            Ok(size) if size > 0 => (size, size.into()),
            _ => self.detect_sector_size()?,
        };
        c.save_user_sector_size(0, secsz)
            .map_err(|e| log_error_errno!(e, "Failed to set sector size"))?;

        let opened = if self.backing_fd.is_none() {
            let mode = self.context_open_mode() | OFlag::O_CLOEXEC;
            Some(
                open(node.as_str(), mode, Mode::empty())
                    .map_err(|e| log_error_errno!(e, "Failed to open backing node '{node}'"))?,
            )
        } else {
            None
        };
        let device = opened
            .as_ref()
            .or(self.backing_fd.as_ref())
            .ok_or(Errno::EBADF)?;

        if let Err(e) = c.assign_device_by_fd(device.as_fd(), &node, self.dry_run) {
            // This is how libfdisk refuses a file of size zero, which is fine if its size is to be
            // determined.
            if e == Errno::EINVAL && arg().size_auto {
                let st = fstat(device)
                    .map_err(|e| log_error_errno!(e, "Failed to stat block device '{node}'"))?;
                if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_size == 0 {
                    self.sector_size = c.get_sector_size();
                    self.default_fs_sector_size = fs_secsz;
                    self.grain_size = determine_grain_size(self.sector_size);
                    return Ok(true);
                }
            }
            return Err(log_error_errno!(e, "Failed to open device '{node}'"));
        }

        if self.backing_fd.is_none() {
            let path = format!("/proc/self/fd/{}", c.get_devfd().as_raw_fd());
            self.open_and_lock(&path)?;
        }

        // What libfdisk returns is in multiples of the sector size of the device, but the values we
        // use ourselves always are in bytes.
        let secsz = c.get_sector_size();
        verify_sector_size(secsz)?;
        let grainsz = determine_grain_size(secsz);
        log_debug!(
            "Sector size of device is {secsz} bytes. Using default filesystem sector size of {fs_secsz} and grain size of {grainsz}."
        );

        let from_scratch = self.starts_from_scratch(&c)?;
        let set_disk_uuid = || {
            c.set_disklabel_id(derive_uuid(self.seed, "disk-uuid"))
                .map_err(|e| log_error_errno!(e, "Failed to set GPT disk label"))
        };
        let mut left_boundary = u64::MAX;
        if from_scratch {
            c.create_disklabel("gpt")
                .map_err(|e| log_error_errno!(e, "Failed to create GPT disk label"))?;
            set_disk_uuid()?;
        } else {
            let disk_uuid = c
                .get_disklabel_id()
                .map_err(|e| log_error_errno!(e, "Failed to get current GPT disk label UUID"))?;
            if disk_uuid.is_null() {
                set_disk_uuid()?;
            }

            let t = read_partitions(&c)?;
            for p in t.iter().filter(|p| p.is_used()) {
                let start = self.assign_existing_partition(&c, &t, p, secsz, grainsz)?;
                left_boundary = left_boundary.min(start);
            }
            for id in self.ids() {
                if self.suppressed(id)
                    && self.partitions[id].exists()
                    && let Some(target) = self.partitions[id].supplement_for
                {
                    self.partitions[target].suppressing_supplement = false;
                }
            }
        }

        let first_lba = round_up_size(c.get_first_lba() * secsz, grainsz);
        let last_lba = round_down_size((c.get_last_lba() + 1) * secsz, grainsz);
        // Without partitions the whole disk is up for grabs, else what is left of the first one.
        let boundary = if left_boundary == u64::MAX {
            last_lba
        } else {
            round_down_size(left_boundary, grainsz)
        };
        if boundary > first_lba {
            self.context_add_free_area(boundary - first_lba, None);
        }

        self.start = first_lba;
        self.end = last_lba;
        self.total = c.get_nsectors() * secsz;
        self.sector_size = secsz;
        self.default_fs_sector_size = fs_secsz;
        self.grain_size = grainsz;
        self.fdisk_context = Some(c);
        self.fdisk_context_fd = opened;
        Ok(from_scratch)
    }

    /// Assigns an existing partition to the first definition of the right type that doesn't have one
    /// yet, or makes it a foreign one. Returns where it starts.
    fn assign_existing_partition(
        &mut self,
        c: &FdiskContext,
        t: &[FdiskPartition],
        p: &FdiskPartition,
        secsz: u64,
        grainsz: u64,
    ) -> Result<u64> {
        let e = read_entry(p, secsz)?;
        let (padding, _) = determine_current_padding(c, t, p, secsz, grainsz)?;

        let known = self.order.iter().copied().find(|&id| {
            let pp = &self.partitions[id];
            pp.type_.uuid == e.type_ && !pp.exists()
        });
        let id = known.unwrap_or_else(|| {
            let mut np = Partition::new();
            np.type_ = gpt_partition_type_from_uuid(e.type_);
            // Never touch foreign partitions: keep their UUID and label. Here, since --size=auto
            // reloads the table after context_acquire_partition_uuids_and_labels().
            np.new_uuid = e.uuid;
            np.new_label.clone_from(&e.label);
            self.append(np)
        });

        let pp = &mut self.partitions[id];
        pp.current_uuid = e.uuid;
        pp.current_size = e.size;
        pp.offset = e.start;
        pp.partno = p.get_partno() as u64;
        pp.current_label = e.label;
        pp.current_partition = Some(p.clone());
        pp.current_padding = padding;
        if padding > 0 {
            self.context_add_free_area(padding, Some(id));
        }
        Ok(e.start)
    }

    /// Drops everything we read off the block device, and what was calculated from it.
    pub fn context_unload_partition_table(&mut self) {
        for id in self.ids() {
            if self.partitions[id].is_foreign() {
                self.partition_unlink_and_free(id);
                continue;
            }

            let p = &mut self.partitions[id];
            p.dropped = false;
            p.current_size = u64::MAX;
            p.new_size = u64::MAX;
            p.current_padding = u64::MAX;
            p.new_padding = u64::MAX;
            p.partno = u64::MAX;
            p.offset = u64::MAX;
            p.current_partition = None;
            p.new_partition = None;
            p.padding_area = None;
            p.allocated_to_area = None;
            p.current_uuid = Id128::NULL;
            p.current_label = None;

            // A supplement is only ever un-suppressed if the existing table prevented us from
            // suppressing it.
            if let Some(target) = p.supplement_for {
                self.partitions[target].suppressing_supplement = true;
            }
        }

        self.start = u64::MAX;
        self.end = u64::MAX;
        self.total = u64::MAX;
        self.fdisk_context = None;
        self.fdisk_context_fd = None;
        self.context_free_free_areas();
    }
}
