//! `src/shared/snapshot-util.c`: throw-away copies of directory trees.

use nix::fcntl::AT_FDCWD;
use sd_basic::btrfs_util::{BtrfsSnapshotFlags, btrfs_subvol_snapshot_at};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::BlockSignals;
use sd_basic::tmpfile_util::{tempfn_random, tempfn_random_child};
use sd_basic::{Result, log_debug_errno};

use crate::discover_image::{ImagePathLock, image_path_lock};

/// Makes a copy next to the directory, or in it if it is a mount point. Returns the path and the locks,
/// which are exclusive, since the copy is ours alone.
pub fn create_ephemeral_snapshot(
    directory: &str,
    scope: RuntimeScope,
    read_only: bool,
) -> Result<(String, ImagePathLock)> {
    let is_mount_point = path_is_mount_point(directory).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine whether directory {directory} is mount point"
        )
    })?;
    let np = if is_mount_point {
        tempfn_random_child(Some(directory), Some("snapshot."))
    } else {
        tempfn_random(directory, Some("snapshot."))
    }
    .map_err(|e| log_debug_errno!(e, "Failed to generate name for directory snapshot"))?;

    let lock = image_path_lock(
        scope,
        &np,
        libc::LOCK_EX | libc::LOCK_NB,
        scope == RuntimeScope::System,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to lock {np}"))?;

    let mut flags = BtrfsSnapshotFlags::FALLBACK_COPY
        | BtrfsSnapshotFlags::FALLBACK_DIRECTORY
        | BtrfsSnapshotFlags::RECURSIVE
        | BtrfsSnapshotFlags::QUOTA
        | BtrfsSnapshotFlags::SIGINT;
    if read_only {
        flags |= BtrfsSnapshotFlags::READ_ONLY;
    }
    let _block = BlockSignals::new(&[libc::SIGINT])?;
    btrfs_subvol_snapshot_at(AT_FDCWD, directory, AT_FDCWD, &np, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to create snapshot {np} from {directory}"))?;
    Ok((np, lock))
}
