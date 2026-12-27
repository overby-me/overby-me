//! `src/sysupdate/sysupdate-partition.c`: partitions as slots for versions.

use std::os::fd::BorrowedFd;

use nix::errno::Errno;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::gpt::{SD_GPT_FLAG_GROWFS, SD_GPT_FLAG_NO_AUTO, SD_GPT_FLAG_READ_ONLY};
use sd_basic::id128::{Id128, sd_id128_get_app_specific};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Result, log_error, log_error_errno};
use sd_dissect::fdisk_util::{FDISK_DISKLABEL_GPT, FdiskContext, FdiskPartition, dlopen_fdisk};
use sd_shared::gpt::gpt_partition_type_from_uuid;
use sd_shared::log_error_synthetic;

// The keys to derive the types of partitions whose transfer is not finished from the original type. That way neither
// state takes space away from the label.
const GPT_SYSUPDATE_PARTIAL_APP_ID: Id128 = Id128::make("accfa0c2da24460a9fc90bb8fc785219");
const GPT_SYSUPDATE_PENDING_APP_ID: Id128 = Id128::make("80f3d61e238343b981f5ce3793f47d4c");

pub fn gpt_partition_type_uuid_for_sysupdate_partial(id: Id128) -> Result<Id128> {
    sd_id128_get_app_specific(id, GPT_SYSUPDATE_PARTIAL_APP_ID)
}

pub fn gpt_partition_type_uuid_for_sysupdate_pending(id: Id128) -> Result<Id128> {
    sd_id128_get_app_specific(id, GPT_SYSUPDATE_PENDING_APP_ID)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PartitionChange: u32 {
        const FLAGS = 1 << 0;
        const NO_AUTO = 1 << 1;
        const READ_ONLY = 1 << 2;
        const GROWFS = 1 << 3;
        const UUID = 1 << 4;
        const LABEL = 1 << 5;
        const TYPE = 1 << 6;
    }
}

/// Positions in bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionInfo {
    /// `usize::MAX` if there is no partition.
    pub partno: usize,
    pub start: u64,
    pub size: u64,
    pub flags: u64,
    pub partition_type: Id128,
    pub uuid: Id128,
    pub label: Option<String>,
    /// This might not exist, if we operate on an image file.
    pub device: Option<String>,
    pub no_auto: bool,
    pub read_only: bool,
    pub growfs: bool,
}

impl Default for PartitionInfo {
    fn default() -> Self {
        Self {
            partno: usize::MAX,
            start: u64::MAX,
            size: u64::MAX,
            flags: 0,
            partition_type: Id128::default(),
            uuid: Id128::default(),
            label: None,
            device: None,
            no_auto: false,
            read_only: false,
            growfs: false,
        }
    }
}

/// `None` for an entry that is not used.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream asserts the same about what libfdisk returns"
)]
fn read_partition_info(
    c: &FdiskContext,
    p: Result<FdiskPartition>,
) -> Result<Option<PartitionInfo>> {
    let p = p.inspect_err(|_e| log_error!("Failed to read partition metadata."))?;
    if !p.is_used() {
        return Ok(None);
    }
    if !p.has_partno() || !p.has_start() || !p.has_size() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Found a partition without a number, position or size."
        ));
    }

    let ssz = c.get_sector_size();
    let (start, size) = (p.get_start(), p.get_size());
    assert!(
        start <= u64::MAX / ssz && size <= u64::MAX / ssz,
        "a partition cannot be larger than what fits into 64 bits"
    );

    let Some(label) = p.get_name() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Found a partition without a label."
        ));
    };
    let ptid = p
        .get_type()
        .map_err(|e| log_error_errno!(e, "Failed to read partition type UUID"))?;
    let id = p
        .get_uuid()
        .map_err(|e| log_error_errno!(e, "Failed to read partition UUID"))?;
    let flags = p
        .get_attrs()
        .map_err(|e| log_error_errno!(e, "Failed to get partition flags"))?;
    let device = p
        .get_device(c)
        .map_err(|e| log_error_errno!(e, "Failed to get partition device name"))?;

    let t = gpt_partition_type_from_uuid(ptid);
    Ok(Some(PartitionInfo {
        partno: p.get_partno(),
        start: start * ssz,
        size: size * ssz,
        flags,
        partition_type: ptid,
        uuid: id,
        label: Some(label),
        device,
        no_auto: flags & SD_GPT_FLAG_NO_AUTO != 0 && t.knows_no_auto(),
        read_only: flags & SD_GPT_FLAG_READ_ONLY != 0 && t.knows_read_only(),
        growfs: flags & SD_GPT_FLAG_GROWFS != 0 && t.knows_growfs(),
    }))
}

fn open_gpt(device: &str, read_only: bool) -> Result<FdiskContext> {
    dlopen_fdisk(LOG_DEBUG)?;
    FdiskContext::new_at(AT_FDCWD, Some(device), read_only, None)
        .map_err(|e| log_error_errno!(e, "Failed to create fdisk context from '{device}'"))
}

