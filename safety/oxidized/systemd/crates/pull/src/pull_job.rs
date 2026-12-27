//! `src/import/pull-job.c`: the download of one file.

use std::ops::{Index, IndexMut};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, futimens};
use nix::sys::time::TimeSpec;
use nix::unistd::{Whence, fsync, ftruncate, lseek64};
use sd_basic::format_util::format_bytes;
use sd_basic::hexdecoct::hexmem;
use sd_basic::io_util::{loop_write, sparse_write};
use sd_basic::log::LOG_ERR;
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::parse_util::safe_atou64;
use sd_basic::sync_util::fsync_full;
use sd_basic::time::{USEC_PER_SEC, Usec, format_timespan, now, timespec_store};
use sd_basic::xattr_util::{fd_setcrtime, xsetxattr_full};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info};
use sd_shared::compressor::{Compressor, decompressor_detect, decompressor_force_off};
use sd_shared::crypto_util::{DigestContext, dlopen_libcrypto};
use sd_shared::curl_util::{
    CURLE_FILE_COULDNT_READ_FILE, CURLE_OK, CURLOPT_NOPROGRESS, CURLcode, CurlEasy, CurlSlot,
    curl_easy_strerror, curl_glue_make, curl_glue_perform_async, curl_header_strdup,
    curl_parse_http_time, curl_slot_unref,
};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use systemd_import::import_common::import_zero_fill;

use crate::Manager;

const SIZE_MAX_DEFAULT: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullJobState {
    Init,
    /// Still reading into the payload, to find out what we have.
    Analyzing,
    /// Writing to the destination.
    Running,
    Done,
    Failed,
}

/// Where the data goes.
pub enum DiskFd {
    Owned(OwnedFd),
    Stdout,
}

impl AsFd for DiskFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Owned(fd) => fd.as_fd(),
            // SAFETY: standard output stays open.
            Self::Stdout => unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) },
        }
    }
}

/// A new file with this name, whose directory is made if necessary.
pub fn create_temporary(path: &str) -> Result<DiskFd> {
    let _ = mkdir_parents_label(path, 0o700);
    let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    open(path, flags, Mode::from_bits_truncate(0o664))
        .map(DiskFd::Owned)
        .map_err(|e| log_error_errno!(e, "Failed to create {path}"))
}

/// A job of [`Jobs`]. It is not used for another one after this one is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct JobIdx(usize);

#[derive(Default)]
pub struct Jobs(Vec<Option<PullJob>>);

impl Index<JobIdx> for Jobs {
    type Output = PullJob;

    #[expect(
        clippy::panic,
        reason = "a job that is freed but still in use is a bug, as in C"
    )]
    fn index(&self, j: JobIdx) -> &PullJob {
        self.0[j.0]
            .as_ref()
            .unwrap_or_else(|| panic!("{j:?} is gone"))
    }
}

impl IndexMut<JobIdx> for Jobs {
    #[expect(
        clippy::panic,
        reason = "a job that is freed but still in use is a bug, as in C"
    )]
    fn index_mut(&mut self, j: JobIdx) -> &mut PullJob {
        self.0[j.0]
            .as_mut()
            .unwrap_or_else(|| panic!("{j:?} is gone"))
    }
}

pub type PullJobFinished = fn(&mut Manager, JobIdx);
pub type PullJobOpenDisk = fn(&mut Manager, JobIdx) -> Result;
pub type PullJobProgress = fn(&mut Manager, JobIdx);
/// Returns another URL to try.
pub type PullJobNotFound = fn(&mut Manager, JobIdx) -> Result<Option<String>>;

pub struct PullJob {
    pub state: PullJobState,
    pub error: Option<Errno>,

    pub url: String,
    pub description: Option<String>,

    pub on_finished: Option<PullJobFinished>,
    pub on_open_disk: Option<PullJobOpenDisk>,
    pub on_progress: Option<PullJobProgress>,
    pub on_not_found: Option<PullJobNotFound>,

    slot: Option<CurlSlot<Manager>>,
    request_header: Vec<String>,

    pub etag: Option<Vec<u8>>,
    pub old_etags: Vec<String>,
    pub etag_exists: bool,

    content_length: u64,
    written_compressed: u64,
    written_uncompressed: u64,
    /// `u64::MAX` if the whole file is ours.
    pub offset: u64,

    pub uncompressed_max: u64,
    pub compressed_max: u64,
    pub expected_content_length: u64,

