//! Removing versions.

use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use std::os::fd::AsFd;

use sd_basic::dirent_util::read_entries_no_type;
use sd_basic::fs_util::rmdir_parents;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::rm_rf::{RemoveFlags, rm_rf, rm_rf_child};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_warning_errno,
};
use sd_shared::gpt::gpt_partition_type_uuid_to_string;
use sd_shared::log_error_synthetic;

use crate::sysupdate_instance::Instance;
use crate::sysupdate_partition::{PartitionChange, patch_partition};
use crate::sysupdate_resource::ResourceType;

use super::Transfer;

/// Removes what earlier runs left behind in the target directory, with our prefix for incomplete ones and the legacy one.
fn transfer_remove_temporary(t: &Transfer) {
    if !t.remove_temporary || t.target.resource_type == ResourceType::Partition {
        return;
    }
    let path = t.target.path();
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = match Dir::open(path, flags, Mode::empty()) {
        Ok(d) => d,
        Err(Errno::ENOENT) => return,
        Err(e) => {
            log_debug_errno!(e, "Failed to open target directory '{path}', ignoring");
            return;
        }
    };
    let entries = read_entries_no_type(&mut d).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to read target directory '{path}', ignoring");
        Vec::new()
    });
    for de in entries {
        let bytes = de.name.to_bytes();
        if !bytes.starts_with(b".#") && !bytes.starts_with(b".sysupdate.partial.") {
            continue;
        }
        let shown = de.name.to_string_lossy();
        let flags = RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME | RemoveFlags::CHMOD;
        let r = match de.name() {
            Some(name) => rm_rf_child(d.as_fd(), name, flags).map(drop),
            // Not one of ours, and rm_rf_child() takes text only.
            None => Err(Errno::EILSEQ),
        };
        match r {
            Ok(()) => log_debug!("Removed temporary resource instance '{path}/{shown}'."),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to remove temporary resource instance '{path}/{shown}', ignoring"
                );
            }
        }
    }
}

fn transfer_instance_vacuum(t: &mut Transfer, instance: &Instance) -> Result {
    if t.target.resource_type != ResourceType::Partition {
        let path = &instance.path;
        let flags = RemoveFlags::ROOT
            | RemoveFlags::PHYSICAL
            | RemoveFlags::SUBVOLUME
            | RemoveFlags::MISSING_OK
            | RemoveFlags::CHMOD;
        match rm_rf(path, flags) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to make room, deleting '{path}' failed"
                ));
            }
        }
        let _ = rmdir_parents(path, t.target.path());
        return Ok(());
    }

    let mut pinfo = instance.partition_info.clone();
    let mut change = PartitionChange::LABEL;
    // What we take for "no contents".
    pinfo.label = Some("_empty".to_string());
    // The slot has to have its original type again to be recognized as empty the next time.
    if (instance.is_partial || instance.is_pending)
        && let Some(partition_type) = &t.target.partition_type
    {
        pinfo.partition_type = partition_type.uuid;
        change |= PartitionChange::TYPE;
    }
    log_debug!(
        "Resetting partition '{}' to empty.",
        pinfo.device.as_deref().unwrap_or("(null)")
    );
    patch_partition(t.target.path(), &pinfo, change)?;
    t.target.n_empty += 1;
    Ok(())
}

fn is_protected(t: &Transfer, instance: &Instance, extra_protected_version: Option<&str>) -> bool {
    let version = instance.version();
    t.protected_versions.iter().any(|v| v == version) || extra_protected_version == Some(version)
}

/// Removes the partial and pending instances, unless they are protected. Partial ones are not worth protecting, as long as
/// downloads cannot be resumed.
fn vacuum_unfinished(t: &mut Transfer, extra_protected_version: Option<&str>) -> Result<i32> {
    let mut count = 0;
    let mut i = 0;
    while let Some(instance) = t.target.instances.get(i).cloned() {
        if !instance.is_pending && !instance.is_partial {
            i += 1;
            continue;
        }
        if instance.is_pending && is_protected(t, &instance, extra_protected_version) {
            log_debug!(
                "Version '{}' is pending but protected, not removing.",
                instance.version()
            );
            i += 1;
            continue;
        }
        log_info!(
            "{} Removing old {} '{}' ({}).",
            glyph(Glyph::Recycling),
            if instance.is_partial {
                "partial"
            } else {
                "pending"
            },
            instance.path,
            instance.resource_type
        );
        transfer_instance_vacuum(t, &instance)?;
        t.target.instances.remove(i);
        count += 1;
    }
    Ok(count)
}

