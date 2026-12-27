//! `src/import/pull-tar.c`: the download of an archive that becomes a directory or subvolume.

use std::io::stderr;
use std::os::fd::{AsFd, OwnedFd};

use nix::dir::Type;
use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::mkdir;
use sd_basic::btrfs_util::{
    BtrfsSnapshotFlags, btrfs_subvol_make_fallback, btrfs_subvol_snapshot_at,
};
use sd_basic::copy::{CopyFlags, copy_file_atomic, copy_tree};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::path_util::path_join;
use sd_basic::pidref::{KillOnDrop, PidRef};
use sd_basic::process_util::{WaitFlags, pidref_wait_for_terminate_and_check};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::time::{RateLimit, USEC_PER_MSEC};
use sd_basic::tmpfile_util::{tempfn_random, tempfn_random_child};
use sd_basic::uid_classification::uid_is_foreign;
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_warning_errno,
};
use sd_dissect::dissect_image::{
    DissectImageFlags, copy_tree_at_foreign, mountfsd_connect, mountfsd_make_directory,
    mountfsd_mount_directory_fd,
};
use sd_shared::daemon_util::sd_notify;
use sd_shared::import_util::{ImportVerify, import_assign_pool_quota_and_warn, tar_strip_suffixes};
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::{clear_progress_bar, draw_progress_bar};
use systemd_import::import_common::{
    ImportFlags, import_fork_tar_x, import_make_foreign_userns, import_mangle_os_tree_fd,
    import_remove_tree, import_validate_local,
};

use crate::Manager;
use crate::pull_common::{
    UnlinkOnDrop, VerifiedJobs, if_flag, pull_find_old_etags, pull_make_auxiliary_job,
    pull_make_path, pull_make_verification_jobs, pull_verify,
};
use crate::pull_job::{
    DiskFd, JobIdx, create_temporary, pull_job_begin, pull_job_new, pull_job_unref,
};

#[derive(Clone, Copy)]
enum TarProgress {
    Downloading,
    Verifying,
    Finalizing,
    Copying,
}

pub struct TarPull {
    flags: ImportFlags,
    /// None if the checksum is known.
    verify: Option<ImportVerify>,
    image_root: String,

    tar_job: Option<JobIdx>,
    checksum_job: Option<JobIdx>,
    signature_job: Option<JobIdx>,
    settings_job: Option<JobIdx>,

    local: Option<String>,

    tar_pid: Option<KillOnDrop>,

    temp_path: Option<String>,

    settings_path: Option<String>,
    settings_temp_path: UnlinkOnDrop,

    tree_fd: Option<OwnedFd>,
    userns_fd: Option<OwnedFd>,

    last_percent: Option<u32>,
    progress_ratelimit: RateLimit,
}

/// `rm_rf_subvolume_and_free()`
struct RemoveSubvolumeOnDrop(Option<String>);

impl Drop for RemoveSubvolumeOnDrop {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = rm_rf(
                p,
                RemoveFlags::ROOT
                    | RemoveFlags::PHYSICAL
                    | RemoveFlags::SUBVOLUME
                    | RemoveFlags::MISSING_OK
                    | RemoveFlags::CHMOD,
            );
        }
    }
}

impl TarPull {
    pub fn new(image_root: &str) -> Self {
        Self {
            flags: ImportFlags::empty(),
            verify: None,
            image_root: image_root.into(),
            tar_job: None,
            checksum_job: None,
            signature_job: None,
            settings_job: None,
            local: None,
            tar_pid: None,
            temp_path: None,
            settings_path: None,
            settings_temp_path: UnlinkOnDrop::default(),
            tree_fd: None,
            userns_fd: None,
            last_percent: None,
            progress_ratelimit: RateLimit::new(100 * USEC_PER_MSEC, 1),
        }
    }

    fn jobs(&self) -> impl Iterator<Item = JobIdx> {
        [
            self.tar_job,
            self.checksum_job,
            self.signature_job,
            self.settings_job,
        ]
        .into_iter()
        .flatten()
    }
}