    pub payload: Vec<u8>,

    pub disk_fd: Option<DiskFd>,
    disk_stat: Option<FileStat>,

    mtime: Usec,
    pub content_type: Option<String>,

    compress: Option<Compressor>,

    pub progress_percent: u32,
    start_usec: Usec,
    last_status_usec: Usec,

    pub calc_checksum: bool,
    checksum_ctx: Option<DigestContext>,
    pub checksum: Vec<u8>,
    pub expected_checksum: Vec<u8>,

    pub sync: bool,
    /// Keep the data in memory even if it is written to disk.
    pub force_memory: bool,
    pub zero_fill: bool,

    pub authentication_challenge: Option<String>,
}

impl PullJob {
    pub fn is_complete(&self) -> bool {
        matches!(self.state, PullJobState::Done | PullJobState::Failed)
    }

    fn description(&self) -> &str {
        self.description.as_deref().unwrap_or(&self.url)
    }

    fn is_of_type(&self, type_: SFlag) -> bool {
        self.disk_stat
            .is_some_and(|st| SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == type_)
    }

    pub fn close_disk_fd(&mut self) {
        self.disk_fd = None;
    }

    pub fn add_request_header(&mut self, hdr: String) {
        self.request_header.push(hdr);
    }

    pub fn set_accept(&mut self, l: &[&str]) {
        if !l.is_empty() {
            self.add_request_header(format!("Accept: {}", l.join(", ")));
        }
    }

    pub fn set_bearer_token(&mut self, token: &str) {
        self.add_request_header(format!("Authorization: Bearer {token}"));
    }

    fn content_length_effective(&self) -> u64 {
        if self.expected_content_length != u64::MAX {
            self.expected_content_length
        } else {
            self.content_length
        }
    }

    fn write_uncompressed(&mut self, p: &[u8]) -> Result {
        let Some(end) = self.written_uncompressed.checked_add(p.len() as u64) else {
            return Err(log_error_synthetic!(
                Errno::EOVERFLOW,
                "File too large, overflow"
            ));
        };
        let left = self
            .uncompressed_max
            .saturating_sub(self.written_uncompressed);
        let too_much = end > self.uncompressed_max;
        // We have the data in memory already, so it might as well be written up to the maximum.
        let p = if too_much {
            &p[..usize::try_from(left).unwrap_or(p.len())]
        } else {
            p
        };

        if !(too_much && left == 0) {
            if let Some(fd) = &self.disk_fd {
                let failed = |e| log_error_errno!(e, "Failed to write file");
                if self.is_of_type(SFlag::S_IFREG) && self.offset == u64::MAX {
                    let n = sparse_write(fd.as_fd(), p, 64).map_err(failed)?;
                    if n < p.len() {
                        return Err(log_error_synthetic!(Errno::EIO, "Short write"));
                    }
                } else {
                    loop_write(fd.as_fd(), p).map_err(failed)?;
                }
            }

            if self.disk_fd.is_none() || self.force_memory {
                self.payload.extend_from_slice(p);
            }

            self.written_uncompressed += p.len() as u64;
        }

        if too_much {
            return Err(log_error_synthetic!(
                Errno::EFBIG,
                "File overly large, refusing."
            ));
        }
        Ok(())
    }

    /// Without data this finishes the decompression.
    fn decompressor_push(&mut self, data: &[u8]) -> Result {
        let mut compress = self.compress.take().ok_or(Errno::EINVAL)?;
        let r = compress.push(data, &mut |p| self.write_uncompressed(p));
        self.compress = Some(compress);
        r
    }

    fn write_compressed(&mut self, data: &[u8]) -> Result {
        if data.is_empty() {
            return Ok(());
        }

        let Some(end) = self.written_compressed.checked_add(data.len() as u64) else {
            return Err(log_error_synthetic!(
                Errno::EOVERFLOW,
                "File too large, overflow"
            ));
        };
        if end > self.compressed_max {
            return Err(log_error_synthetic!(
                Errno::EFBIG,
                "File overly large, refusing."
            ));
        }
        let cl = self.content_length_effective();
        if cl != u64::MAX && end > cl {
            return Err(log_error_synthetic!(
                Errno::EFBIG,
                "Content length incorrect."
            ));
        }

        if let Some(ctx) = &mut self.checksum_ctx {
            ctx.update(data)
                .map_err(|_e| log_error_synthetic!(Errno::EIO, "Could not hash chunk."))?;
        }

        self.decompressor_push(data)?;
        self.written_compressed = end;
        Ok(())
    }

