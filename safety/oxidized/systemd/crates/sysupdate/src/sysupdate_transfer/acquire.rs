//! Getting a version from the source, and putting it into place.

use nix::sys::stat::{FchmodatFlags, Mode, UtimensatFlags, fchmodat, utimensat};
use nix::sys::time::TimeSpec;

use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fs_util::symlink_atomic;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::gpt::partition_designator_is_verity_sig;
use sd_basic::hexdecoct::hexmem;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::path_util::{
    path_extract_directory, path_is_absolute, path_is_safe, path_join, path_make_relative,
    path_split_prefix_filename,
};
use sd_basic::sync_util::{fsync_path_and_parent_at, syncfs_path};
use sd_basic::time::{USEC_INFINITY, timespec_store};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info};
use sd_shared::gpt::gpt_partition_label_valid;
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::log_error_synthetic;

use crate::sysupdate::Context;
use crate::sysupdate_cleanup::context_installdb_record;
use crate::sysupdate_instance::{Instance, InstanceMetadata};
use crate::sysupdate_partition::{PartitionChange, find_suitable_partition, patch_partition};
use crate::sysupdate_pattern::pattern_format;
use crate::sysupdate_resource::{
    ResourceSide, ResourceType, SYSTEMD_PULL_PATH, derived_partition_types, resource_find_instance,
};

use super::Transfer;
use super::callout::{TransferProgress, run_callout};

const SYSTEMD_IMPORT_PATH: &str = "/usr/lib/systemd/systemd-import";
const SYSTEMD_IMPORT_FS_PATH: &str = "/usr/lib/systemd/systemd-import-fs";

/// What is configured for the transfer comes before what the source instance says.
fn compile_pattern_fields(t: &Transfer, i: &Instance) -> InstanceMetadata {
    let known = |v: u64| Some(v).filter(|v| *v != u64::MAX);
    let m = &i.metadata;
    // An archive has its own mode and mtime, which are not to be patched.
    let is_tar = i.resource_type.is_tar();
    InstanceMetadata {
        version: m.version.clone(),
        partition_uuid: t.partition_uuid.or(m.partition_uuid),
        partition_flags: t.partition_flags.or(m.partition_flags),
        mtime: if is_tar { USEC_INFINITY } else { m.mtime },
        mode: t.mode.or(if is_tar { None } else { m.mode }),
        size: m.size,
        tries_done: known(t.tries_done).or(known(m.tries_done)).unwrap_or(0),
        tries_left: known(t.tries_left).or(known(m.tries_left)).unwrap_or(3),
        no_auto: t.no_auto.or(m.no_auto),
        read_only: t.read_only.or(m.read_only),
        growfs: t.growfs.or(m.growfs),
        sha256sum: m.sha256sum,
    }
}

/// Builds the names of the target, and returns what they are made of. This is all there is to do for instances that are
/// pending already, for which transfer_acquire_instance() is skipped.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertion that nothing calls this twice"
)]
pub fn transfer_compute_temporary_paths(
    t: &mut Transfer,
    i: &Instance,
) -> Result<InstanceMetadata> {
    assert!(
        t.final_path.is_none()
            && t.temporary_partial_path.is_none()
            && t.temporary_pending_path.is_none()
            && t.final_partition_label.is_none(),
        "the paths are computed only once"
    );

    let f = compile_pattern_fields(t, i);
    let formatted_pattern = pattern_format(&t.target.patterns[0], &f)
        .map_err(|e| log_error_errno!(e, "Failed to format target pattern"))?;

    if t.target.resource_type.is_filesystem() {
        if !path_is_safe(&formatted_pattern) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Formatted pattern is not suitable as file name, refusing: {formatted_pattern}"
            ));
        }
        let final_path = path_join(&[t.target.path(), &formatted_pattern]);
        // Where the resource is as long as it is acquired, and then until it is installed.
        let (final_dir, final_filename, _) = path_split_prefix_filename(&final_path)
            .map_err(|e| log_error_errno!(e, "Failed to parse path"))?;
        let final_dir = final_dir.unwrap_or_default();
        let temporary =
            |state: &str| path_join(&[&final_dir, &format!(".sysupdate.{state}.{final_filename}")]);
        t.temporary_partial_path = Some(temporary("partial"));
        t.temporary_pending_path = Some(temporary("pending"));
        t.final_path = Some(final_path);
    } else {
        if !gpt_partition_label_valid(&formatted_pattern) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Formatted pattern is not suitable as GPT partition label, refusing: {formatted_pattern}"
            ));
        }
        let uuid = t
            .target
            .partition_type
            .as_ref()
            .map(|t| t.uuid)
            .unwrap_or_default();
        (t.partition_type_partial, t.partition_type_pending) = derived_partition_types(uuid)?;
        t.final_partition_label = Some(formatted_pattern);
    }
    Ok(f)
}