/// `tar_pull_unref()`: stops everything and removes what is not finished.
pub fn tar_pull_unref(m: &mut Manager) {
    let mut p = std::mem::replace(&mut m.tar, TarPull::new(""));
    p.tar_pid = None;
    for j in p.jobs() {
        pull_job_unref(m, Some(j));
    }
    if let Some(temp_path) = &p.temp_path {
        let _ = import_remove_tree(temp_path, &mut p.userns_fd, p.flags);
    }
}

fn tar_pull_report_progress(m: &mut Manager, progress: TarProgress) {
    let percent = match progress {
        TarProgress::Downloading => {
            let p = &m.tar;
            let done = |j: JobIdx, share: u32| m.jobs[j].progress_percent * share / 100;
            let mut remain = 85;
            let mut percent = 0;
            for j in [p.checksum_job, p.signature_job, p.settings_job]
                .into_iter()
                .flatten()
            {
                percent += done(j, 5);
                remain -= 5;
            }
            percent + p.tar_job.map_or(0, |j| done(j, remain))
        }
        TarProgress::Verifying => 85,
        TarProgress::Finalizing => 90,
        TarProgress::Copying => 95,
    };

    let p = &mut m.tar;
    if p.last_percent == Some(percent) || !p.progress_ratelimit.below() {
        return;
    }

    sd_notify(&format!("X_IMPORT_PROGRESS={percent}%"));
    if isatty_safe(stderr().as_fd()) {
        draw_progress_bar(Some("Total:"), percent.into());
    }
    log_debug!("Combined progress {percent}%");

    p.last_percent = Some(percent);
}

fn tar_pull_make_path(m: &Manager, tar_job: JobIdx, suffix: Option<&str>) -> String {
    let job = &m.jobs[tar_job];
    pull_make_path(
        &job.url,
        job.etag.as_deref(),
        &m.tar.image_root,
        Some(".tar-"),
        suffix,
    )
}

/// Copies the tree in a user namespace, where the foreign UID range is ours.
fn copy_foreign(p: &mut TarPull, final_path: &str, t: &str) -> Result {
    let mount_failed = |e| log_error_errno!(e, "Failed to mount directory via mountfsd");
    let userns_fd = import_make_foreign_userns(&mut p.userns_fd)?;

    let mut mountfsd_link =
        mountfsd_connect().map_err(|e| log_error_errno!(e, "Failed to connect to mountfsd"))?;

    // Usually the download has opened the tree, but not if we have had it already.
    let tree_fd = match p.tree_fd.take() {
        Some(fd) => fd,
        None => {
            let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
            let directory_fd = open(final_path, flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open '{final_path}'"))?;
            let st = fstat(&directory_fd)
                .map_err(|e| log_error_errno!(e, "Failed to stat '{final_path}'"))?;
            if !uid_is_foreign(st.st_uid) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Image tree '{final_path}' is not owned by the foreign UID range, refusing."
                ));
            }
            mountfsd_mount_directory_fd(
                Some(&mut mountfsd_link),
                directory_fd.as_fd(),
                Some(userns_fd),
                DissectImageFlags::FOREIGN_UID,
            )
            .map_err(mount_failed)?
        }
    };
    let tree_fd: &OwnedFd = p.tree_fd.insert(tree_fd);

    let directory_fd = mountfsd_make_directory(
        Some(&mut mountfsd_link),
        t,
        None,
        DissectImageFlags::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to make directory via mountfsd"))?;
    let copy_fd = mountfsd_mount_directory_fd(
        Some(&mut mountfsd_link),
        directory_fd.as_fd(),
        Some(userns_fd),
        DissectImageFlags::FOREIGN_UID,
    )
    .map_err(mount_failed)?;

    copy_tree_at_foreign(tree_fd.as_fd(), copy_fd.as_fd(), userns_fd)
}

