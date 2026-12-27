//! `src/import/pull-raw.c`: the download of a disk image, with the files that belong to it.

use std::os::fd::AsFd;

use nix::dir::Type;
use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::{Whence, lseek};
use sd_basic::copy::{CopyFlags, copy_bytes, copy_file_atomic, copy_times, copy_xattr};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::tmpfile_util::{tempfn_random, tempfn_random_child};
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_warning_errno,
};
use sd_shared::daemon_util::sd_notify;
use sd_shared::import_util::{ImportVerify, import_set_nocow_and_log, raw_strip_suffixes};
use sd_shared::install_file::{InstallFileFlags, install_file};
use systemd_import::import_common::{ImportFlags, import_validate_local};
use systemd_import::qcow2_util::{qcow2_convert, qcow2_detect};

use crate::Manager;
use crate::pull_common::{
    UnlinkOnDrop, VerifiedJobs, if_flag, pull_find_old_etags, pull_make_auxiliary_job,
    pull_make_path, pull_make_verification_jobs, pull_url_needs_checksum, pull_verify,
};
use crate::pull_job::{
    DiskFd, JobIdx, PullJobOpenDisk, create_temporary, pull_job_begin, pull_job_new, pull_job_unref,
};

#[derive(Clone, Copy)]
enum RawProgress {
    Downloading,
    Verifying,
    Unpacking,
    Finalizing,
    Copying,
}

/// A small file that belongs to the image.
struct Auxiliary {
    /// Whether to download it.
    flag: ImportFlags,
    suffix: &'static str,
    /// For the name of the temporary file.
    extra: &'static str,
    /// Its share of the progress.
    percent: u32,
    not_retrieved: &'static str,

    job: Option<JobIdx>,
    path: Option<String>,
    temp_path: UnlinkOnDrop,
}

impl Auxiliary {
    fn new(
        flag: ImportFlags,
        suffix: &'static str,
        extra: &'static str,
        percent: u32,
        not_retrieved: &'static str,
    ) -> Self {
        Self {
            flag,
            suffix,
            extra,
            percent,
            not_retrieved,
            job: None,
            path: None,
            temp_path: UnlinkOnDrop::default(),
        }
    }
}

const SETTINGS: usize = 0;
const ROOTHASH: usize = 1;
const ROOTHASH_SIGNATURE: usize = 2;
const VERITY: usize = 3;

pub struct RawPull {
    flags: ImportFlags,
    /// None if the checksum is known.
    verify: Option<ImportVerify>,
    image_root: String,

    offset: u64,

    raw_job: Option<JobIdx>,
    checksum_job: Option<JobIdx>,
    signature_job: Option<JobIdx>,
    auxiliary: [Auxiliary; 4],

    /// With `DIRECT` the path to write to, else the name of the image.
    local: Option<String>,

    temp_path: UnlinkOnDrop,
}

impl RawPull {
    pub fn new(image_root: &str) -> Self {
        Self {
            flags: ImportFlags::empty(),
            verify: None,
            image_root: image_root.into(),
            offset: u64::MAX,
            raw_job: None,
            checksum_job: None,
            signature_job: None,
            auxiliary: [
                Auxiliary::new(
                    ImportFlags::PULL_SETTINGS,
                    ".nspawn",
                    "settings",
                    5,
                    "Settings file could not be retrieved, proceeding without.",
                ),
                Auxiliary::new(
                    ImportFlags::PULL_ROOTHASH,
                    ".roothash",
                    "roothash",
                    5,
                    "Root hash file could not be retrieved, proceeding without.",
                ),
                Auxiliary::new(
                    ImportFlags::PULL_ROOTHASH_SIGNATURE,
                    ".roothash.p7s",
                    "roothash.p7s",
                    5,
                    "Root hash signature file could not be retrieved, proceeding without.",
                ),
                Auxiliary::new(
                    ImportFlags::PULL_VERITY,
                    ".verity",
                    "verity",
                    10,
                    "Verity integrity file could not be retrieved, proceeding without.",
                ),
            ],
            local: None,
            temp_path: UnlinkOnDrop::default(),
        }
    }

    fn jobs(&self) -> impl Iterator<Item = JobIdx> {
        [self.raw_job, self.checksum_job, self.signature_job]
            .into_iter()
            .chain(self.auxiliary.each_ref().map(|a| a.job))
            .flatten()
    }
}