    /// Checks the digest of what we got against the one that was asked for, if any.
    fn finish_checksum(&mut self) -> Result {
        let Some(ctx) = self.checksum_ctx.take() else {
            return Ok(());
        };
        self.checksum = ctx
            .finish()
            .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to get checksum."))?;
        log_debug!(
            "SHA256 of {} is {}.",
            self.description(),
            hexmem(&self.checksum)
        );
        if !self.expected_checksum.is_empty() && self.checksum != self.expected_checksum {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Checksum of downloaded resource does not match expected checksum, yikes."
            ));
        }
        Ok(())
    }

    /// Size, attributes and times, but only if the whole file is ours, and then makes sure that all of it is on disk.
    fn finish_disk(&self) -> Result {
        let Some(fd) = self.disk_fd.as_ref().map(AsFd::as_fd) else {
            return Ok(());
        };

        if self.is_of_type(SFlag::S_IFREG) {
            if self.offset == u64::MAX {
                if self.written_compressed > 0 {
                    // The file may end with a hole, which we have only skipped.
                    ftruncate(fd, self.written_uncompressed.cast_signed())
                        .map_err(|e| log_error_errno!(e, "Failed to truncate file"))?;
                }

                if let Some(etag) = &self.etag {
                    let _ = xsetxattr_full(fd, "", 0, "user.source_etag", etag, 0);
                }
                let _ = xsetxattr_full(fd, "", 0, "user.source_url", self.url.as_bytes(), 0);

                if self.mtime != 0 {
                    let ut = TimeSpec::from_timespec(timespec_store(self.mtime));
                    if let Err(e) = futimens(fd, &ut, &ut) {
                        log_debug_errno!(
                            e,
                            "Failed to adjust atime/mtime of created image, ignoring"
                        );
                    }
                    if let Err(e) = fd_setcrtime(fd, self.mtime) {
                        log_debug_errno!(e, "Failed to adjust crtime of created image, ignoring");
                    }
                }
            }

            if self.sync {
                fsync_full(fd)
                    .map_err(|e| log_error_errno!(e, "Failed to synchronize file to disk"))?;
            }
        } else if self.is_of_type(SFlag::S_IFBLK) && self.sync {
            fsync(fd).map_err(|e| log_error_errno!(e, "Failed to synchronize block device"))?;
        }
        Ok(())
    }
}

pub fn pull_job_new(m: &mut Manager, url: &str) -> JobIdx {
    m.jobs.0.push(Some(PullJob {
        state: PullJobState::Init,
        error: None,
        url: url.into(),
        description: None,
        on_finished: None,
        on_open_disk: None,
        on_progress: None,
        on_not_found: None,
        slot: None,
        request_header: Vec::new(),
        etag: None,
        old_etags: Vec::new(),
        etag_exists: false,
        content_length: u64::MAX,
        written_compressed: 0,
        written_uncompressed: 0,
        offset: u64::MAX,
        uncompressed_max: SIZE_MAX_DEFAULT,
        compressed_max: SIZE_MAX_DEFAULT,
        expected_content_length: u64::MAX,
        payload: Vec::new(),
        disk_fd: None,
        disk_stat: None,
        mtime: 0,
        content_type: None,
        compress: None,
        progress_percent: 0,
        start_usec: now(libc::CLOCK_MONOTONIC),
        last_status_usec: 0,
        calc_checksum: false,
        checksum_ctx: None,
        checksum: Vec::new(),
        expected_checksum: Vec::new(),
        sync: true,
        force_memory: false,
        zero_fill: false,
        authentication_challenge: None,
    }));
    JobIdx(m.jobs.0.len() - 1)
}

pub fn pull_job_unref(m: &mut Manager, j: Option<JobIdx>) {
    let Some(j) = j.filter(|j| m.jobs.0[j.0].is_some()) else {
        return;
    };
    let job = &mut m.jobs[j];
    job.close_disk_fd();
    // Curl reports the progress one last time, so the job has to be there still.
    let slot = job.slot.take();
    curl_slot_unref(m, slot);
    m.jobs.0[j.0] = None;
}