/// How many instances a partition table can keep, if `space` slots shall be empty.
fn partition_limit(t: &Transfer, space: u64) -> Result<u64> {
    let (n_empty, n_instances) = (t.target.n_empty as u64, t.target.instances.len() as u64);
    let uuid = t
        .target
        .partition_type
        .as_ref()
        .map(|t| t.uuid)
        .unwrap_or_default();
    let partition_type = format!(
        "{} ({})",
        uuid.to_uuid_string(),
        gpt_partition_type_uuid_to_string(uuid).unwrap_or("(null)")
    );
    let patterns = t.target.patterns.join("|");
    let matching = if patterns.is_empty() {
        String::new()
    } else {
        format!(" and matching the expected pattern '{patterns}'")
    };

    if n_empty + n_instances < 2 {
        return Err(log_error_synthetic!(
            Errno::ENOSPC,
            "Partition table has less than two partition slots of the right type {partition_type}{matching}, refusing."
        ));
    }
    if space > n_empty + n_instances {
        return Err(log_error_synthetic!(
            Errno::ENOSPC,
            "Partition table does not have enough partition slots of right type {partition_type}{matching} for operation."
        ));
    }
    if space == n_empty + n_instances {
        return Err(log_error_synthetic!(
            Errno::ENOSPC,
            "Asked to empty all partition table slots of the right type {partition_type}, can't allow that. One instance must always remain."
        ));
    }
    Ok(n_instances.saturating_sub(space.saturating_sub(n_empty)))
}

/// Makes room for `space` new instances, `u64::MAX` means to delete all there are. `instances_max` is what overrides the
/// definition, `u64::MAX` if nothing does. Returns how many were removed.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream asserts the same about what the command line was checked for"
)]
pub fn transfer_vacuum(
    t: &mut Transfer,
    instances_max: u64,
    space: u64,
    extra_protected_version: Option<&str>,
) -> Result<i32> {
    transfer_remove_temporary(t);
    let mut count = vacuum_unfinished(t, extra_protected_version)?;

    // At least one is kept.
    let instances_max = if instances_max == u64::MAX {
        t.instances_max
    } else {
        instances_max
    };
    assert!(
        instances_max >= 1,
        "the maximum number of instances is at least 1"
    );
    let mut limit = if instances_max == u64::MAX {
        u64::MAX
    } else if space == u64::MAX {
        0
    } else if space > instances_max {
        return Err(log_error_synthetic!(
            Errno::ENOSPC,
            "Asked to delete more instances than total maximum allowed number of instances, refusing."
        ));
    } else if space == instances_max {
        return Err(log_error_synthetic!(
            Errno::ENOSPC,
            "Asked to delete all possible instances, can't allow that. One instance must always remain."
        ));
    } else {
        instances_max - space
    };
    if t.target.resource_type == ResourceType::Partition && space != u64::MAX {
        limit = limit.min(partition_limit(t, space)?);
    }

    while t.target.instances.len() as u64 > limit {
        // The oldest one that is not protected.
        let oldest = t.target.instances.iter().rposition(|i| {
            let protected = is_protected(t, i, extra_protected_version);
            if protected {
                log_debug!("Version '{}' is protected, not removing.", i.version());
            }
            !protected
        });
        let Some(p) = oldest else {
            break;
        };
        let oldest = t.target.instances[p].clone();
        log_info!(
            "{} Removing {} '{}' ({}).",
            glyph(Glyph::Recycling),
            if space == u64::MAX { "disabled" } else { "old" },
            oldest.path,
            oldest.resource_type
        );
        transfer_instance_vacuum(t, &oldest)?;
        t.target.instances.remove(p);
        count += 1;
    }
    Ok(count)
}
