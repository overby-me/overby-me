//! Removing what was in the places of new partitions before.

use super::types::*;
use crate::arguments::arg;
use nix::fcntl::{FallocateFlags, fallocate};
use nix::sys::stat::fstat;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::log::LOG_ERR;
use sd_basic::{Errno, Result, log_error, log_error_errno_field, log_info};
use sd_dissect::libblkid::{
    BLKID_PARTS_MAGIC, BLKID_SUBLKS_BADCSUM, BLKID_SUBLKS_MAGIC, BlkidProbe,
};
use sd_shared::log_error_synthetic;
use std::os::fd::{AsRawFd, BorrowedFd};

fn blkdiscard(fd: BorrowedFd, start: u64, length: u64) -> Result {
    const BLKDISCARD: libc::Ioctl = 0x1277;
    let range = [start, length];
    // SAFETY: BLKDISCARD reads two numbers through the pointer, which is valid during the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), BLKDISCARD, range.as_ptr()) }).map(drop)
}

impl Context {
    /// Erases all signatures of file systems and partition tables that libblkid knows.
    pub fn context_wipe_range(&self, offset: u64, size: u64) -> Result {
        let probe = BlkidProbe::new(LOG_ERR)?;
        // The error of libblkid is not shown, as in C, whose messages have no %m.
        probe
            .set_device(self.fdisk().get_devfd(), offset, size)
            .inspect_err(|_| log_error!("Failed to allocate device probe for wiping."))?;
        probe
            .enable_superblocks(true)
            .and_then(|()| probe.set_superblocks_flags(BLKID_SUBLKS_MAGIC | BLKID_SUBLKS_BADCSUM))
            .and_then(|()| probe.enable_partitions(true))
            .and_then(|()| probe.set_partitions_flags(BLKID_PARTS_MAGIC))
            .inspect_err(|_| {
                log_error!("Failed to enable superblock and partition probing.");
            })?;

        while probe.do_probe().inspect_err(|e| {
            log_error_errno_field!(e, "Failed to probe for file systems.");
        })? {
            probe.do_wipe(false).inspect_err(|e| {
                log_error_errno_field!(e, "Failed to wipe file system signature.");
            })?;
        }
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "a safety check of upstream: better crash than lose data"
    )]
    fn context_wipe_partition(&self, id: PartitionId) -> Result {
        let p = &self.partitions[id];
        assert!(!p.exists(), "never wipe existing partitions");
        assert!(
            p.offset != u64::MAX && p.new_size != u64::MAX,
            "the partition has a place"
        );

        self.context_wipe_range(p.offset, p.new_size)?;
        log_info!(
            "Successfully wiped file system signatures from future partition {}.",
            p.partno
        );
        Ok(())
    }

    /// Returns whether there was something to discard. `EOPNOTSUPP` if the storage cannot do it.
    pub fn context_discard_range(&self, offset: u64, size: u64) -> Result<bool> {
        if size == 0 {
            return Ok(false);
        }
        let unify = |e| {
            if errno_is_not_supported(e) {
                Errno::EOPNOTSUPP
            } else {
                e
            }
        };

        let fd = self.fdisk().get_devfd();
        match fstat(fd)?.st_mode & libc::S_IFMT {
            libc::S_IFREG => {
                let flags =
                    FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
                let (offset, size) = (
                    i64::try_from(offset).ok().ok_or(Errno::EFBIG)?,
                    i64::try_from(size).ok().ok_or(Errno::EFBIG)?,
                );
                fallocate(fd, flags, offset, size).map_err(unify)?;
                Ok(true)
            }
            libc::S_IFBLK => {
                let start = round_up_size(offset, self.sector_size);
                let end = offset.checked_add(size).ok_or(Errno::ERANGE)?;
                if end <= start {
                    return Ok(false);
                }
                let length = round_down_size(end - start, self.sector_size);
                if length == 0 {
                    return Ok(false);
                }
                blkdiscard(fd, start, length).map_err(unify)?;
                Ok(true)
            }
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "a safety check of upstream: better crash than lose data"
    )]
    fn context_discard_partition(&mut self, id: PartitionId) -> Result {
        let p = &self.partitions[id];
        let partno = p.partno;
        assert!(!p.exists(), "never discard existing partitions");
        assert!(
            p.offset != u64::MAX && p.new_size != u64::MAX,
            "the partition has a place"
        );

        if !arg().discard {
            return Ok(());
        }
        match self.context_discard_range(p.offset, p.new_size) {
            Err(Errno::EOPNOTSUPP) => log_info!(
                "Storage does not support discard, not discarding data in future partition {partno}."
            ),
            // https://bugzilla.kernel.org/show_bug.cgi?id=211167
            Err(Errno::EBUSY) => log_info!(
                "Block device is busy, not discarding partition {partno} because it probably is mounted."
            ),
            Ok(false) => log_info!("Partition {partno} too short for discard, skipping."),
            Err(e) => {
                log_error!("Failed to discard data for future partition {partno}.");
                return Err(e);
            }
            Ok(true) => {
                log_info!("Successfully discarded data from future partition {partno}.");
                self.partitions[id].discarded = true;
            }
        }
        Ok(())
    }

    /// Without a partition this is about the gap at the beginning of the disk.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "a safety check of upstream: better crash than lose data"
    )]
    fn context_discard_gap_after(&self, id: Option<PartitionId>) -> Result {
        if !arg().discard {
            return Ok(());
        }
        let p = id.map(|id| &self.partitions[id]);
        assert!(
            p.is_none_or(|p| p.offset != u64::MAX && p.new_size != u64::MAX),
            "the partition has a place"
        );

        let gap = match p {
            Some(p) => p.offset + p.new_size,
            // Not the start of the context, which is rounded up to the grain, since existing
            // partitions may be before that.
            None => self.fdisk().get_first_lba() * self.sector_size,
        };
        let next = self
            .iter()
            .filter(|q| !q.dropped && q.offset != u64::MAX && q.offset >= gap)
            .map(|q| q.offset)
            .min();
        let next = match next {
            Some(next) => next,
            None => {
                let end = (self.fdisk().get_last_lba() + 1) * self.sector_size;
                if gap > end {
                    return Err(log_error_synthetic!(
                        Errno::EIO,
                        "Partition end beyond disk end."
                    ));
                }
                end
            }
        };

        let place = match p {
            Some(p) => format!("after partition {}", p.partno),
            None => "at beginning of disk".into(),
        };
        match self.context_discard_range(gap, next - gap) {
            Err(Errno::EOPNOTSUPP) => {
                log_info!("Storage does not support discard, not discarding gap {place}.");
            }
            Ok(false) => {}
            Err(e) => {
                log_error!("Failed to discard gap {place}.");
                return Err(e);
            }
            Ok(true) => log_info!("Successfully discarded gap {place}."),
        }
        Ok(())
    }

    pub fn partition_defer(&self, p: &Partition) -> bool {
        partition_type_defer(&p.type_)
            || (self.defer_partitions_empty && p.new_label.as_deref() == Some("_empty"))
            || (self.defer_partitions_factory_reset && p.factory_reset)
    }

    /// For all partitions we are about to create. If we start from scratch the whole block device is
    /// discarded in one go early on instead.
    pub fn context_wipe_and_discard(&mut self) -> Result {
        if self.empty == EmptyMode::Create {
            return Ok(());
        }
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.allocated_to_area.is_none() || self.partition_defer(p) {
                continue;
            }
            self.context_notify(
                ProgressPhase::WipingPartition,
                p.definition_path.as_deref(),
                None,
            );
            self.context_wipe_partition(id)?;
            if !self.from_scratch {
                self.context_discard_partition(id)?;
                self.context_discard_gap_after(Some(id))?;
            }
        }
        if !self.from_scratch {
            self.context_discard_gap_after(None)?;
        }
        Ok(())
    }
}