pub fn pull_job_finish(m: &mut Manager, j: JobIdx, r: Result) {
    let job = &mut m.jobs[j];
    if job.is_complete() {
        return;
    }

    match r {
        Ok(()) => {
            job.state = PullJobState::Done;
            job.progress_percent = 100;
            log_info!("Download of {} complete.", job.description());
        }
        Err(e) => {
            job.state = PullJobState::Failed;
            job.error = Some(e);
        }
    }

    if let Some(on_finished) = job.on_finished {
        on_finished(m, j);
    }
}

/// The same request again, with another URL if there is one.
pub fn pull_job_restart(m: &mut Manager, j: JobIdx, new_url: Option<String>) -> Result {
    let job = &mut m.jobs[j];

    job.state = PullJobState::Init;
    job.error = None;
    job.payload = Vec::new();
    job.written_compressed = 0;
    job.written_uncompressed = 0;
    job.content_length = u64::MAX;
    job.etag = None;
    job.etag_exists = false;
    job.mtime = 0;
    job.checksum = Vec::new();
    job.content_type = None;

    if let Some(url) = new_url {
        job.url = url;
        // Those were about the previous URL.
        job.expected_checksum = Vec::new();
        job.expected_content_length = u64::MAX;
    }

    let slot = job.slot.take();
    curl_slot_unref(m, slot);

    let job = &mut m.jobs[j];
    job.compress = None;
    job.checksum_ctx = None;

    pull_job_begin(m, j)
}

fn pull_job_open_disk(m: &mut Manager, j: JobIdx) -> Result {
    if let Some(on_open_disk) = m.jobs[j].on_open_disk {
        on_open_disk(m, j)?;
    }

    let job = &mut m.jobs[j];
    if let Some(fd) = &job.disk_fd {
        let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat disk file"))?;
        job.disk_stat = Some(st);

        if job.offset != u64::MAX {
            lseek64(fd, job.offset.cast_signed(), Whence::SeekSet)
                .map_err(|e| log_error_errno!(e, "Failed to seek on file descriptor"))?;
        }
    }

    if job.calc_checksum {
        dlopen_libcrypto(LOG_ERR)?;
        let ctx = DigestContext::new("SHA256")
            .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to initialize hash context."))?;
        job.checksum_ctx = Some(ctx);
    }
    Ok(())
}

fn pull_job_begin_running(m: &mut Manager, j: JobIdx) -> Result {
    pull_job_open_disk(m, j)?;

    // Now decompress what we have read so far.
    let job = &mut m.jobs[j];
    let stub = std::mem::take(&mut job.payload);
    job.state = PullJobState::Running;
    job.write_compressed(&stub)
}

/// What to do about a response of a HTTP server that is no success. Returns true if the job has been restarted.
fn not_ok(m: &mut Manager, j: JobIdx, mut status: libc::c_long) -> Result<bool> {
    if status == 404
        && let Some(on_not_found) = m.jobs[j].on_not_found
        && let Some(new_url) = on_not_found(m, j)?
    {
        pull_job_restart(m, j, Some(new_url))?;

        status = response_code(&m.jobs[j])?;
        if status == 0 {
            return Ok(true);
        }
    }

    // The most common error shall be recognizable.
    let e = if status == 404 {
        Errno::ENOMEDIUM
    } else {
        Errno::EIO
    };
    Err(log_full_synthetic!(
        sd_basic::log::LOG_NOTICE,
        e,
        "HTTP request to {} failed with code {status}.",
        m.jobs[j].url
    ))
}

fn response_code_failed(code: CURLcode) -> Errno {
    log_error_synthetic!(
        Errno::EIO,
        "Failed to retrieve response code: {}",
        curl_easy_strerror(code)
    )
}

fn response_code(job: &PullJob) -> Result<libc::c_long> {
    job.slot
        .as_ref()
        .and_then(|slot| slot.with_easy(CurlEasy::response_code))
        .unwrap_or(Ok(0))
        .map_err(response_code_failed)
}

