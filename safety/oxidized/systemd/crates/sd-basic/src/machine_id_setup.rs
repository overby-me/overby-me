//! `src/shared/machine-id-setup.c`

use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::{OFlag, openat};
use nix::mount::MsFlags;
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, Whence, ftruncate, lseek, unlinkat};

use crate::chase::{ChaseFlags, Chased, chase, chase_and_open, chase_and_open_parent};
use crate::creds_util::read_credential_with_decryption_string;
use crate::fd_util::{AT_FDCWD, format_proc_fd_path};
use crate::fs_util::{XOpenFlags, readlinkat_malloc, xopenat_full};
use crate::id128::{
    Id128, Id128Flags, id128_get_product, id128_read, id128_read_fd, id128_write_at,
    id128_write_fd, sd_id128_from_string, sd_id128_randomize,
};
use crate::initrd_util::in_initrd;
use crate::io_util::loop_write;
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use crate::mount_util::{mount_follow_verbose, umountat_detach_verbose};
use crate::mountpoint_util::is_mount_point_at;
use crate::namespace_util::{
    NamespaceFds, NamespaceType, detach_mount_namespace, namespace_enter, namespace_open_by_type,
};
use crate::path_util::{empty_or_root, path_join};
use crate::process_util::getenv_for_pid;
use crate::sd_daemon::sd_notify;
use crate::stat_util::{MODE_INVALID, fd_is_temporary_fs, inode_same_at};
use crate::sync_util::{fsync_full, syncfs_path};
use crate::umask_util::UmaskGuard;
use crate::virt::{Virtualization, detect_vm, in_container, running_in_chroot};
use crate::{Errno, Result};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct MachineIdSetupFlags: u32 {
        /// Do not write the ID to disk even if that is possible.
        const FORCE_TRANSIENT = 1 << 0;
        /// Take the UUID that the firmware has if there is no ID yet, also on physical machines.
        const FORCE_FIRMWARE = 1 << 1;
    }
}

enum FromCredential {
    Id(Id128),
    /// The credential says to use the UUID of the firmware.
    Firmware,
}

fn acquire_machine_id_from_credential() -> Result<Option<FromCredential>> {
    let buf = read_credential_with_decryption_string("system.machine_id").map_err(|e| {
        crate::log_warning_errno!(e, "Failed to read system.machine_id credential, ignoring")
    })?;
    let Some(buf) = buf else { return Ok(None) };
    if buf == "firmware" {
        return Ok(Some(FromCredential::Firmware));
    }
    let id = sd_id128_from_string(&buf).map_err(|e| {
        crate::log_warning_errno!(e, "Failed to parse system.machine_id credential, ignoring")
    })?;
    crate::log_info!("Initializing machine ID from credential.");
    Ok(Some(FromCredential::Id(id)))
}

/// A new ID, and whether it is the one that is in /run/machine-id already.
fn acquire_machine_id(root: Option<&str>, mut machine_id_from_firmware: bool) -> (Id128, bool) {
    let is_host = root.is_none_or(str::is_empty) && running_in_chroot() != Ok(true);

    // After switching the root file system the ID must stay the same, but is not mounted yet.
    if is_host && let Ok(id) = id128_read("/run/machine-id", Id128Flags::FORMAT_PLAIN) {
        crate::log_info!("Reusing machine ID stored in /run/machine-id.");
        return (id, true);
    }

    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::NOFOLLOW | ChaseFlags::MUST_BE_REGULAR;
    let open_flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    if let Ok(id) =
        chase_and_open("/var/lib/dbus/machine-id", root, flags, open_flags).and_then(|fd| {
            id128_read_fd(
                fd.as_fd(),
                Id128Flags::FORMAT_PLAIN | Id128Flags::REFUSE_NULL,
            )
        })
    {
        crate::log_info!("Initializing machine ID from D-Bus machine ID.");
        return (id, false);
    }

    if is_host {
        match acquire_machine_id_from_credential() {
            Ok(Some(FromCredential::Id(id))) if !id.is_null() => return (id, false),
            Ok(Some(_)) => machine_id_from_firmware = true,
            _ => {}
        }

        if in_container() {
            // libvirt and LXC pass one this way.
            if let Ok(Some(id)) = getenv_for_pid(1, "container_uuid")
                .map(|e| e.and_then(|e| sd_id128_from_string(&e).ok()))
            {
                crate::log_info!("Initializing machine ID from container UUID.");
                return (id, false);
            }
        } else {
            use Virtualization::{Amazon, Bhyve, Kvm, Qemu, Xen};
            if (matches!(detect_vm(), Ok(Kvm | Amazon | Qemu | Xen | Bhyve))
                || machine_id_from_firmware)
                && let Ok(id) = id128_get_product()
            {
                crate::log_info!("Initializing machine ID from SMBIOS/DMI UUID.");
                return (id, false);
            }
        }
    }

    crate::log_info!("Initializing machine ID from random generator.");
    (sd_id128_randomize(), false)
}