/// `raw_pull_unref()`: stops the jobs and removes the temporary files.
pub fn raw_pull_unref(m: &mut Manager) {
    let p = std::mem::replace(&mut m.raw, RawPull::new(""));
    for j in p.jobs() {
        pull_job_unref(m, Some(j));
    }
}

fn raw_pull_report_progress(m: &Manager, progress: RawProgress) {
    let percent = match progress {
        RawProgress::Downloading => {
            let p = &m.raw;
            let done = |j: JobIdx, share: u32| m.jobs[j].progress_percent * share / 100;
            let mut remain = 80;
            let mut percent = 0;
            let small = [(p.checksum_job, 5), (p.signature_job, 5)];
            let auxiliary = p.auxiliary.each_ref().map(|a| (a.job, a.percent));
            for (j, share) in small.into_iter().chain(auxiliary) {
                if let Some(j) = j {
                    percent += done(j, share);
                    remain -= share;
                }
            }
            percent + p.raw_job.map_or(0, |j| done(j, remain))
        }
        RawProgress::Verifying => 80,
        RawProgress::Unpacking => 85,
        RawProgress::Finalizing => 90,
        RawProgress::Copying => 95,
    };
    sd_notify(&format!("X_IMPORT_PROGRESS={percent}%"));
    log_debug!("Combined progress {percent}%");
}

fn raw_pull_maybe_convert_qcow2(m: &mut Manager, raw_job: JobIdx, final_path: &str) -> Result {
    if !m.raw.flags.contains(ImportFlags::CONVERT_QCOW2) {
        return Ok(());
    }

    let job = &mut m.jobs[raw_job];
    let disk_fd = job.disk_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    if !qcow2_detect(disk_fd)
        .map_err(|e| log_error_errno!(e, "Failed to detect whether this is a QCOW2 image"))?
    {
        return Ok(());
    }

    let f = tempfn_random(final_path, None)?;
    let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let converted_fd = open(f.as_str(), flags, Mode::from_bits_truncate(0o664))
        .map_err(|e| log_error_errno!(e, "Failed to create {f}"))?;
    import_set_nocow_and_log(converted_fd.as_fd(), &f);
    let t = UnlinkOnDrop(Some(f));

    log_info!("Unpacking QCOW2 file.");

    qcow2_convert(disk_fd, converted_fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to convert qcow2 image"))?;

    // This removes the previous one.
    m.raw.temp_path = t;
    job.disk_fd = Some(DiskFd::Owned(converted_fd));
    Ok(())
}

fn raw_pull_make_path(m: &Manager, raw_job: JobIdx, suffix: &str) -> String {
    let job = &m.jobs[raw_job];
    pull_make_path(
        &job.url,
        job.etag.as_deref(),
        &m.raw.image_root,
        Some(".raw-"),
        Some(suffix),
    )
}

fn raw_pull_copy_auxiliary_file(m: &mut Manager, raw_job: JobIdx, which: usize, local: &str) {
    let suffix = m.raw.auxiliary[which].suffix;
    let path = match m.raw.auxiliary[which].path.take() {
        Some(path) => path,
        None => raw_pull_make_path(m, raw_job, suffix),
    };

    let p = &mut m.raw;
    let local = format!("{}/{local}{suffix}", p.image_root);
    let r = if p.flags.contains(ImportFlags::PULL_KEEP_DOWNLOAD) {
        copy_file_atomic(
            &path,
            &local,
            0o644,
            if_flag(p.flags, ImportFlags::FORCE, CopyFlags::REPLACE)
                | if_flag(p.flags, ImportFlags::SYNC, CopyFlags::FSYNC_FULL),
        )
    } else {
        install_file(
            AT_FDCWD,
            &path,
            AT_FDCWD,
            Some(&local),
            if_flag(p.flags, ImportFlags::FORCE, InstallFileFlags::REPLACE)
                | if_flag(p.flags, ImportFlags::SYNC, InstallFileFlags::SYNCFS),
        )
    };
    match r {
        Ok(()) => log_info!("Created new file {local}."),
        Err(Errno::EEXIST) => {
            log_full_errno_field!(
                LOG_WARNING,
                Errno::EEXIST,
                "File {local} already exists, not replacing."
            );
        }
        Err(Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                Errno::ENOENT,
                "Skipping creation of auxiliary file, since none was found."
            );
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to install file {local}, ignoring");
        }
    }
    p.auxiliary[which].path = Some(path);
}