/// Finishes the file of a transfer that is over. Returns false if the job has been restarted instead.
fn transfer_finished(
    m: &mut Manager,
    j: JobIdx,
    curl: &CurlEasy<Manager>,
    result: CURLcode,
) -> Result<bool> {
    let Some(scheme) = curl.scheme().ok().flatten() else {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to retrieve URL scheme."
        ));
    };

    if scheme.eq_ignore_ascii_case("FILE")
        && result == CURLE_FILE_COULDNT_READ_FILE
        && let Some(on_not_found) = m.jobs[j].on_not_found
        && let Some(new_url) = on_not_found(m, j)?
    {
        pull_job_restart(m, j, Some(new_url))?;
        return Ok(false);
    }

    if result != CURLE_OK {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Transfer failed: {}",
            curl_easy_strerror(result)
        ));
    }

    if scheme.eq_ignore_ascii_case("HTTP") || scheme.eq_ignore_ascii_case("HTTPS") {
        let status = curl.response_code().map_err(response_code_failed)?;
        match status {
            304 => {
                log_info!("Image already downloaded. Skipping download.");
                m.jobs[j].etag_exists = true;
                return Ok(true);
            }
            401 => {
                log_info!("Access to image requires authentication.");
                return Err(Errno::ENOKEY);
            }
            300.. => return not_ok(m, j, status).map(|restarted| !restarted),
            ..200 => {
                return Err(log_error_synthetic!(
                    Errno::EIO,
                    "HTTP request to {} finished with unexpected code {status}.",
                    m.jobs[j].url
                ));
            }
            200..300 => (),
        }
    }

    if m.jobs[j].state == PullJobState::Analyzing {
        // It was over before we knew the compression, so there is none.
        decompressor_force_off(&mut m.jobs[j].compress);
        pull_job_begin_running(m, j)?;
    }

    let job = &mut m.jobs[j];
    if job.state != PullJobState::Running {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Premature connection termination."
        ));
    }

    job.decompressor_push(&[])?;

    let cl = job.content_length_effective();
    if cl != u64::MAX && cl != job.written_compressed {
        return Err(log_error_synthetic!(Errno::EIO, "Download truncated."));
    }

    job.finish_checksum()?;

    if let Some(fd) = &job.disk_fd
        && job.zero_fill
    {
        import_zero_fill(
            fd.as_fd(),
            job.offset,
            job.uncompressed_max,
            job.written_uncompressed,
        )?;
    }

    job.finish_disk()?;

    log_info!(
        "Acquired {} for {}.",
        format_bytes(job.written_uncompressed),
        job.description()
    );
    Ok(true)
}

fn pull_job_curl_on_finished(
    m: &mut Manager,
    j: JobIdx,
    curl: &CurlEasy<Manager>,
    result: CURLcode,
) {
    if m.jobs[j].is_complete() {
        return;
    }
    match transfer_finished(m, j, curl, result) {
        Ok(true) => pull_job_finish(m, j, Ok(())),
        Ok(false) => (),
        Err(e) => pull_job_finish(m, j, Err(e)),
    }
}

fn pull_job_detect_compression(m: &mut Manager, j: JobIdx) -> Result {
    let job = &mut m.jobs[j];
    if !decompressor_detect(&mut job.compress, &job.payload)
        .map_err(|e| log_error_errno!(e, "Failed to initialize compressor"))?
    {
        return Ok(());
    }

    log_debug!(
        "Stream is compressed: {}",
        job.compress
            .as_ref()
            .map_or("", |c| c.compression().as_str())
    );

    pull_job_begin_running(m, j)
}