/// Opens or creates /etc/machine-id. Returns the path, and whether it can be written to.
fn open_etc_machine_id(root: Option<&str>) -> Result<(String, OwnedFd, bool)> {
    let _umask = UmaskGuard::new(0);
    match chase(
        "/etc/machine-id",
        root,
        ChaseFlags::PREFIX_ROOT | ChaseFlags::MUST_BE_REGULAR,
    ) {
        Err(Errno::ENOENT) => {
            let (etc, etc_fd) = open_directory("/etc/", root)?;
            let path = path_join(&[&etc, "machine-id"]);
            let flags = OFlag::O_CREAT
                | OFlag::O_EXCL
                | OFlag::O_RDWR
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC;
            // Read-only, as a hint that nobody should ever change it.
            let fd = openat(
                &etc_fd,
                "machine-id",
                flags,
                Mode::from_bits_truncate(0o444),
            )
            .map_err(|e| {
                if e == Errno::EROFS {
                    return log_full_errno_field!(
                        LOG_ERR,
                        e,
                        "System cannot boot: Missing {path} and {etc}/ is read-only.\n\
                         Booting up is supported only when:\n\
                         1) /etc/machine-id exists and is populated.\n\
                         2) /etc/machine-id exists and is empty.\n\
                         3) /etc/machine-id is missing and /etc/ is writable."
                    );
                }
                crate::log_error_errno!(e, "Cannot create '{path}'")
            })?;
            crate::log_debug!("Successfully opened new '{path}' file.");
            Ok((path, fd, true))
        }
        Err(e) => Err(crate::log_error_errno!(e, "Cannot open '/etc/machine-id'")),
        Ok(chased) => {
            let path = chased.path.clone();
            let inode_fd = chased.into_fd()?;
            let reopen = |flags, mode| {
                xopenat_full(
                    inode_fd.as_fd(),
                    "",
                    flags | OFlag::O_CLOEXEC,
                    XOpenFlags::REGULAR,
                    mode,
                )
            };
            match reopen(OFlag::O_RDWR, 0o444) {
                Ok(fd) => {
                    crate::log_debug!(
                        "Successfully opened existing '{path}' file in writable mode."
                    );
                    Ok((path, fd, true))
                }
                Err(e) => {
                    crate::log_debug_errno!(
                        e,
                        "Failed to open '{path}' in writable mode, retrying in read-only mode"
                    );
                    let fd = reopen(OFlag::O_RDONLY, MODE_INVALID).map_err(|e| {
                        crate::log_error_errno!(
                            e,
                            "Cannot open '{path}' in neither writable nor read-only mode"
                        )
                    })?;
                    crate::log_debug!(
                        "Successfully opened existing '{path}' file in read-only mode."
                    );
                    Ok((path, fd, false))
                }
            }
        }
    }
}

/// Creates the directory if necessary.
fn open_directory(directory: &str, root: Option<&str>) -> Result<(String, OwnedFd)> {
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY;
    let Chased { path, fd, .. } = chase(directory, root, flags)
        .map_err(|e| crate::log_error_errno!(e, "Failed to open {directory}"))?;
    Ok((path, fd.ok_or(Errno::ENOENT)?))
}