/// Whether to fill up the rest of the partition with zeroes. By default this is done for verity signatures only. They are
/// JSON objects, which nothing but NUL bytes may follow, and what we install comes without that padding. So the tail of a
/// longer signature that was there before would survive after the new one.
fn transfer_zero_fill(t: &Transfer) -> bool {
    t.zero_fill.unwrap_or_else(|| {
        t.target
            .partition_type
            .as_ref()
            .and_then(|t| t.designator)
            .is_some_and(partition_designator_is_verity_sig)
    })
}

/// Marks a partition as taken. Its name is what messages mention.
fn claim_partition(t: &mut Transfer, i: &Instance) -> Result<String> {
    t.partition_info = find_suitable_partition(
        t.target.path(),
        i.metadata.size,
        t.target.partition_type.as_ref().map(|t| t.uuid),
    )?;
    let device = t.partition_info.device.clone().unwrap_or_default();

    t.partition_info.label.clone_from(&t.final_partition_label);
    t.partition_info.partition_type = t.partition_type_partial;
    t.partition_change = PartitionChange::LABEL | PartitionChange::TYPE;
    log_debug!(
        "Marking partition '{device}' as partial (label='{}', type={}).",
        t.partition_info.label.as_deref().unwrap_or_default(),
        t.partition_info.partition_type.to_uuid_string()
    );
    patch_partition(t.target.path(), &t.partition_info, t.partition_change)?;
    Ok(device)
}

/// Lets the tool for this kind of source do the work. It also decompresses, makes sparse files, and is sandboxed.
fn copy_instance(
    t: &Transfer,
    i: &Instance,
    partial_path: &str,
    sync: bool,
    callback: TransferProgress,
) -> Result {
    use ResourceType as T;
    let to_partition = t.target.resource_type == T::Partition;
    let offset = t.partition_info.start.to_string();
    let max_size = t.partition_info.size.to_string();
    let digest = i.metadata.sha256sum.map(hexmem).unwrap_or_default();

    let sync = if sync { "--sync=yes" } else { "--sync=no" };
    let subvolume = if t.target.resource_type == T::Subvolume {
        "--btrfs-subvol=yes"
    } else {
        "--btrfs-subvol=no"
    };
    let zero_fill = if to_partition && transfer_zero_fill(t) {
        "--zero-fill=yes"
    } else {
        "--zero-fill=no"
    };
    let partition = [
        "--offset",
        &offset,
        "--size-max",
        &max_size,
        zero_fill,
        sync,
        &i.path,
        t.target.path(),
    ];
    let file = [sync, &i.path, partial_path];

    // --direct: just the specified file or URL, nothing else.
    let (name, mut cmdline) = match i.resource_type {
        T::RegularFile | T::Partition => (
            "(sd-import-raw)",
            vec![SYSTEMD_IMPORT_PATH, "raw", "--direct"],
        ),
        T::Directory | T::Subvolume => (
            "(sd-import-fs)",
            vec![SYSTEMD_IMPORT_FS_PATH, "run", "--direct"],
        ),
        T::Tar => (
            "(sd-import-tar)",
            vec![SYSTEMD_IMPORT_PATH, "tar", "--direct"],
        ),
        T::UrlFile => (
            "(sd-pull-raw)",
            vec![SYSTEMD_PULL_PATH, "raw", "--direct", "--verify", &digest],
        ),
        T::UrlTar => (
            "(sd-pull-tar)",
            vec![SYSTEMD_PULL_PATH, "tar", "--direct", "--verify", &digest],
        ),
    };
    match i.resource_type {
        _ if to_partition => cmdline.extend(partition),
        T::RegularFile | T::Partition | T::UrlFile => cmdline.extend(file),
        T::UrlTar => cmdline.extend([subvolume, sync, &i.path, partial_path]),
        T::Directory | T::Subvolume | T::Tar => {
            cmdline.extend([sync, subvolume, &i.path, partial_path]);
        }
    }
    run_callout(name, &cmdline, callback)
}

fn install_flags(t: &Transfer) -> InstallFileFlags {
    let mut flags = InstallFileFlags::REPLACE;
    if t.install_read_only == Some(true) {
        flags |= InstallFileFlags::READ_ONLY;
    }
    flags
        | if t.target.resource_type == ResourceType::RegularFile {
            InstallFileFlags::FSYNC_FULL
        } else {
            InstallFileFlags::SYNCFS
        }
}