fn verify_gpt(c: &FdiskContext, device: &str) -> Result {
    if !c.is_labeltype(FDISK_DISKLABEL_GPT) {
        return Err(log_error_synthetic!(
            Errno::EHWPOISON,
            "Disk {device} has no GPT disk label, not suitable."
        ));
    }
    Ok(())
}

/// What is in the partition table, without the entries that are not used.
pub(crate) fn read_partitions(device: &str) -> Result<Vec<PartitionInfo>> {
    let c = open_gpt(device, true)?;
    verify_gpt(&c, device)?;
    let table = c
        .get_partitions()
        .map_err(|e| log_error_errno!(e, "Failed to acquire partition table"))?;
    table
        .into_iter()
        .filter_map(|p| read_partition_info(&c, p).transpose())
        .collect()
}

pub fn find_suitable_partition(
    device: &str,
    space: u64,
    partition_type: Option<Id128>,
) -> Result<PartitionInfo> {
    let mut smallest: Option<PartitionInfo> = None;
    for pinfo in read_partitions(device)? {
        if partition_type.is_some_and(|t| pinfo.partition_type != t) {
            continue;
        }
        let used = pinfo.label.as_deref() != Some("_empty");
        let too_small = space != u64::MAX && pinfo.size < space;
        let found_smaller = smallest.as_ref().is_some_and(|s| s.size <= pinfo.size);
        if !used && !too_small && !found_smaller {
            smallest = Some(pinfo);
        }
    }
    smallest.ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENOSPC,
            "No available partition of a suitable size found."
        )
    })
}

/// Keeps udev from reading the device while we make changes. The kernel releases the lock when the descriptor is
/// closed, i.e. together with the fdisk context.
fn lock_device(fd: BorrowedFd<'_>) -> Result {
    use std::os::fd::AsRawFd;
    // SAFETY: the call has no pointers.
    Errno::result(unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX) }).map(drop)
}

pub fn patch_partition(device: &str, info: &PartitionInfo, change: PartitionChange) -> Result {
    if change.is_empty() {
        return Ok(());
    }
    let c = open_gpt(device, false)?;
    lock_device(c.get_devfd())
        .map_err(|e| log_error_errno!(e, "Failed to lock block device '{device}'"))?;
    verify_gpt(&c, device)?;

    let pa = c.get_partition(info.partno).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to read partition {} of GPT label of '{device}'",
            info.partno
        )
    })?;

    if change.contains(PartitionChange::LABEL) {
        pa.set_name(info.label.as_deref().unwrap_or_default())
            .map_err(|e| log_error_errno!(e, "Failed to update partition label"))?;
    }
    if change.contains(PartitionChange::UUID) {
        pa.set_uuid(info.uuid)
            .map_err(|e| log_error_errno!(e, "Failed to update partition UUID"))?;
    }
    if change.contains(PartitionChange::TYPE) {
        pa.set_type(info.partition_type)
            .map_err(|e| log_error_errno!(e, "Failed to update partition type"))?;
    }

    // Tweak a flag only if the partition type supports it.
    let t = gpt_partition_type_from_uuid(info.partition_type);
    let tweaks = [
        (
            change.contains(PartitionChange::NO_AUTO) && t.knows_no_auto(),
            SD_GPT_FLAG_NO_AUTO,
            info.no_auto,
        ),
        (
            change.contains(PartitionChange::READ_ONLY) && t.knows_read_only(),
            SD_GPT_FLAG_READ_ONLY,
            info.read_only,
        ),
        (
            change.contains(PartitionChange::GROWFS) && t.knows_growfs(),
            SD_GPT_FLAG_GROWFS,
            info.growfs,
        ),
    ];
    let tweak = |flags: u64| {
        tweaks
            .iter()
            .filter(|(enabled, ..)| *enabled)
            .fold(
                flags,
                |flags, (_, flag, on)| {
                    if *on { flags | flag } else { flags & !flag }
                },
            )
    };
    let new_flags = if change.contains(PartitionChange::FLAGS) {
        Some(tweak(info.flags))
    } else if tweaks.iter().any(|(enabled, ..)| *enabled) {
        let old_flags = pa
            .get_attrs()
            .map_err(|e| log_error_errno!(e, "Failed to get old partition flags"))?;
        Some(tweak(old_flags)).filter(|new_flags| *new_flags != old_flags)
    } else {
        None
    };
    if let Some(flags) = new_flags {
        pa.set_attrs(flags)
            .map_err(|e| log_error_errno!(e, "Failed to update partition flags"))?;
    }

    c.set_partition(info.partno, &pa)
        .map_err(|e| log_error_errno!(e, "Failed to update partition"))?;
    c.write_disklabel()
        .map_err(|e| log_error_errno!(e, "Failed to write updated partition table"))
}