/// Makes a copy, which may be modified, under the name of the image. The original stays as it is.
fn tar_pull_make_local_copy(m: &mut Manager, tar_job: JobIdx, final_path: &str) -> Result {
    let p = &mut m.tar;
    let Some(local) = p.local.clone() else {
        return Ok(());
    };
    let flags = p.flags;
    let path = path_join(&[&p.image_root, &local]);

    let mut t = RemoveSubvolumeOnDrop(None);
    if flags.contains(ImportFlags::PULL_KEEP_DOWNLOAD) {
        let name = tempfn_random(&path, None)
            .map_err(|e| log_error_errno!(e, "Failed to generate temporary filename for {path}"))?;
        t.0 = Some(name.clone());

        if flags.contains(ImportFlags::FOREIGN_UID) {
            copy_foreign(p, final_path, &name)?;
        } else {
            let r = if flags.contains(ImportFlags::BTRFS_SUBVOL) {
                btrfs_subvol_snapshot_at(
                    AT_FDCWD,
                    final_path,
                    AT_FDCWD,
                    &name,
                    if_flag(flags, ImportFlags::BTRFS_QUOTA, BtrfsSnapshotFlags::QUOTA)
                        | BtrfsSnapshotFlags::FALLBACK_COPY
                        | BtrfsSnapshotFlags::FALLBACK_DIRECTORY
                        | BtrfsSnapshotFlags::RECURSIVE,
                )
                .map(drop)
            } else {
                copy_tree(final_path, &name, None, None, CopyFlags::HARDLINKS)
            };
            r.map_err(|e| log_error_errno!(e, "Failed to create original download image"))?;
        }
    }

    install_file(
        AT_FDCWD,
        t.0.as_deref().unwrap_or(final_path),
        AT_FDCWD,
        Some(&path),
        if_flag(flags, ImportFlags::FORCE, InstallFileFlags::REPLACE)
            | if_flag(
                flags,
                ImportFlags::READ_ONLY,
                InstallFileFlags::READ_ONLY | InstallFileFlags::GRACEFUL,
            )
            | if_flag(
                flags,
                ImportFlags::SYNC,
                InstallFileFlags::SYNCFS | InstallFileFlags::GRACEFUL,
            ),
    )
    .map_err(|e| log_error_errno!(e, "Failed to install local image '{path}'"))?;
    t.0 = None;

    clear_progress_bar(None);
    log_info!("Created new local image '{local}'.");

    if flags.contains(ImportFlags::PULL_SETTINGS) {
        tar_pull_copy_settings(m, tar_job, &local);
    }
    Ok(())
}

fn tar_pull_copy_settings(m: &mut Manager, tar_job: JobIdx, local: &str) {
    let settings_path = match m.tar.settings_path.take() {
        Some(path) => path,
        None => tar_pull_make_path(m, tar_job, Some(".nspawn")),
    };
    let flags = m.tar.flags;
    let local_settings = format!("{}/{local}.nspawn", m.tar.image_root);

    let r = if flags.contains(ImportFlags::PULL_KEEP_DOWNLOAD) {
        copy_file_atomic(
            &settings_path,
            &local_settings,
            0o664,
            if_flag(flags, ImportFlags::FORCE, CopyFlags::REPLACE)
                | if_flag(flags, ImportFlags::SYNC, CopyFlags::FSYNC_FULL),
        )
    } else {
        install_file(
            AT_FDCWD,
            &settings_path,
            AT_FDCWD,
            Some(&local_settings),
            if_flag(flags, ImportFlags::FORCE, InstallFileFlags::REPLACE)
                | if_flag(flags, ImportFlags::SYNC, InstallFileFlags::SYNCFS),
        )
    };
    match r {
        Ok(()) => log_info!("Created new settings file {local_settings}."),
        Err(Errno::EEXIST) => {
            log_full_errno_field!(
                LOG_WARNING,
                Errno::EEXIST,
                "Settings file {local_settings} already exists, not replacing."
            );
        }
        Err(Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                Errno::ENOENT,
                "Skipping creation of settings file, since none was found."
            );
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to install settings files {local_settings}, ignoring"
            );
        }
    }
    m.tar.settings_path = Some(settings_path);
}