/// Sets the attributes of a new file or directory, and moves it to where it waits for installation.
fn finish_file(t: &mut Transfer, f: &InstanceMetadata, partial: &str, sync: bool) -> Result {
    let mut need_sync = false;
    if f.mtime != USEC_INFINITY {
        let ts = TimeSpec::from(timespec_store(f.mtime));
        utimensat(AT_FDCWD, partial, &ts, &ts, UtimensatFlags::NoFollowSymlink)
            .map_err(|e| log_error_errno!(e, "Failed to adjust mtime of '{partial}'"))?;
        need_sync = true;
    }
    if let Some(mode) = f.mode {
        let mode = Mode::from_bits_truncate(mode);
        // Older kernels do not know the flag. Following is less safe, but we do not make symlinks here.
        match fchmodat(AT_FDCWD, partial, mode, FchmodatFlags::NoFollowSymlink) {
            Err(e) if errno_is_not_supported(e) => {
                fchmodat(AT_FDCWD, partial, mode, FchmodatFlags::FollowSymlink)
            }
            r => r,
        }
        .map_err(|e| log_error_errno!(e, "Failed to adjust mode of '{partial}'"))?;
        need_sync = true;
    }
    if sync && need_sync {
        if t.target.resource_type == ResourceType::RegularFile {
            fsync_path_and_parent_at(AT_FDCWD, partial)
        } else {
            syncfs_path(AT_FDCWD, partial)
        }
        .map_err(|e| {
            log_error_errno!(e, "Failed to synchronize file system backing '{partial}'")
        })?;
    }

    t.install_read_only = f.read_only;

    let pending = t.temporary_pending_path.as_deref().unwrap_or_default();
    log_debug!("Renaming resource instance '{partial}' to '{pending}'.");
    install_file(AT_FDCWD, partial, AT_FDCWD, Some(pending), install_flags(t))
        .map_err(|e| log_error_errno!(e, "Failed to move '{pending}' into pending place"))
}

/// Sets the attributes of a partition that is complete, and marks it as waiting for installation.
fn finish_partition(t: &mut Transfer, f: &InstanceMetadata) -> Result {
    t.partition_info.partition_type = t.partition_type_pending;
    t.partition_change = PartitionChange::TYPE;
    if let Some(uuid) = f.partition_uuid {
        t.partition_info.uuid = uuid;
        t.partition_change |= PartitionChange::UUID;
    }
    if let Some(flags) = f.partition_flags {
        t.partition_info.flags = flags;
        t.partition_change |= PartitionChange::FLAGS;
    }
    if let Some(no_auto) = f.no_auto {
        t.partition_info.no_auto = no_auto;
        t.partition_change |= PartitionChange::NO_AUTO;
    }
    if let Some(read_only) = f.read_only {
        t.partition_info.read_only = read_only;
        t.partition_change |= PartitionChange::READ_ONLY;
    }
    if let Some(growfs) = f.growfs {
        t.partition_info.growfs = growfs;
        t.partition_change |= PartitionChange::GROWFS;
    }
    log_debug!(
        "Marking partition '{}' as pending (type={}).",
        t.partition_info.device.as_deref().unwrap_or("(null)"),
        t.partition_info.partition_type.to_uuid_string()
    );
    patch_partition(t.target.path(), &t.partition_info, t.partition_change)
}

pub fn transfer_acquire_instance(
    t: &mut Transfer,
    i: &Instance,
    f: &InstanceMetadata,
    sync: bool,
    callback: TransferProgress,
) -> Result {
    if let Some(existing) = resource_find_instance(&t.target, i.version()) {
        if existing.is_partial || existing.is_pending {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Failed to acquire '{}', instance is already partial or pending in the target.",
                i.path
            ));
        }
        log_info!("No need to acquire '{}', already installed.", i.path);
        return Ok(());
    }

    let is_filesystem = t.target.resource_type.is_filesystem();
    let partial = t.temporary_partial_path.clone().unwrap_or_default();
    let place = if is_filesystem {
        for path in [
            &t.temporary_partial_path,
            &t.temporary_pending_path,
            &t.final_path,
        ] {
            mkdir_parents(path.as_deref().unwrap_or_default(), 0o755)
                .map_err(|e| log_error_errno!(e, "Cannot create target directory"))?;
        }
        t.final_path.clone().unwrap_or_default()
    } else {
        claim_partition(t, i)?
    };

    log_info!(
        "{} Acquiring {} {} {place}...",
        glyph(Glyph::Download),
        i.path,
        glyph(Glyph::ArrowRight)
    );
    // Else we could not validate the download.
    if i.resource_type.is_url() && i.metadata.sha256sum.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "SHA256 checksum not known for download '{}', refusing.",
            i.path
        ));
    }
    copy_instance(t, i, &partial, sync, callback)?;

    if is_filesystem {
        finish_file(t, f, &partial, sync)?;
    } else {
        finish_partition(t, f)?;
    }
    log_info!("Successfully acquired '{}'.", i.path);
    Ok(())
}

