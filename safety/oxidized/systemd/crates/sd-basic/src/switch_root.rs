use crate::base_filesystem::base_filesystem_create_fd;
use crate::chase::{ChaseFlags, chase};
use crate::fd_util::AT_FDCWD;
use crate::libmount_util::libmount_parse_mountinfo;
use crate::log::LOG_ERR;
use crate::mkdir::mkdir_p_label;
use crate::mount_util::{fd_make_mount_point, mount_nofollow_verbose, umount_recursive_full};
use crate::mountpoint_util::{fstype_is_api_vfs, path_get_mnt_id, path_is_mount_point};
use crate::path_util::path_startswith;
use crate::rm_rf::{RemoveFlags, rm_rf_children};
use crate::stat_util::{fd_is_temporary_fs, fds_inode_and_mount_same};
use crate::sync_util::syncfs_path;
use crate::user_util::{GID_INVALID, UID_INVALID};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, open};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{AccessFlags, access, chdir, chroot, fchdir, pivot_root};
use std::os::fd::AsFd;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct SwitchRootFlags: u32 {
        /// Remove everything on the old root, if that is in memory.
        const DESTROY_OLD_ROOT = 1 << 0;
        const DONT_SYNC = 1 << 1;
        /// Take the mounts below /run/ along.
        const RECURSIVE_RUN = 1 << 2;
    }
}

/// Writes out the file systems that are about to become unreachable, but not those that have
/// nothing to do with it, since this is what boot has to wait for. If there is any doubt about one
/// of them this fails, and everything should be written out instead.
fn sync_departing_file_systems(new_root: &str) -> Result {
    let mounts = libmount_parse_mountinfo()
        .map_err(|e| log_debug_errno!(e, "Failed to parse /proc/self/mountinfo"))?;
    let new_root_mnt_id = path_get_mnt_id(new_root)
        .map_err(|e| log_debug_errno!(e, "Failed to determine current mount ID of '{new_root}'"))?;
    for fs in mounts {
        let path = fs.target.as_str();
        // At the path of the new root there may also be mounts below it that go away.
        if path_startswith(path, new_root)
            .is_some_and(|rest| !rest.is_empty() || fs.id == new_root_mnt_id)
        {
            continue;
        }
        if fstype_is_api_vfs(&fs.fstype) {
            log_debug!(
                "Not synchronizing '{path}': file system type '{}' is API VFS.",
                fs.fstype
            );
            continue;
        }
        // Opening a path that leads elsewhere by now would miss the file system in question, and
        // could trigger an automount or block on a network file system.
        let visible = fs.id_matches_path().map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to determine whether '{path}' is currently shadowed by another mount"
            )
        })?;
        if !visible {
            log_debug!("'{path}' is currently shadowed by another mount, giving up.");
            return Err(Errno::ESTALE);
        }
        syncfs_path(AT_FDCWD, path)
            .map_err(|e| log_debug_errno!(e, "Failed to synchronize file system '{path}'"))?;
    }
    Ok(())
}

/// What to take along: the path, the flags, and those with `RECURSIVE_RUN`. A soft reboot mounts
/// what is below /run/ again by itself, except for credentials and what is from the host.
const TRANSFER_TABLE: [(&str, MsFlags, Option<MsFlags>); 6] = {
    const BIND: MsFlags = MsFlags::MS_BIND;
    const RBIND: MsFlags = MsFlags::MS_BIND.union(MsFlags::MS_REC);
    [
        ("/dev", RBIND, Some(RBIND)),
        ("/sys", RBIND, Some(RBIND)),
        ("/proc", RBIND, Some(RBIND)),
        ("/run", BIND, Some(RBIND)),
        ("/run/credentials", RBIND, None),
        ("/run/host", RBIND, None),
    ]
};