/// `EIO` if tar did not like the archive.
pub fn wait_for_tar(tar_pid: &mut Option<KillOnDrop>) -> Result {
    let Some(mut child) = tar_pid.take() else {
        return Ok(());
    };
    let r = pidref_wait_for_terminate_and_check(Some("tar"), &child.pidref, WaitFlags::LOG);
    match r {
        Ok(status) => {
            // It is gone, there is nothing to kill.
            child.pidref.take();
            if status == libc::EXIT_SUCCESS {
                Ok(())
            } else {
                Err(Errno::EIO)
            }
        }
        Err(e) => {
            *tar_pid = Some(child);
            Err(e)
        }
    }
}

pub fn kill_on_drop(pidref: PidRef) -> KillOnDrop {
    KillOnDrop {
        pidref,
        signal: libc::SIGKILL,
    }
}

fn mangle(p: &TarPull) -> Result {
    let tree_fd = p.tree_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    import_mangle_os_tree_fd(tree_fd, p.userns_fd.as_ref().map(AsFd::as_fd), p.flags)
}

/// Puts everything into place once all jobs are over.
fn tar_pull_install(m: &mut Manager, tar_job: JobIdx) -> Result {
    let p = &mut m.tar;
    if let Some(j) = p.signature_job
        && let Some(e) = m.jobs[j].error
    {
        return Err(log_full_errno_field!(
            LOG_ERR,
            e,
            "Failed to retrieve signature file, cannot verify. (Try --verify=no?)"
        ));
    }

    m.jobs[tar_job].close_disk_fd();
    if let Some(j) = p.settings_job {
        m.jobs[j].close_disk_fd();
    }

    wait_for_tar(&mut p.tar_pid)?;

    let flags = p.flags;
    let etag_exists = m.jobs[tar_job].etag_exists;
    if !etag_exists {
        tar_pull_report_progress(m, TarProgress::Verifying);

        clear_progress_bar(None);
        let p = &m.tar;
        pull_verify(
            m,
            p.verify,
            tar_job,
            p.checksum_job,
            p.signature_job,
            VerifiedJobs {
                settings_job: p.settings_job,
                ..VerifiedJobs::default()
            },
        )?;
    }

    let sync = if_flag(
        flags,
        ImportFlags::SYNC,
        InstallFileFlags::SYNCFS | InstallFileFlags::GRACEFUL,
    );
    let read_only = InstallFileFlags::READ_ONLY | InstallFileFlags::GRACEFUL;

    if flags.contains(ImportFlags::DIRECT) {
        tar_pull_report_progress(m, TarProgress::Finalizing);

        let p = &m.tar;
        mangle(p)?;

        let local = p.local.as_deref().ok_or(Errno::EINVAL)?;
        return install_file(
            AT_FDCWD,
            local,
            AT_FDCWD,
            None,
            if_flag(flags, ImportFlags::READ_ONLY, read_only) | sync,
        )
        .map_err(|e| log_error_errno!(e, "Failed to finalize '{local}'"));
    }

    let final_path = tar_pull_make_path(m, tar_job, None);
    if !etag_exists {
        tar_pull_report_progress(m, TarProgress::Finalizing);
        mangle(&m.tar)?;

        install_file(
            AT_FDCWD,
            m.tar.temp_path.as_deref().ok_or(Errno::ENOENT)?,
            AT_FDCWD,
            Some(&final_path),
            if_flag(flags, ImportFlags::PULL_KEEP_DOWNLOAD, read_only) | sync,
        )
        .map_err(|e| log_error_errno!(e, "Failed to rename to final image name to {final_path}"))?;
        m.tar.temp_path = None;

        // Only together with the tree, so that both are always in sync.
        if let Some(j) = m.tar.settings_job
            && m.jobs[j].error.is_none()
        {
            // We might know the entity tag of the image only now, and it is part of the name.
            let settings_path = tar_pull_make_path(m, tar_job, Some(".nspawn"));
            let temp_path = &mut m.tar.settings_temp_path.0;
            m.tar.settings_path = Some(settings_path.clone());
            install_file(
                AT_FDCWD,
                temp_path.as_deref().ok_or(Errno::ENOENT)?,
                AT_FDCWD,
                Some(&settings_path),
                read_only | if_flag(flags, ImportFlags::SYNC, InstallFileFlags::FSYNC_FULL),
            )
            .map_err(|e| {
                log_error_errno!(e, "Failed to rename settings file to {settings_path}")
            })?;
            *temp_path = None;
        }
    }

    tar_pull_report_progress(m, TarProgress::Copying);
    tar_pull_make_local_copy(m, tar_job, &final_path)
}