fn pull_job_write_callback(m: &mut Manager, j: JobIdx, contents: &[u8]) -> bool {
    let job = &mut m.jobs[j];
    let r = match job.state {
        PullJobState::Analyzing => {
            job.payload.extend_from_slice(contents);
            pull_job_detect_compression(m, j)
        }
        PullJobState::Running => job.write_compressed(contents),
        PullJobState::Init | PullJobState::Done | PullJobState::Failed => Err(Errno::ESTALE),
    };
    if let Err(e) = r {
        pull_job_finish(m, j, Err(e));
        return false;
    }
    true
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

fn process_header(m: &mut Manager, j: JobIdx, contents: &[u8]) -> Result {
    let job = &mut m.jobs[j];
    if job.is_complete() {
        return Err(Errno::ESTALE);
    }

    let status = response_code(job)?;

    if status == 401 {
        if let Some(challenge) = curl_header_strdup(contents, "WWW-Authenticate:") {
            job.authentication_challenge = Some(text(&challenge));
        }
        return Ok(());
    }

    let ok = (200..=299).contains(&status);
    if (ok || status == 304)
        && let Some(etag) = curl_header_strdup(contents, "ETag:")
    {
        let known = job.old_etags.iter().any(|e| e.as_bytes() == etag);
        if known {
            log_info!(
                "Image already downloaded. Skipping download. ({})",
                text(&etag)
            );
            job.etag_exists = true;
        }
        job.etag = Some(etag);
        if known {
            pull_job_finish(m, j, Ok(()));
        }
        return Ok(());
    }

    // The rest is probably about redirects and the like.
    if !ok {
        return Ok(());
    }

    if let Some(length) = curl_header_strdup(contents, "Content-Length:") {
        if let Ok(l) = safe_atou64(&text(&length)) {
            job.content_length = l;
        }
        if job.content_length != u64::MAX {
            if job.content_length > job.compressed_max {
                return Err(log_error_synthetic!(Errno::EFBIG, "Content too large."));
            }
            if job.expected_content_length != u64::MAX
                && job.expected_content_length != job.content_length
            {
                return Err(log_error_synthetic!(
                    Errno::EPROTO,
                    "Content does not have expected size."
                ));
            }
            log_info!(
                "Downloading {} for {}.",
                format_bytes(job.content_length),
                job.description()
            );
        }
        return Ok(());
    }

    if let Some(last_modified) = curl_header_strdup(contents, "Last-Modified:") {
        if let Ok(t) = curl_parse_http_time(&text(&last_modified)) {
            job.mtime = t;
        }
        return Ok(());
    }

    if let Some(ct) = curl_header_strdup(contents, "Content-Type:") {
        job.content_type = Some(text(&ct));
    }
    Ok(())
}

fn pull_job_header_callback(m: &mut Manager, j: JobIdx, contents: &[u8]) -> bool {
    if let Err(e) = process_header(m, j, contents) {
        pull_job_finish(m, j, Err(e));
        return false;
    }
    true
}

#[expect(
    clippy::cast_precision_loss,
    reason = "an estimate, calculated as in C"
)]
fn pull_job_progress_callback(m: &mut Manager, j: JobIdx, dltotal: i64, dlnow: i64) {
    // A manifest that was replaced by another one is freed before curl is through with it.
    if dltotal <= 0 || m.jobs.0[j.0].is_none() {
        return;
    }

    let job = &mut m.jobs[j];
    let percent = (100 * dlnow / dltotal) as u32;
    let n = now(libc::CLOCK_MONOTONIC);

    if n > job.last_status_usec + USEC_PER_SEC && percent != job.progress_percent && dlnow < dltotal
    {
        let done = n - job.start_usec;
        if done > USEC_PER_SEC && dlnow > 0 {
            let left = ((done as f64 * dltotal as f64 / dlnow as f64) as Usec).wrapping_sub(done);
            log_info!(
                "Got {percent}% of {}. {} left at {}/s.",
                job.description(),
                format_timespan(left, USEC_PER_SEC),
                format_bytes((dlnow as f64 / (done as f64 / USEC_PER_SEC as f64)) as u64)
            );
        } else {
            log_info!("Got {percent}% of {}.", job.description());
        }

        job.progress_percent = percent;
        job.last_status_usec = n;

        if let Some(on_progress) = job.on_progress {
            on_progress(m, j);
        }
    }
}

pub fn pull_job_begin(m: &mut Manager, j: JobIdx) -> Result {
    let job = &mut m.jobs[j];
    if job.state != PullJobState::Init {
        return Err(Errno::EBUSY);
    }

    let mut easy = curl_glue_make(&job.url)?;

    if !job.old_etags.is_empty() {
        let hdr = format!("If-None-Match: {}", job.old_etags.join(", "));
        job.add_request_header(hdr);
    }

    if !job.request_header.is_empty() {
        easy.set_request_header(&job.request_header)?;
    }

    let eio = |_e: CURLcode| Errno::EIO;
    easy.set_write_handler(Rc::new(move |m, data| pull_job_write_callback(m, j, data)))
        .map_err(eio)?;
    easy.set_header_handler(Rc::new(move |m, data| pull_job_header_callback(m, j, data)))
        .map_err(eio)?;
    easy.set_progress_handler(Rc::new(move |m, dltotal, dlnow, _, _| {
        pull_job_progress_callback(m, j, dltotal, dlnow);
    }))
    .map_err(eio)?;
    easy.setopt_long(CURLOPT_NOPROGRESS, 0).map_err(eio)?;

    let glue = m.glue.clone().ok_or(Errno::EINVAL)?;
    let slot = curl_glue_perform_async(
        m,
        &glue,
        easy,
        Rc::new(move |m, curl, result| {
            pull_job_curl_on_finished(m, j, curl, result);
            Ok(())
        }),
    )?;

    let job = &mut m.jobs[j];
    job.slot = Some(slot);
    job.state = PullJobState::Analyzing;
    Ok(())
}