/// Makes the directory the root of the system. `old_root_after` is the place below it where the old
/// root goes, which is unmounted by default.
pub fn switch_root(new_root: &str, old_root_after: Option<&str>, flags: SwitchRootFlags) -> Result {
    let old_root_fd = open("/", OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open root directory"))?;
    let mut new_root_fd = open(
        new_root,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open target directory '{new_root}'"))?;
    if fds_inode_and_mount_same(old_root_fd.as_fd(), new_root_fd.as_fd()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to check if old and new root directory/mount are the same"
        )
    })? {
        log_debug!("Skipping switch root, as old and new root directories/mounts are the same.");
        return Ok(());
    }

    if fd_make_mount_point(new_root_fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to make new root directory a mount point"))?
    {
        // The descriptor is about the directory below the new mount.
        new_root_fd = open(
            new_root,
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to reopen target directory '{new_root}'"))?;
    }

    let mut destroy = false;
    if flags.contains(SwitchRootFlags::DESTROY_OLD_ROOT) {
        destroy = fd_is_temporary_fs(old_root_fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to stat root directory"))?;
        if destroy {
            log_debug!("Root directory is on tmpfs, will do cleanup later.");
        }
    }

    let mut resolved_old_root_after = None;
    if let Some(p) = old_root_after {
        let c = chase(
            p,
            Some(new_root),
            ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT,
        )
        .map_err(|e| log_error_errno!(e, "Failed to resolve {new_root}/{p}"))?;
        if !c.exists {
            let _ = mkdir_p_label(&c.path, 0o755);
        }
        resolved_old_root_after = Some(c.path);
    }

    // Unmounting lazily does not wait for that, and later nobody can get at the file systems.
    if !flags.contains(SwitchRootFlags::DONT_SYNC)
        && let Err(e) = sync_departing_file_systems(new_root)
    {
        log_debug_errno!(
            e,
            "Failed to selectively synchronize departing file systems, falling back to global sync()"
        );
        nix::unistd::sync();
    }

    // The kernel does not move mounts if any are shared.
    let private = MsFlags::MS_REC | MsFlags::MS_PRIVATE;
    mount(None::<&str>, "/", None::<&str>, private, None::<&str>)
        .map_err(|e| log_error_errno!(e, "Failed to set \"/\" mount propagation to private"))?;

    // The system may boot even if this fails, e.g. on a read-only file system.
    let _ = base_filesystem_create_fd(new_root_fd.as_fd(), new_root, UID_INVALID, GID_INVALID);

    for (path, mount_flags, recursive) in TRANSFER_TABLE {
        let recursive_run = flags.contains(SwitchRootFlags::RECURSIVE_RUN);
        let Some(mount_flags) = (if recursive_run {
            recursive
        } else {
            Some(mount_flags)
        }) else {
            continue;
        };
        if let Err(e) = access(path, AccessFlags::F_OK) {
            log_debug_errno!(
                e,
                "Path '{path}' to move to target root directory, not found, ignoring"
            );
            continue;
        }
        let chased = chase(path, Some(new_root), ChaseFlags::PREFIX_ROOT)
            .map_err(|e| log_error_errno!(e, "Failed to resolve {new_root}/{path}"))?
            .path;
        if path_is_mount_point(&chased).map_err(|e| {
            log_error_errno!(e, "Failed to determine whether {chased} is a mount point")
        })? {
            continue;
        }
        mount_nofollow_verbose(LOG_ERR, Some(path), &chased, None, mount_flags, None)?;
    }

    fchdir(&new_root_fd)
        .map_err(|e| log_error_errno!(e, "Failed to change directory to {new_root}"))?;

    let r = match &resolved_old_root_after {
        Some(p) => pivot_root(".", p.as_str()),
        None => {
            let r = pivot_root(".", ".");
            if r.is_ok() {
                // The upper of the two, which is the old one.
                umount2(".", MntFlags::MNT_DETACH)
                    .map_err(|e| log_error_errno!(e, "Failed to unmount the old root"))?;
            }
            r
        }
    };
    let Err(e) = r else {
        log_debug!("Pivoting root worked.");
        return Ok(());
    };

    // That is not possible from an initramfs.
    log_debug_errno!(e, "Pivoting root file system failed, moving mounts instead");
    if let Some(p) = &resolved_old_root_after {
        mount_nofollow_verbose(
            LOG_ERR,
            Some("/"),
            p,
            None,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None,
        )?;
    }
    // Moving a mount to the root does not remove those that are there. Once we changed our root they
    // would be invisible, but still exist, so this is the last chance.
    let _ = umount_recursive_full(None, MntFlags::MNT_DETACH, &[new_root]);
    mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>)
        .map_err(|e| log_error_errno!(e, "Failed to move {new_root} to /"))?;
    chroot(".").map_err(|e| log_error_errno!(e, "Failed to change root"))?;
    chdir(".").map_err(|e| log_error_errno!(e, "Failed to change directory"))?;

    if destroy {
        let rb = fstat(&old_root_fd)
            .map_err(|e| log_error_errno!(e, "Failed to stat old root directory"))?;
        // Without the flag for it this refuses anything that is not in memory, and it stays on this
        // file system.
        let _ = rm_rf_children(old_root_fd, RemoveFlags::empty(), Some(&rb));
    }
    Ok(())
}