/// Whether to go on without what `j` failed to download.
fn tar_pull_job_failed(m: &Manager, j: JobIdx, e: Errno) -> Result {
    clear_progress_bar(None);

    let p = &m.tar;
    if p.tar_job == Some(j) {
        if e == Errno::ENOMEDIUM {
            // HTTP 404
            log_full_errno_field!(LOG_ERR, e, "Failed to retrieve image file. (Wrong URL?)");
        } else {
            log_full_errno_field!(LOG_ERR, e, "Failed to retrieve image file.");
        }
        return Err(e);
    }
    if p.checksum_job == Some(j) {
        return Err(log_full_errno_field!(
            LOG_ERR,
            e,
            "Failed to retrieve SHA256 checksum, cannot verify. (Try --verify=no?)"
        ));
    }
    if p.signature_job == Some(j) {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "Signature job for {} failed, proceeding for now.",
            m.jobs[j].url
        );
    } else {
        log_full_errno_field!(
            LOG_INFO,
            e,
            "Settings file could not be retrieved, proceeding without."
        );
    }
    Ok(())
}

fn tar_pull_job_on_finished(m: &mut Manager, j: JobIdx) {
    if let Some(e) = m.jobs[j].error
        && let Err(e) = tar_pull_job_failed(m, j, e)
    {
        m.on_finished(Err(e));
        return;
    }

    if !m.tar.jobs().all(|j| m.jobs[j].is_complete()) {
        return;
    }
    if let Some(tar_job) = m.tar.tar_job {
        let r = tar_pull_install(m, tar_job);
        m.on_finished(r);
    }
}