fn raw_pull_make_local_copy(m: &mut Manager, raw_job: JobIdx, final_path: &str) -> Result {
    let Some(local) = m.raw.local.clone() else {
        return Ok(());
    };

    let job = &mut m.jobs[raw_job];
    if job.etag_exists {
        // We have downloaded this one previously.
        let flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let fd = open(final_path, flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open vendor image"))?;
        job.disk_fd = Some(DiskFd::Owned(fd));
    } else {
        let fd = job.disk_fd.as_ref().ok_or(Errno::EBADF)?;
        lseek(fd, 0, Whence::SeekSet)
            .map_err(|e| log_error_errno!(e, "Failed to seek to beginning of vendor image"))?;
    }
    let disk_fd = job.disk_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();

    let p = &m.raw;
    let path = format!("{}/{local}.raw", p.image_root);

    let mut tp = UnlinkOnDrop(None);
    if p.flags.contains(ImportFlags::PULL_KEEP_DOWNLOAD) {
        let f = tempfn_random(&path, None)?;
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let dfd = open(f.as_str(), flags, Mode::from_bits_truncate(0o664))
            .map_err(|e| log_error_errno!(e, "Failed to create writable copy of image"))?;
        // Else images that are written to in place get fragmented on file systems like btrfs.
        import_set_nocow_and_log(dfd.as_fd(), &f);
        tp.0 = Some(f);

        copy_bytes(disk_fd, dfd.as_fd(), u64::MAX, CopyFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to make writable copy of image"))?;
        let _ = copy_times(disk_fd, dfd.as_fd(), CopyFlags::CRTIME);
        let _ = copy_xattr(disk_fd, "", dfd.as_fd(), "", CopyFlags::empty());
    }

    install_file(
        AT_FDCWD,
        tp.0.as_deref().unwrap_or(final_path),
        AT_FDCWD,
        Some(&path),
        if_flag(p.flags, ImportFlags::FORCE, InstallFileFlags::REPLACE)
            | if_flag(p.flags, ImportFlags::READ_ONLY, InstallFileFlags::READ_ONLY)
            | if_flag(p.flags, ImportFlags::SYNC, InstallFileFlags::FSYNC_FULL),
    )
    .map_err(|e| log_error_errno!(e, "Failed to move local image into place '{path}'"))?;
    tp.0 = None;

    log_info!("Created new local image '{local}'.");

    for which in [SETTINGS, ROOTHASH, ROOTHASH_SIGNATURE, VERITY] {
        if m.raw.flags.contains(m.raw.auxiliary[which].flag) {
            raw_pull_copy_auxiliary_file(m, raw_job, which, &local);
        }
    }
    Ok(())
}

fn raw_pull_rename_auxiliary_file(m: &mut Manager, raw_job: JobIdx, which: usize) -> Result {
    // We might know the entity tag of the image only now, and it is part of the name.
    let path = raw_pull_make_path(m, raw_job, m.raw.auxiliary[which].suffix);
    m.raw.auxiliary[which].path = Some(path.clone());

    let p = &mut m.raw;
    let sync = if_flag(p.flags, ImportFlags::SYNC, InstallFileFlags::FSYNC_FULL);
    let temp_path = &mut p.auxiliary[which].temp_path.0;
    install_file(
        AT_FDCWD,
        temp_path.as_deref().ok_or(Errno::ENOENT)?,
        AT_FDCWD,
        Some(&path),
        InstallFileFlags::READ_ONLY | sync,
    )
    .map_err(|e| log_error_errno!(e, "Failed to move '{path}' into place"))?;
    *temp_path = None;
    Ok(())
}

/// Puts everything into place once all jobs are over.
fn raw_pull_install(m: &mut Manager, raw_job: JobIdx) -> Result {
    if let Some(j) = m.raw.signature_job
        && let Some(e) = m.jobs[j].error
    {
        return Err(log_full_errno_field!(
            LOG_ERR,
            e,
            "Failed to retrieve signature file, cannot verify. (Try --verify=no?)"
        ));
    }

    for j in m
        .raw
        .auxiliary
        .each_ref()
        .map(|a| a.job)
        .into_iter()
        .flatten()
    {
        m.jobs[j].close_disk_fd();
    }

    if !m.jobs[raw_job].etag_exists {
        raw_pull_report_progress(m, RawProgress::Verifying);
        let p = &m.raw;
        pull_verify(
            m,
            p.verify,
            raw_job,
            p.checksum_job,
            p.signature_job,
            VerifiedJobs {
                settings_job: p.auxiliary[SETTINGS].job,
                roothash_job: p.auxiliary[ROOTHASH].job,
                roothash_signature_job: p.auxiliary[ROOTHASH_SIGNATURE].job,
                verity_job: p.auxiliary[VERITY].job,
            },
        )?;
    }

    if m.raw.flags.contains(ImportFlags::DIRECT) {
        raw_pull_report_progress(m, RawProgress::Finalizing);
        let p = &m.raw;
        if let Some(local) = &p.local {
            let read_only = if p.offset == u64::MAX {
                if_flag(p.flags, ImportFlags::READ_ONLY, InstallFileFlags::READ_ONLY)
            } else {
                InstallFileFlags::empty()
            };
            install_file(
                AT_FDCWD,
                local,
                AT_FDCWD,
                None,
                read_only | if_flag(p.flags, ImportFlags::SYNC, InstallFileFlags::FSYNC_FULL),
            )
            .map_err(|e| log_error_errno!(e, "Failed to finalize raw file to '{local}'"))?;
        }
        return Ok(());
    }

    let final_path = raw_pull_make_path(m, raw_job, ".raw");

    if !m.jobs[raw_job].etag_exists {
        // This is a new download.
        raw_pull_report_progress(m, RawProgress::Unpacking);
        raw_pull_maybe_convert_qcow2(m, raw_job, &final_path)?;

        raw_pull_report_progress(m, RawProgress::Finalizing);
        let p = &mut m.raw;
        install_file(
            AT_FDCWD,
            p.temp_path.0.as_deref().ok_or(Errno::ENOENT)?,
            AT_FDCWD,
            Some(&final_path),
            if_flag(
                p.flags,
                ImportFlags::PULL_KEEP_DOWNLOAD,
                InstallFileFlags::READ_ONLY,
            ) | if_flag(p.flags, ImportFlags::SYNC, InstallFileFlags::FSYNC_FULL),
        )
        .map_err(|e| log_error_errno!(e, "Failed to move raw file to '{final_path}'"))?;
        p.temp_path.0 = None;

        for which in [SETTINGS, ROOTHASH, ROOTHASH_SIGNATURE, VERITY] {
            if let Some(j) = m.raw.auxiliary[which].job
                && m.jobs[j].error.is_none()
            {
                raw_pull_rename_auxiliary_file(m, raw_job, which)?;
            }
        }
    }

    raw_pull_report_progress(m, RawProgress::Copying);
    raw_pull_make_local_copy(m, raw_job, &final_path)
}

/// Whether to go on without what `j` failed to download. Only the main job and the checksum are essential. The signature
/// might not be needed, because it can be part of the checksum file.
fn raw_pull_job_failed(m: &Manager, j: JobIdx, e: Errno) -> Result {
    let p = &m.raw;
    if p.raw_job == Some(j) {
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
    } else if let Some(a) = p.auxiliary.iter().find(|a| a.job == Some(j)) {
        log_full_errno_field!(LOG_INFO, e, "{}", a.not_retrieved);
    }
    Ok(())
}

fn raw_pull_job_on_finished(m: &mut Manager, j: JobIdx) {
    if let Some(e) = m.jobs[j].error
        && let Err(e) = raw_pull_job_failed(m, j, e)
    {
        m.on_finished(Err(e));
        return;
    }

    // We only do something when we got all files, or know that we have them already.
    if !m.raw.jobs().all(|j| m.jobs[j].is_complete()) {
        return;
    }
    if let Some(raw_job) = m.raw.raw_job {
        let r = raw_pull_install(m, raw_job);
        m.on_finished(r);
    }
}

fn raw_pull_job_on_open_disk_raw(m: &mut Manager, j: JobIdx) -> Result {
    let p = &mut m.raw;
    let fd = if p.flags.contains(ImportFlags::DIRECT) {
        let Some(local) = &p.local else {
            m.jobs[j].disk_fd = Some(DiskFd::Stdout);
            return Ok(());
        };
        let _ = mkdir_parents_label(local, 0o700);
        let whole = p.offset == u64::MAX;
        let mut flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        if whole {
            flags |= OFlag::O_TRUNC | OFlag::O_CREAT;
        }
        let fd = open(local.as_str(), flags, Mode::from_bits_truncate(0o664))
            .map_err(|e| log_error_errno!(e, "Failed to open destination '{local}'"))?;
        if whole {
            import_set_nocow_and_log(fd.as_fd(), local);
        }
        DiskFd::Owned(fd)
    } else {
        let path = tempfn_random_child(Some(&p.image_root), Some("raw"))?;
        let fd = create_temporary(&path)?;
        import_set_nocow_and_log(fd.as_fd(), &path);
        p.temp_path.0 = Some(path);
        fd
    };
    m.jobs[j].disk_fd = Some(fd);
    Ok(())
}

fn raw_pull_job_on_open_disk_auxiliary(m: &mut Manager, j: JobIdx) -> Result {
    let p = &mut m.raw;
    let a = p
        .auxiliary
        .iter_mut()
        .find(|a| a.job == Some(j))
        .ok_or(Errno::EINVAL)?;
    let path = tempfn_random_child(Some(&p.image_root), Some(a.extra))?;
    let fd = create_temporary(&path)?;
    a.temp_path.0 = Some(path);
    m.jobs[j].disk_fd = Some(fd);
    Ok(())
}

fn raw_pull_job_on_progress(m: &mut Manager, _: JobIdx) {
    raw_pull_report_progress(m, RawProgress::Downloading);
}

/// What `raw_pull_start()` downloads and where to. `offset` and `size_max` are `u64::MAX` if they are not set.
pub struct RawPullArguments<'a> {
    pub url: &'a str,
    pub local: Option<&'a str>,
    pub offset: u64,
    pub size_max: u64,
    pub flags: ImportFlags,
    /// None if there is a checksum.
    pub verify: Option<ImportVerify>,
    pub checksum: &'a [u8],
}

pub fn raw_pull_start(m: &mut Manager, a: &RawPullArguments) -> Result {
    let RawPullArguments { url, flags, .. } = *a;
    if !http_url_is_valid(url) && !file_url_is_valid(url) {
        return Err(Errno::EINVAL);
    }
    if a.local.is_some_and(|l| !import_validate_local(l, flags)) {
        return Err(Errno::EINVAL);
    }
    if m.raw.raw_job.is_some() {
        return Err(Errno::EBUSY);
    }

    m.raw.local = a.local.map(Into::into);
    m.raw.flags = flags;
    m.raw.verify = a.verify;

    // The image itself
    let raw_job = pull_job_new(m, url);
    m.raw.raw_job = Some(raw_job);
    let job = &mut m.jobs[raw_job];
    job.on_finished = Some(raw_pull_job_on_finished);
    job.on_open_disk = Some(raw_pull_job_on_open_disk_raw);

    if !a.checksum.is_empty() {
        job.expected_checksum = a.checksum.to_vec();
        job.calc_checksum = true;
    } else if a.verify != Some(ImportVerify::No) {
        // A checksum file or signature is verified by gpg instead, for which it has to be in memory, too.
        job.calc_checksum = pull_url_needs_checksum(url)?;
        job.force_memory = !job.calc_checksum;
    }

    if a.size_max != u64::MAX {
        job.uncompressed_max = a.size_max;
    }
    if a.offset != u64::MAX {
        job.offset = a.offset;
        m.raw.offset = a.offset;
    }
    job.zero_fill = flags.contains(ImportFlags::ZERO_FILL);

    if !flags.contains(ImportFlags::DIRECT) {
        job.old_etags = pull_find_old_etags(
            url,
            &m.raw.image_root,
            Type::File,
            Some(".raw-"),
            Some(".raw"),
        )?;
    }

    (m.raw.checksum_job, m.raw.signature_job) =
        pull_make_verification_jobs(m, a.verify, url, raw_pull_job_on_finished)?;

    let on_open_disk: PullJobOpenDisk = raw_pull_job_on_open_disk_auxiliary;
    for which in [SETTINGS, ROOTHASH, ROOTHASH_SIGNATURE, VERITY] {
        if flags.contains(m.raw.auxiliary[which].flag) {
            let j = pull_make_auxiliary_job(
                m,
                url,
                |name| Ok(raw_strip_suffixes(name)),
                m.raw.auxiliary[which].suffix,
                a.verify,
                on_open_disk,
                raw_pull_job_on_finished,
            )?;
            m.raw.auxiliary[which].job = Some(j);
        }
    }

    for j in m.raw.jobs().collect::<Vec<_>>() {
        let job = &mut m.jobs[j];
        job.on_progress = Some(raw_pull_job_on_progress);
        job.sync = flags.contains(ImportFlags::SYNC);
        pull_job_begin(m, j)?;
    }
    Ok(())
}
