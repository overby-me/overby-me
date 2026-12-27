//! `src/home/homework-blob.c`

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use indexmap::IndexMap;
use libc::{mode_t, uid_t};
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{Gid, Uid, Whence, fchown, lseek};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::open_mkdir_at;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_at};
use sd_basic::sha256::{SHA256_DIGEST_SIZE, sha256_fd};
use sd_basic::stat_util::fd_verify_regular;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile_at, open_tmpfile_linkable_at, tempfn_random,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning,
};
use sd_home_shared::{BlobFds, UserReconcile, home_system_blob_dir};
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::log_full_synthetic;
use sd_userdb::UserRecord;
use sd_userdb::user_record::{BLOB_DIR_MAX_SIZE, suitable_blob_filename};

type Manifest = IndexMap<String, [u8; SHA256_DIGEST_SIZE]>;

/// Files that are not as they should be are skipped. `EFBIG` once there is no space for more.
fn copy_one_blob(
    src_fd: BorrowedFd<'_>,
    dest_dfd: BorrowedFd<'_>,
    name: &str,
    total_size: &mut u64,
    uid: uid_t,
    manifest: &Manifest,
) -> Result {
    let failed = |what: String| move |e: Errno| log_debug_errno!(e, "Failed to {what}");

    if !suitable_blob_filename(name) {
        log_warning!("Blob {name} has invalid filename. Skipping.");
        return Ok(());
    }
    let Some(known_hash) = manifest.get(name) else {
        log_warning!("Blob {name} is missing from manifest. Skipping.");
        return Ok(());
    };
    if let Err(e) = fd_verify_regular(src_fd) {
        log_full_errno_field!(
            LOG_WARNING,
            e,
            "Blob {name} is not a regular file. Skipping."
        );
        return Ok(());
    }

    let initial = lseek(src_fd, 0, Whence::SeekCur)
        .map_err(failed(format!("get initial pos on fd for blob {name}")))?;
    if initial > 0 {
        log_debug!(
            "Blob {name} started offset {} into file",
            format_bytes(initial as u64)
        );
    }

    // Hashing is cheap compared to copying, which may be across devices, so the hash is checked first.
    let hash = sha256_fd(src_fd, BLOB_DIR_MAX_SIZE).map_err(|e| match e {
        Errno::EFBIG => log_full_errno_field!(
            LOG_WARNING,
            e,
            "Blob {name} is larger than blob directory size limit. Not copying any further."
        ),
        _ => log_debug_errno!(e, "Failed to compute sha256 for blob {name}"),
    })?;
    if hash != *known_hash {
        log_warning!("Blob {name} has incorrect hash. Skipping.");
        return Ok(());
    }

    let end = lseek(src_fd, 0, Whence::SeekCur)
        .map_err(failed(format!("get final pos on fd for blob {name}")))?;
    let size = end
        .checked_sub(initial)
        .filter(|s| *s >= 0)
        .ok_or_else(|| {
            log_full_synthetic!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Invalid seek position on fd for {name}. Couldn't get size."
            )
        })? as u64;

    *total_size = total_size.saturating_add(size);
    log_debug!(
        "Blob {name} size is {}, making the new total dir size {}",
        format_bytes(size),
        if *total_size == u64::MAX {
            "overflow!".into()
        } else {
            format_bytes(*total_size)
        }
    );
    if *total_size > BLOB_DIR_MAX_SIZE {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EFBIG,
            "Blob {name} will cause blob directory to exceed its size limit. Not copying any further."
        ));
    }

    lseek(src_fd, initial, Whence::SeekSet)
        .map_err(failed(format!("rewind fd for blob {name}")))?;
    let (dest, dest_tmpname) =
        open_tmpfile_linkable_at(dest_dfd, name, OFlag::O_RDWR | OFlag::O_CLOEXEC)
            .map_err(failed(format!("create dest tmpfile for blob {name}")))?;
    let mut tmpfile = TmpfileCleanup::new(dest_dfd, dest_tmpname);

    fchmod(&dest, Mode::from_bits_truncate(0o644)).map_err(failed(format!("chmod blob {name}")))?;
    fchown(&dest, Some(Uid::from_raw(uid)), Some(Gid::from_raw(uid)))
        .map_err(failed(format!("chown blob {name}")))?;
    copy_bytes(src_fd, dest.as_fd(), BLOB_DIR_MAX_SIZE, CopyFlags::empty())
        .map_err(failed(format!("copy blob {name}")))?;

    // The source may have changed meanwhile, so what counts is the hash of the copy.
    lseek(&dest, 0, Whence::SeekSet).map_err(failed(format!("rewind blob {name} for rehash")))?;
    let hash = sha256_fd(dest.as_fd(), BLOB_DIR_MAX_SIZE)
        .map_err(failed(format!("rehash blob {name}")))?;
    if hash != *known_hash {
        log_warning!("Blob {name} has changed while we were copying it. Skipping.");
        return Ok(());
    }

    link_tmpfile_at(
        dest.as_fd(),
        dest_dfd,
        tmpfile.path(),
        name,
        LinkTmpfileFlags::empty(),
    )
    .map_err(failed(format!("link blob {name}")))?;
    tmpfile.disarm();
    Ok(())
}

fn install(base_dfd: BorrowedFd<'_>, from: &str, to: &str) -> Result {
    install_file(
        base_dfd,
        from,
        base_dfd,
        Some(to),
        InstallFileFlags::REPLACE,
    )
}

fn remove_temporary(base_dfd: BorrowedFd<'_>, name: &str) {
    let flags = RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::MISSING_OK;
    let _ = rm_rf_at(base_dfd, name, flags);
}