/// Makes sure that /etc/machine-id has an ID: the given one if it is not null, else the one that
/// is there, else a new one. Returns it. If the file cannot be written to, or shall not be, then
/// /run/machine-id is mounted over it.
pub fn machine_id_setup(
    root: Option<&str>,
    machine_id: Id128,
    flags: MachineIdSetupFlags,
) -> Result<Id128> {
    let force_transient = flags.contains(MachineIdSetupFlags::FORCE_TRANSIENT);
    let force_firmware = flags.contains(MachineIdSetupFlags::FORCE_FIRMWARE);
    let finish = |id: Id128| {
        if !in_initrd() {
            let _ = sd_notify(false, &format!("X_SYSTEMD_MACHINE_ID={id}"));
        }
        Ok(id)
    };

    let (path, fd, writable) = open_etc_machine_id(root)?;

    let mut machine_id = machine_id;
    let mut reused = false;
    if machine_id.is_null() || force_firmware {
        match id128_read_fd(fd.as_fd(), Id128Flags::FORMAT_PLAIN) {
            Ok(id) => return finish(id),
            Err(e) => {
                crate::log_debug_errno!(e, "Unable to read current machine ID, acquiring new one");
            }
        }
        (machine_id, reused) = acquire_machine_id(root, force_firmware);
    }

    if writable {
        lseek(&fd, 0, Whence::SeekSet)
            .map_err(|e| crate::log_error_errno!(e, "Failed to seek {path}"))?;
        ftruncate(&fd, 0).map_err(|e| crate::log_error_errno!(e, "Failed to truncate {path}"))?;
        if !force_transient {
            id128_write_fd(
                fd.as_fd(),
                Id128Flags::FORMAT_PLAIN | Id128Flags::SYNC_ON_WRITE,
                machine_id,
            )
            .map_err(|e| crate::log_error_errno!(e, "Failed to write {path}"))?;
            return finish(machine_id);
        }
        // So that the next boot is a first one again.
        loop_write(fd.as_fd(), "uninitialized\n")
            .map_err(|e| crate::log_error_errno!(e, "Failed to write uninitialized {path}"))?;
        fsync_full(fd.as_fd()).map_err(|e| crate::log_error_errno!(e, "Failed to sync {path}"))?;
    }

    let mut run_fd = None;
    let run_machine_id = if reused {
        chase(
            "/run/machine-id",
            root,
            ChaseFlags::PREFIX_ROOT | ChaseFlags::MUST_BE_REGULAR,
        )
        .map_err(|e| crate::log_error_errno!(e, "Failed to open /run/machine-id"))?
        .path
    } else {
        let (run, dir) = open_directory("/run/", root)?;
        let run_machine_id = path_join(&[&run, "machine-id"]);
        let _umask = UmaskGuard::new(0o022);
        if let Err(e) = id128_write_at(
            dir.as_fd(),
            "machine-id",
            Id128Flags::FORMAT_PLAIN,
            machine_id,
        ) {
            let _ = unlinkat(&dir, "machine-id", UnlinkatFlags::NoRemoveDir);
            return Err(crate::log_error_errno!(
                e,
                "Cannot write '{run_machine_id}'"
            ));
        }
        run_fd = Some(dir);
        run_machine_id
    };

    let target = format_proc_fd_path(fd.as_fd());
    if let Err(e) = mount_follow_verbose(
        LOG_ERR,
        Some(&run_machine_id),
        &target,
        None,
        MsFlags::MS_BIND,
        None,
    ) {
        if let Some(dir) = run_fd {
            let _ = unlinkat(&dir, "machine-id", UnlinkatFlags::NoRemoveDir);
        }
        return Err(e);
    }
    let level = if force_transient { LOG_DEBUG } else { LOG_INFO };
    crate::log_full!(level, "Installed transient '{path}' file.");

    // By its path, since the descriptor still refers to what is below the new mount.
    let read_only = MsFlags::MS_BIND | MsFlags::MS_RDONLY | MsFlags::MS_REMOUNT;
    let _ = mount_follow_verbose(LOG_WARNING, None, &path, None, read_only, None);
    finish(machine_id)
}