/// Makes the directory to unpack to, and starts tar on it. Used for layers, too.
pub fn make_tree(
    where_: &str,
    image_root: &str,
    userns_fd: &mut Option<OwnedFd>,
    flags: ImportFlags,
) -> Result<(OwnedFd, DiskFd, KillOnDrop)> {
    let direct = flags.contains(ImportFlags::DIRECT);
    let tree_fd = if flags.contains(ImportFlags::FOREIGN_UID) {
        let userns_fd = import_make_foreign_userns(userns_fd)?;
        let mut mountfsd_link =
            mountfsd_connect().map_err(|e| log_error_errno!(e, "Failed to connect to mountfsd"))?;
        let directory_fd = mountfsd_make_directory(
            Some(&mut mountfsd_link),
            where_,
            None,
            DissectImageFlags::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to make directory via mountfsd"))?;
        mountfsd_mount_directory_fd(
            Some(&mut mountfsd_link),
            directory_fd.as_fd(),
            Some(userns_fd),
            DissectImageFlags::FOREIGN_UID,
        )
        .map_err(|e| log_error_errno!(e, "Failed to mount directory via mountfsd"))?
    } else {
        let r = if flags.contains(ImportFlags::BTRFS_SUBVOL) {
            btrfs_subvol_make_fallback(AT_FDCWD, where_, 0o755)
        } else {
            mkdir(where_, Mode::from_bits_truncate(0o755)).map(|()| false)
        };
        let is_subvolume = match r {
            // Fine in direct mode, otherwise our temporary name was not unique.
            Err(Errno::EEXIST) if direct => false,
            r => {
                r.map_err(|e| log_error_errno!(e, "Failed to create directory/subvolume {where_}"))?
            }
        };
        if is_subvolume && flags.contains(ImportFlags::BTRFS_QUOTA) {
            if !direct {
                let _ = import_assign_pool_quota_and_warn(image_root);
            }
            let _ = import_assign_pool_quota_and_warn(where_);
        }

        let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        open(where_, flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open '{where_}'"))?
    };

    let (disk_fd, tar_pid) =
        import_fork_tar_x(tree_fd.as_fd(), userns_fd.as_ref().map(AsFd::as_fd))?;
    Ok((tree_fd, DiskFd::Owned(disk_fd), kill_on_drop(tar_pid)))
}

fn tar_pull_job_on_open_disk_tar(m: &mut Manager, j: JobIdx) -> Result {
    let p = &mut m.tar;
    let direct = p.flags.contains(ImportFlags::DIRECT);
    let where_ = if direct {
        p.local.clone().ok_or(Errno::EINVAL)?
    } else {
        let path = match p.temp_path.take() {
            Some(path) => path,
            None => tempfn_random_child(Some(&p.image_root), Some("tar"))?,
        };
        p.temp_path.insert(path).clone()
    };

    let _ = mkdir_parents_label(&where_, 0o700);

    if p.flags.contains(ImportFlags::DIRECT | ImportFlags::FORCE) {
        let _ = rm_rf(
            &where_,
            RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
        );
    }

    let (tree_fd, disk_fd, tar_pid) = make_tree(&where_, &p.image_root, &mut p.userns_fd, p.flags)?;
    p.tree_fd = Some(tree_fd);
    p.tar_pid = Some(tar_pid);
    m.jobs[j].disk_fd = Some(disk_fd);
    Ok(())
}

fn tar_pull_job_on_open_disk_settings(m: &mut Manager, j: JobIdx) -> Result {
    let p = &mut m.tar;
    let path = tempfn_random_child(Some(&p.image_root), Some("settings"))?;
    let fd = create_temporary(&path)?;
    p.settings_temp_path.0 = Some(path);
    m.jobs[j].disk_fd = Some(fd);
    Ok(())
}

fn tar_pull_job_on_progress(m: &mut Manager, _: JobIdx) {
    tar_pull_report_progress(m, TarProgress::Downloading);
}

/// `verify` is None if there is a checksum.
pub fn tar_pull_start(
    m: &mut Manager,
    url: &str,
    local: Option<&str>,
    flags: ImportFlags,
    verify: Option<ImportVerify>,
    checksum: &[u8],
) -> Result {
    if !http_url_is_valid(url) && !file_url_is_valid(url) {
        return Err(Errno::EINVAL);
    }
    if local.is_some_and(|l| !import_validate_local(l, flags)) {
        return Err(Errno::EINVAL);
    }
    if m.tar.tar_job.is_some() {
        return Err(Errno::EBUSY);
    }

    m.tar.local = local.map(Into::into);
    m.tar.flags = flags;
    m.tar.verify = verify;

    // The archive itself
    let tar_job = pull_job_new(m, url);
    m.tar.tar_job = Some(tar_job);
    let job = &mut m.jobs[tar_job];
    job.on_finished = Some(tar_pull_job_on_finished);
    job.on_open_disk = Some(tar_pull_job_on_open_disk_tar);

    if !checksum.is_empty() {
        job.expected_checksum = checksum.to_vec();
        job.calc_checksum = true;
    } else {
        job.calc_checksum = verify != Some(ImportVerify::No);
    }

    if !flags.contains(ImportFlags::DIRECT) {
        job.old_etags =
            pull_find_old_etags(url, &m.tar.image_root, Type::Directory, Some(".tar-"), None)?;
    }

    (m.tar.checksum_job, m.tar.signature_job) =
        pull_make_verification_jobs(m, verify, url, tar_pull_job_on_finished)?;

    if flags.contains(ImportFlags::PULL_SETTINGS) {
        let j = pull_make_auxiliary_job(
            m,
            url,
            tar_strip_suffixes,
            ".nspawn",
            verify,
            tar_pull_job_on_open_disk_settings,
            tar_pull_job_on_finished,
        )?;
        m.tar.settings_job = Some(j);
    }

    for j in m.tar.jobs().collect::<Vec<_>>() {
        let job = &mut m.jobs[j];
        job.on_progress = Some(tar_pull_job_on_progress);
        job.sync = flags.contains(ImportFlags::SYNC);
        pull_job_begin(m, j)?;
    }
    Ok(())
}