fn replace_blob_at(
    src_base_dfd: BorrowedFd<'_>,
    src_name: &str,
    dest_base_dfd: BorrowedFd<'_>,
    dest_name: &str,
    manifest: &Manifest,
    mode: mode_t,
    uid: uid_t,
) -> Result {
    let failed = |what: &'static str| move |e: Errno| log_debug_errno!(e, "Failed to {what}");

    let oflags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let src_dfd = match openat(src_base_dfd, src_name, oflags, Mode::empty()) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(failed("open src blob dir"))?,
    };

    let tmpname = tempfn_random(dest_name, None)?;
    let dest_dfd = open_mkdir_at(
        dest_base_dfd,
        &tmpname,
        OFlag::O_EXCL | OFlag::O_CLOEXEC,
        mode,
    )
    .map_err(failed("create/open dest blob dir"))?;

    let fill = || {
        let mut total_size = 0;
        let entries = readdir_all(src_dfd.as_fd(), RecurseDirFlags::SORT)
            .map_err(failed("read src blob dir"))?;
        for de in entries {
            // A name that is not UTF-8 is not suitable either.
            let name = &*de.name.to_string_lossy();
            let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
            let src_fd = openat(&src_dfd, de.name.as_c_str(), oflags, Mode::empty())
                .map_err(|e| log_debug_errno!(e, "Failed to open {name} in src blob dir"))?;
            match copy_one_blob(
                src_fd.as_fd(),
                dest_dfd.as_fd(),
                name,
                &mut total_size,
                uid,
                manifest,
            ) {
                Err(Errno::EFBIG) => break,
                r => r?,
            }
        }
        fchown(
            &dest_dfd,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(uid)),
        )
        .map_err(failed("chown dest blob dir"))?;
        install(dest_base_dfd, &tmpname, dest_name).map_err(failed("move dest blob dir into place"))
    };
    fill().inspect_err(|_| remove_temporary(dest_base_dfd, &tmpname))
}

fn open_system_blob_dir(access: OFlag) -> Result<OwnedFd> {
    let flags = access | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    open(home_system_blob_dir().as_str(), flags, Mode::empty())
}

/// Copies the blobs of the host into the home directory, or the other way round, depending on whose record won.
pub fn home_reconcile_blob_dirs(
    h: &UserRecord,
    root_fd: BorrowedFd<'_>,
    reconciled: UserReconcile,
) -> Result {
    if reconciled == UserReconcile::Identical {
        return Ok(());
    }
    let sys_base_dfd = open_system_blob_dir(OFlag::O_PATH)
        .map_err(|e| log_error_errno!(e, "Failed to open system blob dir"))?;
    let sys_base_dfd = sys_base_dfd.as_fd();
    let user_name = h.user_name.as_deref().ok_or(Errno::EINVAL)?;
    let manifest = &h.blob_manifest;

    if reconciled == UserReconcile::HostWon {
        replace_blob_at(
            sys_base_dfd,
            user_name,
            root_fd,
            ".identity-blob",
            manifest,
            0o700,
            h.uid,
        )
        .map_err(|e| log_error_errno!(e, "Failed to replace embedded blobs with system blobs"))?;
        log_info!("Replaced embedded blob dir with contents of system blob dir.");
    } else {
        replace_blob_at(
            root_fd,
            ".identity-blob",
            sys_base_dfd,
            user_name,
            manifest,
            0o755,
            0,
        )
        .map_err(|e| log_error_errno!(e, "Failed to replace system blobs with embedded blobs"))?;
        log_info!("Replaced system blob dir with contents of embedded blob dir.");
    }
    Ok(())
}

/// Puts the blobs that came with the record into place. `None` means that they stay as they are.
pub fn home_apply_new_blob_dir(h: &UserRecord, blobs: Option<&BlobFds>) -> Result {
    let Some(blobs) = blobs else { return Ok(()) };
    let base_dfd = open_system_blob_dir(OFlag::O_RDONLY)
        .map_err(|e| log_error_errno!(e, "Failed to open system blob base dir"))?;
    let base_dfd = base_dfd.as_fd();
    let user_name = h.user_name.as_deref().ok_or(Errno::EINVAL)?;

    if blobs.is_empty() {
        return rm_rf_at(
            base_dfd,
            user_name,
            RemoveFlags::PHYSICAL | RemoveFlags::MISSING_OK,
        )
        .map_err(|e| log_error_errno!(e, "Failed to empty out system blob dir"));
    }

    let tmpname = tempfn_random(user_name, None)?;
    let dfd = open_mkdir_at(base_dfd, &tmpname, OFlag::O_EXCL | OFlag::O_CLOEXEC, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create system blob dir"))?;

    let fill = || {
        let mut total_size = 0;
        for (filename, fd) in blobs {
            match copy_one_blob(
                fd.as_fd(),
                dfd.as_fd(),
                filename,
                &mut total_size,
                0,
                &h.blob_manifest,
            ) {
                Err(Errno::EFBIG) => break,
                r => r.map_err(|e| {
                    log_error_errno!(e, "Failed to copy {filename} into system blob dir")
                })?,
            }
        }
        install(base_dfd, &tmpname, user_name)
            .map_err(|e| log_error_errno!(e, "Failed to move system blob dir into place"))
    };
    fill().inspect_err(|_| remove_temporary(base_dfd, &tmpname))?;
    log_info!("Replaced system blob directory.");
    Ok(())
}

#[cfg(test)]
#[path = "tests/homework_blob.rs"]
mod tests;
