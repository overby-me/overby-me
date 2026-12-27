//! `src/home/homework-directory.c`: plain directories and btrfs subvolumes.

use std::os::fd::AsFd;

use nix::fcntl::{OFlag, open};
use nix::mount::MsFlags;
use nix::sys::stat::Mode;
use nix::unistd::mkdir;
use sd_basic::btrfs_util::{btrfs_quota_enable, btrfs_subvol_auto_qgroup, btrfs_subvol_make};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::log::LOG_ERR;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::mount_util::{mount_follow_verbose, mount_nofollow_verbose};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::user_util::UID_NOBODY;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info};
use sd_home_shared::{UserBinding, UserReconcileMode, user_record_add_binding};
use sd_userdb::{UserRecord, UserRecordLoadFlags as L, UserStorage};

use crate::homework::{
    HOME_RUNTIME_WORK_DIR, HomeSetup, HomeSetupFlags, home_extend_embedded_identity,
    home_load_embedded_identity, home_maybe_shift_uid, home_populate, home_refresh, home_setup,
    home_setup_done, home_setup_undo_mount, home_store_embedded_identity, home_sync_and_statfs,
};
use crate::homework_blob::home_reconcile_blob_dirs;
use crate::homework_mount::{home_move_mount, home_shift_uid, home_unshare_and_mkdir};
use crate::homework_password_cache::PasswordCache;
use crate::homework_quota::{
    home_update_quota_auto, home_update_quota_btrfs, home_update_quota_classic,
};

/// A directory that goes away with everything in it, unless it is moved to where it belongs.
pub struct TemporaryDirectory {
    path: String,
    moved: bool,
    flags: RemoveFlags,
}