/// Replaces what [`machine_id_setup`] mounted over /etc/machine-id with a proper file: in a mount
/// namespace, where nothing is in the way, the file is written, and then the mount removed.
pub fn machine_id_commit(root: Option<&str>) -> Result {
    if empty_or_root(root) {
        // What units did on the first boot has to be on disk before that stops being the first
        // one. Only for these two failure can be detected.
        for sync_path in ["/etc/", "/var/"] {
            syncfs_path(AT_FDCWD, sync_path)
                .map_err(|e| crate::log_error_errno!(e, "Cannot sync {sync_path}"))?;
        }
        nix::unistd::sync();
    }

    let chased = match chase(
        "/etc/machine-id",
        root,
        ChaseFlags::PREFIX_ROOT | ChaseFlags::MUST_BE_REGULAR,
    ) {
        Ok(chased) => chased,
        Err(Errno::ENOENT) => return log_missing(root),
        Err(e) => return Err(crate::log_error_errno!(e, "Failed to open /etc/machine-id")),
    };
    let path = chased.path.clone();
    let inode_fd = chased.into_fd()?;
    let is_mount_point = is_mount_point_at(inode_fd.as_fd(), "", 0).map_err(|e| {
        crate::log_error_errno!(e, "Failed to determine whether {path} is a mount point")
    })?;
    if !is_mount_point {
        crate::log_debug!("{path} is not a mount point. Nothing to do.");
        return Ok(());
    }

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = xopenat_full(
        inode_fd.as_fd(),
        "",
        flags,
        XOpenFlags::REGULAR,
        MODE_INVALID,
    )
    .map_err(|e| crate::log_error_errno!(e, "Cannot open {path}"))?;
    drop(inode_fd);
    let is_temporary = fd_is_temporary_fs(fd.as_fd()).map_err(|e| {
        crate::log_error_errno!(
            e,
            "Failed to determine whether {path} is on a temporary file system"
        )
    })?;
    if !is_temporary {
        crate::log_error!("{path} is not on a temporary file system.");
        return Err(Errno::EROFS);
    }
    let id = id128_read_fd(fd.as_fd(), Id128Flags::FORMAT_PLAIN)
        .map_err(|e| crate::log_error_errno!(e, "We didn't find a valid machine ID in {path}"))?;

    let initial_mntns_fd = namespace_open_by_type(NamespaceType::Mount)
        .map_err(|e| crate::log_error_errno!(e, "Can't fetch current mount namespace"))?;
    detach_mount_namespace()
        .map_err(|e| crate::log_error_errno!(e, "Failed to set up new mount namespace"))?;

    let (filename, dir_fd) =
        chase_and_open_parent("/etc/machine-id", root, ChaseFlags::PREFIX_ROOT)
            .map_err(|e| crate::log_error_errno!(e, "Failed to open parent directory of {path}"))?;
    let same = inode_same_at(
        fd.as_fd(),
        "",
        dir_fd.as_fd(),
        &filename,
        libc::AT_EMPTY_PATH,
    )
    .map_err(|e| crate::log_error_errno!(e, "Failed to verify {path} before unmounting"))?;
    if !same {
        crate::log_error!("{path} changed while preparing to commit.");
        return Err(Errno::ESTALE);
    }
    umountat_detach_verbose(LOG_ERR, dir_fd.as_fd(), &filename)?;
    id128_write_at(
        dir_fd.as_fd(),
        &filename,
        Id128Flags::FORMAT_PLAIN | Id128Flags::SYNC_ON_WRITE,
        id,
    )
    .map_err(|e| {
        crate::log_error_errno!(
            e,
            "Cannot write {path}. This is mandatory to get a persistent machine ID"
        )
    })?;
    drop(dir_fd);

    namespace_enter(NamespaceFds {
        mntns: Some(initial_mntns_fd.as_fd()),
        ..NamespaceFds::default()
    })
    .map_err(|e| {
        crate::log_warning_errno!(
            e,
            "Failed to switch back to initial mount namespace, \
                 we'll keep transient {path} file until next reboot"
        )
    })?;
    umountat_detach_verbose(LOG_DEBUG, fd.as_fd(), "").map_err(|e| {
        crate::log_warning_errno!(
            e,
            "Failed to unmount transient {path} file, we keep that mount until next reboot"
        )
    })
}

/// Without the file there is nothing to do, but it may be a dangling symlink.
fn log_missing(root: Option<&str>) -> Result {
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::MUST_BE_DIRECTORY;
    let etc = chase("/etc/", root, flags)
        .map_err(|e| crate::log_error_errno!(e, "Failed to open /etc/"))?;
    let path = path_join(&[&etc.path, "machine-id"]);
    match readlinkat_malloc(etc.into_fd()?.as_fd(), "machine-id") {
        Ok(target) => crate::log_debug!("{path} is a dangling symlink to {target}. Nothing to do."),
        Err(Errno::ENOENT) => {
            crate::log_debug_errno_field!(Errno::ENOENT, "{path} does not exist. Nothing to do.");
        }
        Err(e) => {
            return Err(crate::log_error_errno!(
                e,
                "Failed to read symlink target of {path}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/machine_id_setup.rs"]
mod tests;
