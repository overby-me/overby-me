//! `src/home/homework-mount.c`

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use libc::uid_t;
use nix::mount::{MntFlags, MsFlags};
use nix::sched::{CloneFlags, unshare};
use sd_basic::env_util::getenv;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::LOG_ERR;
use sd_basic::missing_syscall::{MountAttr, mount_setattr, move_mount, open_tree};
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_util::{mount_nofollow_verbose, umount_recursive, umount_verbose};
use sd_basic::namespace_util::userns_acquire;
use sd_basic::path_util::path_join;
use sd_basic::string_util::strna;
use sd_basic::uid_classification::{
    CONTAINER_UID_MAX, CONTAINER_UID_MIN, FOREIGN_UID_MAX, FOREIGN_UID_MIN,
};
use sd_basic::user_util::{HOME_UID_MAX, HOME_UID_MIN, UID_MAPPED_ROOT, UID_NOBODY, uid_is_valid};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info};

use crate::homework::HOME_RUNTIME_WORK_DIR;

fn mount_options_for_fstype(fstype: &str) -> Option<String> {
    let e = getenv(&format!(
        "SYSTEMD_HOME_MOUNT_OPTIONS_{}",
        fstype.to_ascii_uppercase()
    ));
    e.or_else(|| {
        let options = match fstype {
            "ext4" => "noquota,user_xattr",
            "xfs" => "noquota",
            "btrfs" => "compress=zstd:1,noacl,user_subvol_rm_allowed",
            _ => return None,
        };
        Some(options.to_owned())
    })
}

fn mount_options(fstype: &str, discard: bool, extra_mount_options: Option<&str>) -> String {
    let discard = if discard { "discard" } else { "nodiscard" };
    let l: Vec<String> = mount_options_for_fstype(fstype)
        .into_iter()
        .chain([discard.to_owned()])
        .chain(extra_mount_options.map(str::to_owned))
        .collect();
    l.join(",")
}

pub fn home_mount_node(
    node: &str,
    fstype: &str,
    discard: bool,
    flags: MsFlags,
    extra_mount_options: Option<&str>,
) -> Result {
    mount_nofollow_verbose(
        LOG_ERR,
        Some(node),
        HOME_RUNTIME_WORK_DIR,
        Some(fstype),
        flags | MsFlags::MS_RELATIME,
        Some(&mount_options(fstype, discard, extra_mount_options)),
    )?;
    log_info!("Mounting file system completed.");
    Ok(())
}

pub fn home_unshare_and_mkdir() -> Result {
    unshare(CloneFlags::CLONE_NEWNS)
        .map_err(|e| log_error_errno!(e, "Couldn't unshare file system namespace"))?;

    // From now on nothing we do in /run is seen outside, but the other way round it still is.
    let flags = MsFlags::MS_SLAVE | MsFlags::MS_REC;
    mount_nofollow_verbose(LOG_ERR, Some("/run"), "/run", None, flags, None)?;
    let _ = mkdir_p(HOME_RUNTIME_WORK_DIR, 0o700);
    Ok(())
}

pub fn home_unshare_and_mount(
    node: &str,
    fstype: &str,
    discard: bool,
    flags: MsFlags,
    extra_mount_options: Option<&str>,
) -> Result {
    home_unshare_and_mkdir()?;
    home_mount_node(node, fstype, discard, flags, extra_mount_options)?;
    mount_nofollow_verbose(
        LOG_ERR,
        None,
        HOME_RUNTIME_WORK_DIR,
        None,
        MsFlags::MS_PRIVATE,
        None,
    )
    .inspect_err(|_| {
        let _ = umount_verbose(LOG_ERR, HOME_RUNTIME_WORK_DIR, MntFlags::UMOUNT_NOFOLLOW);
    })
}