pub fn transfer_process_partial_and_pending_instance(t: &mut Transfer, i: &Instance) -> Result {
    log_debug!("transfer_process_partial_and_pending_instance {}", i.path);
    if resource_find_instance(&t.target, i.version()).is_some_and(|existing| !existing.is_pending) {
        log_info!(
            "Resource '{}' instance is already in the target but is not pending.",
            i.path
        );
        return Ok(());
    }
    transfer_compute_temporary_paths(t, i)?;
    // The partition was found and claimed when it was acquired.
    if t.target.resource_type == ResourceType::Partition {
        t.partition_info = i.partition_info.clone();
    }
    Ok(())
}

/// `CurrentSymlink=`
fn update_current_symlink(t: &Transfer, current_symlink: &str, root: Option<&str>) -> Result {
    let is_absolute = path_is_absolute(current_symlink);
    let mut link_path = if is_absolute {
        current_symlink.to_string()
    } else {
        path_join(&[t.target.path(), current_symlink])
    };
    if let Some(root) = root.filter(|_| is_absolute) {
        let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT | ChaseFlags::TRIGGER_AUTOFS;
        link_path = chase(&link_path, Some(root), flags)
            .map_err(|e| {
                log_error_errno!(e, "Failed to resolve current symlink path '{link_path}'")
            })?
            .path;
    }

    let link_target = if t.target.resource_type.is_filesystem() {
        &t.final_path
    } else {
        &t.partition_info.device
    };
    let Some(link_target) = link_target else {
        return Ok(());
    };
    let parent = path_extract_directory(&link_path).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to extract directory of target path '{link_path}'"
        )
    })?;
    let relative = path_make_relative(&parent, link_target).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to make symlink path '{link_target}' relative to '{parent}'"
        )
    })?;
    mkdir_parents(&link_path, 0o755).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to create directory for current symlink '{link_path}'"
        )
    })?;
    let arrow = glyph(Glyph::ArrowRight);
    symlink_atomic(&relative, &link_path).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to update current symlink '{link_path}' {arrow} '{relative}'"
        )
    })?;
    log_info!("Updated symlink '{link_path}' {arrow} '{relative}'.");
    Ok(())
}

/// The transfer is not in the context meanwhile, which is there for the install database.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertion about the caller"
)]
pub fn transfer_install_instance(c: &mut Context, t: &mut Transfer, i: &Instance) -> Result {
    assert!(
        i.is_pending || i.side == ResourceSide::Source,
        "only what is not in place yet can be installed"
    );
    let null = |s: &Option<String>| s.clone().unwrap_or_else(|| "(null)".to_string());
    log_debug!(
        "transfer_install_instance {} {} {} {}",
        i.path,
        null(&t.temporary_pending_path),
        null(&t.final_partition_label),
        t.partition_change.bits()
    );

    if let Some(pending) = t.temporary_pending_path.clone() {
        let final_path = t.final_path.as_deref().unwrap_or_default();
        install_file(
            AT_FDCWD,
            &pending,
            AT_FDCWD,
            Some(final_path),
            install_flags(t),
        )
        .map_err(|e| log_error_errno!(e, "Failed to move '{final_path}' into place"))?;
        log_info!(
            "Successfully installed '{}' ({}) as '{final_path}' ({}).",
            i.path,
            i.resource_type,
            t.target.resource_type
        );
        t.temporary_pending_path = None;
        let _ = context_installdb_record(c, t.target.path(), &t.target.patterns);
    }

    if t.final_partition_label.is_some() {
        t.partition_info.label.clone_from(&t.final_partition_label);
        // The original type says that the partition is complete.
        t.partition_info.partition_type = t
            .target
            .partition_type
            .as_ref()
            .map(|t| t.uuid)
            .unwrap_or_default();
        t.partition_change = PartitionChange::LABEL | PartitionChange::TYPE;
        patch_partition(t.target.path(), &t.partition_info, t.partition_change)?;
        log_info!(
            "Successfully installed '{}' ({}) as '{}' ({}).",
            i.path,
            i.resource_type,
            null(&t.partition_info.device),
            t.target.resource_type
        );
    }

    match &t.current_symlink {
        Some(current_symlink) => update_current_symlink(t, current_symlink, c.root.as_deref()),
        None => Ok(()),
    }
}