impl TemporaryDirectory {
    pub fn new(path: String, flags: RemoveFlags) -> Self {
        Self {
            path,
            moved: false,
            flags,
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn rename(mut self, to: &str) -> Result {
        let from = self.path();
        std::fs::rename(from, to).map_err(|e| {
            let e = sd_basic::errno::errno_of(&e);
            log_error_errno!(e, "Failed to rename {from} to {to}")
        })?;
        self.moved = true;
        Ok(())
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        if !self.moved {
            let _ = rm_rf(&self.path, self.flags);
        }
    }
}

/// Mounts the image directory where nobody but us sees it. Once all is done that mount moves to its final place.
pub fn mount_image_directory(h: &UserRecord, setup: &mut HomeSetup) -> Result {
    home_unshare_and_mkdir()?;
    let ip = h.image_path().ok_or(Errno::EINVAL)?;
    mount_follow_verbose(
        LOG_ERR,
        Some(ip),
        HOME_RUNTIME_WORK_DIR,
        None,
        MsFlags::MS_BIND,
        None,
    )?;
    setup.undo_mount = true;

    mount_nofollow_verbose(
        LOG_ERR,
        None,
        HOME_RUNTIME_WORK_DIR,
        None,
        MsFlags::MS_PRIVATE,
        None,
    )?;
    let flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | mount_flags(h);
    mount_nofollow_verbose(LOG_ERR, None, HOME_RUNTIME_WORK_DIR, None, flags, None)?;

    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let fd = open(HOME_RUNTIME_WORK_DIR, oflags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open home directory"))?;
    setup.root_fd = Some(fd);
    Ok(())
}

/// MS_NOSUID and the like.
pub fn mount_flags(h: &UserRecord) -> MsFlags {
    MsFlags::from_bits_retain(h.mount_flags())
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn home_setup_directory(h: &UserRecord, setup: &mut HomeSetup) -> Result {
    assert!(
        !setup.undo_mount && setup.root_fd.is_none(),
        "the home is set up already"
    );
    mount_image_directory(h, setup)
}

pub fn home_activate_directory(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
) -> Result<UserRecord> {
    let hd = h.home_directory().to_owned();

    let header_home = home_setup(h, flags, setup, cache, true)?;
    let (mut new_home, _) = home_refresh(h, flags, setup, header_home.as_ref(), cache)?;
    home_extend_embedded_identity(&mut new_home, h, setup)?;

    setup.root_fd = None;
    home_move_mount(None, &hd)?;
    setup.undo_mount = false;

    // The home stays mounted, so the key of fscrypt has to stay as well.
    setup.fscrypt_v2_key_undo.disarm();
    setup.do_drop_caches = false;

    log_info!("Everything completed.");
    Ok(new_home)
}

/// Creates the directory `d`. Returns whether it is a subvolume.
fn make_directory_or_subvolume(h: &UserRecord, d: &str) -> Result<bool> {
    if h.storage() == UserStorage::Subvolume {
        let r = {
            let _umask = UmaskGuard::new(0o077);
            btrfs_subvol_make(AT_FDCWD, d)
        };
        match r {
            Ok(()) => {
                log_info!("Subvolume created.");
                if h.disk_size != u64::MAX {
                    // Without support for quota in the kernel there is none.
                    if let Err(e) = btrfs_quota_enable(d, true) {
                        log_debug_errno!(e, "Failed to enable quota on {d}, ignoring");
                    }
                    if let Err(e) = btrfs_subvol_auto_qgroup(d, 0, false) {
                        log_debug_errno!(
                            e,
                            "Failed to set up automatic quota group on {d}, ignoring"
                        );
                    }
                    let _ = home_update_quota_btrfs(h, None, d);
                }
                return Ok(true);
            }
            Err(Errno::ENOTTY) => log_info!(
                "Creating subvolume {d} is not supported, as file system does not support subvolumes. Falling back to regular directory."
            ),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to create temporary home directory subvolume {d}"
                ));
            }
        }
    }
    mkdir(d, Mode::S_IRWXU)
        .map_err(|e| log_error_errno!(e, "Failed to create temporary home directory {d}"))?;
    let _ = home_update_quota_classic(h, None, d);
    Ok(false)
}

/// Opens the new directory, and mounts it over itself with the UID mapped if that is possible.
pub fn open_and_shift(
    h: &UserRecord,
    setup: &mut HomeSetup,
    temporary: &str,
    stored_uid: libc::uid_t,
) -> Result {
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let root_fd = match setup.root_fd.take() {
        Some(fd) => fd,
        None => open(temporary, oflags | OFlag::O_NOFOLLOW, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open temporary home directory"))?,
    };
    let r = home_shift_uid(
        root_fd.as_fd(),
        Some(HOME_RUNTIME_WORK_DIR),
        stored_uid,
        h.uid,
    );
    setup.root_fd = Some(match r {
        Ok(Some(mount_fd)) => {
            setup.undo_mount = true;
            fd_reopen(mount_fd.as_fd(), oflags).map_err(|e| {
                log_error_errno!(e, "Unable to convert mount fd into proper directory fd")
            })?
        }
        _ => root_fd,
    });
    Ok(())
}

pub fn home_create_directory_or_subvolume(
    h: &UserRecord,
    setup: &mut HomeSetup,
) -> Result<UserRecord> {
    let ip = h.image_path().ok_or(Errno::EINVAL)?;
    let d = tempfn_random(ip, Some("homework"))
        .map_err(|e| log_error_errno!(e, "Failed to allocate temporary directory"))?;
    let _ = mkdir_parents(&d, 0o755);

    let is_subvolume = make_directory_or_subvolume(h, &d)?;
    let flags = RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME;
    let temporary = TemporaryDirectory::new(d, flags);

    // In a namespace of our own nobody sees the mount with the mapped UID.
    home_unshare_and_mkdir()?;

    // The files belong to nobody, and only while the home is active to the user. That is not possible where quota is
    // per user, everywhere but in btrfs subvolumes. The mapping is still of use there, as it leaves out the UIDs of
    // all other users that homed manages.
    open_and_shift(
        h,
        setup,
        temporary.path(),
        if is_subvolume { UID_NOBODY } else { h.uid },
    )?;

    let new_home = populate_and_clone(h, setup, h.storage(), ip)?;
    // The mount has to go before the directory moves.
    setup.root_fd = None;
    home_setup_undo_mount(setup, LOG_ERR)?;
    temporary.rename(ip)?;

    log_info!("Everything completed.");
    Ok(new_home)
}

/// Fills in a new home, and returns the record to go with it.
pub fn populate_and_clone(
    h: &UserRecord,
    setup: &HomeSetup,
    storage: UserStorage,
    ip: &str,
) -> Result<UserRecord> {
    let root_fd = setup.root_fd();
    home_populate(h, root_fd)?;
    home_sync_and_statfs(root_fd)?;

    let mut new_home = h
        .clone_with(L::LOAD_MASK_SECRET | L::PERMISSIVE)
        .map_err(|e| log_error_errno!(e, "Failed to clone record"))?;
    let binding = UserBinding {
        storage: Some(storage),
        image_path: Some(ip),
        uid: h.uid,
        gid: h.uid,
        ..Default::default()
    };
    user_record_add_binding(&mut new_home, &binding)
        .map_err(|e| log_error_errno!(e, "Failed to add binding to record"))?;
    Ok(new_home)
}

pub fn home_resize_directory(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
) -> Result<UserRecord> {
    home_setup(h, flags, setup, cache, false)?;
    let mode = UserReconcileMode::RequireNewerOrEqual;
    let mut loaded = home_load_embedded_identity(h, setup.root_fd(), None, mode, cache)?;
    home_maybe_shift_uid(h, flags, setup)?;

    match home_update_quota_auto(h, Some(setup.root_fd()), None) {
        // Makes the reason recognizable for homed.
        Err(e) if errno_is_not_supported(e) => return Err(Errno::ESOCKTNOSUPPORT),
        r => r?,
    }

    home_store_embedded_identity(
        &loaded.new_home,
        setup.root_fd(),
        Some(&loaded.embedded_home),
    )?;
    home_reconcile_blob_dirs(&loaded.new_home, setup.root_fd(), loaded.reconciled)?;
    home_extend_embedded_identity(&mut loaded.new_home, h, setup)?;
    home_sync_and_statfs(setup.root_fd())?;
    home_setup_done(setup)?;

    log_info!("Everything completed.");
    Ok(loaded.new_home)
}