/// Moves the mount, or with a suffix this directory in it, to its final place.
pub fn home_move_mount(mount_suffix: Option<&str>, target: &str) -> Result {
    let d = match mount_suffix {
        Some(suffix) => path_join(&[HOME_RUNTIME_WORK_DIR, suffix]),
        None => HOME_RUNTIME_WORK_DIR.to_owned(),
    };
    mkdir_p(target, 0o700)
        .map_err(|e| log_error_errno!(e, "Failed to create directory '{target}'"))?;
    mount_nofollow_verbose(LOG_ERR, Some(&d), target, None, MsFlags::MS_BIND, None)?;
    umount_recursive(HOME_RUNTIME_WORK_DIR, MntFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to unmount {HOME_RUNTIME_WORK_DIR}"))?;
    log_info!("Moving to final mount point {target} completed.");
    Ok(())
}

/// Maps `start` up to but not including `next_start` to itself, but for the UID `exclude`.
fn append_identity_range(text: &mut String, start: uid_t, next_start: uid_t, exclude: uid_t) {
    let mut append = |start: uid_t, next: uid_t| {
        if next > start {
            text.push_str(&format!("{start} {start} {}\n", next - start));
        }
    };
    if exclude < start || exclude >= next_start {
        append(start, next_start);
    } else {
        append(start, exclude);
        append(exclude + 1, next_start);
    }
}

fn home_userns_map(stored_uid: uid_t, exposed_uid: uid_t) -> String {
    let mut text = String::new();
    append_identity_range(&mut text, 0, HOME_UID_MIN, stored_uid);
    text.push_str(&format!("{stored_uid} {exposed_uid} 1\n"));
    // This leaves out the other users that homed manages, and nobody.
    append_identity_range(&mut text, HOME_UID_MAX, UID_NOBODY, stored_uid);
    // Containers in the home directory whose files have such owners. Nobody manages these UIDs, and they lose
    // their meaning on another host.
    append_identity_range(
        &mut text,
        CONTAINER_UID_MIN,
        CONTAINER_UID_MAX + 1,
        stored_uid,
    );
    append_identity_range(&mut text, FOREIGN_UID_MIN, FOREIGN_UID_MAX + 1, stored_uid);
    // For nspawn containers with mapped UIDs in the home directory.
    text.push_str(&format!("{UID_MAPPED_ROOT} {UID_MAPPED_ROOT} 1\n"));
    text
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn make_home_userns(stored_uid: uid_t, exposed_uid: uid_t) -> Result<OwnedFd> {
    assert!(
        uid_is_valid(stored_uid) && uid_is_valid(exposed_uid),
        "the callers check the UIDs"
    );
    let text = home_userns_map(stored_uid, exposed_uid);
    log_debug!("Creating userns with mapping:\n{text}");
    userns_acquire(&text, &text, true)
        .map_err(|e| log_error_errno!(e, "Failed to allocate user namespace"))
}

/// Mounts the directory over itself, or on `target`, with the UID mapped. `None` if the kernel or the file system
/// cannot do that. This only saves the recursive chown(), which skips what is right already.
pub fn home_shift_uid(
    dir_fd: BorrowedFd<'_>,
    target: Option<&str>,
    stored_uid: uid_t,
    exposed_uid: uid_t,
) -> Result<Option<OwnedFd>> {
    // Mapping is only possible for a mount that is not in place yet, hence the clone.
    let flags = libc::AT_EMPTY_PATH as u32 | libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC;
    let mount_fd = match open_tree(dir_fd, "", flags) {
        Ok(fd) => fd,
        Err(e) if errno_is_not_supported(e) => {
            log_debug_errno!(
                e,
                "The open_tree() syscall is not supported, not setting up UID shift mount"
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(e, "Failed to open tree of home directory"));
        }
    };

    let userns_fd = make_home_userns(stored_uid, exposed_uid)?;
    let attr = MountAttr {
        attr_set: libc::MOUNT_ATTR_IDMAP,
        attr_clr: 0,
        propagation: 0,
        userns_fd: userns_fd.as_raw_fd() as u64,
    };
    match mount_setattr(mount_fd.as_fd(), "", libc::AT_EMPTY_PATH as u32, &attr) {
        Ok(()) => {}
        // EINVAL means that the file system does not support it.
        Err(e) if errno_is_not_supported(e) || e == Errno::EINVAL => {
            log_debug_errno!(
                e,
                "UID/GID mapping for shifted mount not available, not setting it up"
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(e, "Failed to apply UID/GID mapping"));
        }
    }

    let (from_empty, to_empty) = (libc::MOVE_MOUNT_F_EMPTY_PATH, libc::MOVE_MOUNT_T_EMPTY_PATH);
    match target {
        Some(target) => move_mount(mount_fd.as_fd(), "", AT_FDCWD, target, from_empty),
        None => move_mount(mount_fd.as_fd(), "", dir_fd, "", from_empty | to_empty),
    }
    .map_err(|e| log_error_errno!(e, "Failed to apply UID/GID map"))?;

    log_debug!(
        "Applied uidmap mount to {}. Mapping is {stored_uid} {} {exposed_uid}.",
        strna(target),
        glyph(Glyph::ArrowRight)
    );
    Ok(Some(mount_fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_ranges() {
        let range = |start, next, exclude| {
            let mut s = String::new();
            append_identity_range(&mut s, start, next, exclude);
            s
        };
        assert_eq!(range(5, 5, 7), "");
        assert_eq!(range(6, 5, 7), "");
        assert_eq!(range(0, 10, 10), "0 0 10\n");
        assert_eq!(range(5, 10, 4), "5 5 5\n");
        assert_eq!(range(5, 6, 5), "");
        assert_eq!(range(5, 10, 5), "6 6 4\n");
        assert_eq!(range(5, 10, 9), "5 5 4\n");
        assert_eq!(range(5, 10, 7), "5 5 2\n8 8 2\n");
    }

    #[test]
    fn user_namespace_map() {
        let rest =
            "524288 524288 1878523904\n2147352576 2147352576 65536\n2147483646 2147483646 1\n";
        assert_eq!(
            home_userns_map(60100, 60200),
            format!("0 0 60001\n60100 60200 1\n60513 60513 5021\n{rest}")
        );
        assert_eq!(
            home_userns_map(1000, 60200),
            format!("0 0 1000\n1001 1001 59000\n1000 60200 1\n60513 60513 5021\n{rest}")
        );
        // In nobody's directory nobody is not left out.
        assert_eq!(
            home_userns_map(UID_NOBODY, 60200),
            format!("0 0 60001\n65534 60200 1\n60513 60513 5021\n{rest}")
        );
    }

    #[test]
    fn default_mount_options() {
        assert_eq!(
            mount_options("ext4", false, None),
            "noquota,user_xattr,nodiscard"
        );
        assert_eq!(
            mount_options("btrfs", true, Some("autodefrag")),
            "compress=zstd:1,noacl,user_subvol_rm_allowed,discard,autodefrag"
        );
        assert_eq!(mount_options("vfat", true, None), "discard");
    }
}
