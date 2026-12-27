//! `src/import/pull-common.c`: checksums, signatures and file names of downloads.

use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::dir::{Dir, Type};
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, access, execvp, pipe2, unlink};
use sd_basic::copy::{CopyFlags, copy_file};
use sd_basic::env_util::secure_getenv;
use sd_basic::escape::{UnescapeFlags, cunescape, xescape};
use sd_basic::hexdecoct::hexmem;
use sd_basic::io_util::loop_write;
use sd_basic::path_util::{filename_is_valid, path_is_absolute, path_is_normalized};
use sd_basic::pidref::KillOnDrop;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork_full, pidref_wait_for_terminate_and_check,
};
use sd_basic::rm_rf::RemoveOnDrop;
use sd_basic::siphash24::siphash24;
use sd_basic::tmpfile_util::{mkdtemp_malloc, mkostemp_safe};
use sd_basic::web_util::http_etag_is_valid;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_warning_errno};
use sd_shared::import_util::{
    ImportVerify, import_url_change_last_component, import_url_last_component,
};
use sd_shared::log_error_synthetic;
use systemd_import::import_common::ImportFlags;

use crate::Manager;
use crate::pull_job::{
    JobIdx, PullJob, PullJobFinished, PullJobOpenDisk, PullJobState, pull_job_new,
};

const FILENAME_ESCAPE: &str = "/.#\"'";
/// `_POSIX_PATH_MAX - 16`
const HASH_URL_THRESHOLD_LENGTH: usize = 256 - 16;

const USER_KEYRING_PATH: &str = "/etc/systemd/import-pubring.pgp";
const USER_KEYRING_PATH_LEGACY: &str = "/etc/systemd/import-pubring.gpg";
const VENDOR_KEYRING_PATH: &str = "/usr/lib/systemd/import-pubring.pgp";

/// `then` if the flag is set, no flags otherwise.
pub fn if_flag<T: bitflags::Flags>(flags: ImportFlags, flag: ImportFlags, then: T) -> T {
    if flags.contains(flag) {
        then
    } else {
        T::empty()
    }
}

/// `unlink_and_free()`: removes the file when dropped.
#[derive(Default)]
pub struct UnlinkOnDrop(pub Option<String>);

impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = unlink(p.as_str());
        }
    }
}

/// The largest checksum, signature or auxiliary file that we take.
const AUXILIARY_SIZE_MAX: u64 = 1024 * 1024;

/// The entity tags in the names of what was downloaded from this URL before.
pub fn pull_find_old_etags(
    url: &str,
    image_root: &str,
    dt: Type,
    prefix: Option<&str>,
    suffix: Option<&str>,
) -> Result<Vec<String>> {
    let escaped_url = xescape(url, FILENAME_ESCAPE);

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = match Dir::open(image_root, flags, Mode::empty()) {
        Err(Errno::ENOENT) => return Ok(Vec::new()),
        d => d?,
    };

    let mut ans = Vec::new();
    for de in d.iter() {
        let de = de?;
        if de.file_type().is_some_and(|t| t != dt) {
            continue;
        }
        // Everything we have named is ASCII.
        let Ok(name) = de.file_name().to_str() else {
            continue;
        };
        let start = name
            .strip_prefix(prefix.unwrap_or_default())
            .and_then(|a| a.strip_prefix(&escaped_url))
            .and_then(|a| a.strip_prefix('.'))
            .map(|a| name.len() - a.len());
        let end = name.strip_suffix(suffix.unwrap_or_default()).map(str::len);
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        if start >= end {
            continue;
        }

        let u = cunescape(&name[start..end], UnescapeFlags::empty())?;
        if http_etag_is_valid(&u) {
            ans.push(u);
        }
    }
    Ok(ans)
}

fn hash_url(url: &str) -> String {
    const K: [u8; 16] = [
        0xdf, 0x89, 0x16, 0x87, 0x01, 0xcc, 0x42, 0x30, 0x98, 0xab, 0x4a, 0x19, 0xa6, 0xa5, 0x63,
        0x4f,
    ];
    format!("{:x}", siphash24(url, &K))
}

fn keyring_add_if_exists(keyrings: &mut Vec<String>, path: &str) {
    match access(path, AccessFlags::F_OK) {
        Ok(()) => keyrings.push(path.into()),
        Err(Errno::ENOENT) => (),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to check if keyring '{path}' exists, ignoring"
        )),
    }
}

pub fn pull_make_path(
    url: &str,
    etag: Option<&[u8]>,
    image_root: &str,
    prefix: Option<&str>,
    suffix: Option<&str>,
) -> String {
    let etag = etag.map_or_else(String::new, |etag| {
        format!(".{}", xescape(etag, FILENAME_ESCAPE))
    });
    let path = |url: &str| {
        format!(
            "{image_root}/{}{url}{etag}{}",
            prefix.unwrap_or_default(),
            suffix.unwrap_or_default()
        )
    };

    let p = path(&xescape(url, FILENAME_ESCAPE));
    // The name must not be too long, not even with the 16 characters that tempfn_random() adds.
    if p.len() >= HASH_URL_THRESHOLD_LENGTH {
        return path(&hash_url(url));
    }
    p
}

/// A job for the file next to `url` that has `suffix` instead of the suffixes of images.
pub fn pull_make_auxiliary_job(
    m: &mut Manager,
    url: &str,
    strip_suffixes: fn(&str) -> Result<String>,
    suffix: &str,
    verify: Option<ImportVerify>,
    on_open_disk: PullJobOpenDisk,
    on_finished: PullJobFinished,
) -> Result<JobIdx> {
    let last_component = import_url_last_component(url)?;
    let ll = strip_suffixes(&last_component)?;
    let auxiliary_url = import_url_change_last_component(url, Some(&format!("{ll}{suffix}")))?;

    let j = pull_job_new(m, &auxiliary_url);
    let job = &mut m.jobs[j];
    job.on_open_disk = Some(on_open_disk);
    job.on_finished = Some(on_finished);
    job.compressed_max = AUXILIARY_SIZE_MAX;
    job.uncompressed_max = AUXILIARY_SIZE_MAX;
    job.calc_checksum = matches!(
        verify,
        Some(ImportVerify::Checksum | ImportVerify::Signature)
    );
    Ok(j)
}

fn is_checksum_file(name: Option<&str>) -> bool {
    name.is_some_and(|name| name == "SHA256SUMS" || name.ends_with(".sha256"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationStyle {
    /// SUSE-style `.sha256` files with a detached signature.
    PerFile,
    /// Ubuntu-style `SHA256SUMS` files with a detached signature.
    PerDirectory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureStyle {
    GpgPerFile,
    AscPerFile,
    GpgPerDirectory,
    AscPerDirectory,
}

fn signature_style_from_filename(name: Option<&str>) -> Option<SignatureStyle> {
    match name? {
        "SHA256SUMS.gpg" => Some(SignatureStyle::GpgPerDirectory),
        "SHA256SUMS.asc" => Some(SignatureStyle::AscPerDirectory),
        name if name.ends_with(".sha256.gpg") => Some(SignatureStyle::GpgPerFile),
        name if name.ends_with(".sha256.asc") => Some(SignatureStyle::AscPerFile),
        _ => None,
    }
}

/// The jobs for the checksum file and its signature, as far as they are needed. `verify` is None if the checksum is
/// known already.
pub fn pull_make_verification_jobs(
    m: &mut Manager,
    verify: Option<ImportVerify>,
    url: &str,
    on_finished: PullJobFinished,
) -> Result<(Option<JobIdx>, Option<JobIdx>)> {
    let Some(verify) = verify.filter(|v| *v != ImportVerify::No) else {
        return Ok((None, None));
    };

    // An URL without last component is fine, it just is no checksum or signature file.
    let name = match import_url_last_component(url) {
        Err(Errno::EADDRNOTAVAIL) => None,
        r => Some(r?),
    };
    let name = name.as_deref();
    let is_signature = signature_style_from_filename(name).is_some();

    let mut make = |suffixed: &str, on_not_found| {
        let url = import_url_change_last_component(url, Some(suffixed))?;
        let j = pull_job_new(m, &url);
        let job = &mut m.jobs[j];
        job.on_finished = Some(on_finished);
        job.uncompressed_max = AUXILIARY_SIZE_MAX;
        job.compressed_max = AUXILIARY_SIZE_MAX;
        job.on_not_found = Some(on_not_found);
        Ok::<_, Errno>(j)
    };

    // Both start with SUSE's style and fall back to Ubuntu's, if there is a file name.
    let checksum_job = if !is_checksum_file(name) && !is_signature {
        let suffixed = name.map_or_else(|| "SHA256SUMS".into(), |name| format!("{name}.sha256"));
        Some(make(&suffixed, pull_job_restart_with_sha256sum)?)
    } else {
        None
    };
    let signature_job = if verify == ImportVerify::Signature && !is_signature {
        let suffixed = name.map_or_else(
            || "SHA256SUMS.gpg".into(),
            |name| format!("{name}.sha256.asc"),
        );
        Some(make(&suffixed, pull_job_restart_with_signature)?)
    } else {
        None
    };
    Ok((checksum_job, signature_job))
}

/// Looks for `line` in the checksum file. Only what is at the beginning of a line counts, but as in C only the first
/// place where it is.
fn find_line<'a>(payload: &'a [u8], line: &[u8]) -> Option<&'a [u8]> {
    payload
        .windows(line.len())
        .position(|w| w == line)
        .map(|i| &payload[..i])
}

#[expect(clippy::panic_in_result_fn, reason = "assertions that C has, too")]
fn verify_one(checksum_job: &PullJob, job: Option<&PullJob>) -> Result {
    let Some(job) = job else { return Ok(()) };
    assert!(job.is_complete(), "all jobs are over");

    // Only what was downloaded just now.
    if job.state != PullJobState::Done || job.error.is_some() || job.etag_exists {
        return Ok(());
    }

    assert!(job.calc_checksum, "the job was asked for a checksum");
    assert!(!job.checksum.is_empty(), "the job has a checksum");

    let name = import_url_last_component(&job.url)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from URL '{}'", job.url))?;
    if !filename_is_valid(&name) {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Cannot verify checksum, could not determine server-side file name."
        ));
    }
    if is_checksum_file(Some(&name)) || signature_style_from_filename(Some(&name)).is_some() {
        return Err(log_error_synthetic!(
            Errno::ELOOP,
            "Cannot verify checksum/signature files via themselves."
        ));
    }

    let cs = hexmem(&job.checksum);
    // For binary mode, for text mode, and a non-standard one used by linuxcontainers.org.
    let before = [" *", "  ", " "].iter().find_map(|separator| {
        let line = format!("{cs}{separator}{name}\n");
        find_line(&checksum_job.payload, line.as_bytes())
    });
    if !before.is_some_and(|b| b.is_empty() || b.ends_with(b"\n")) {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "DOWNLOAD INVALID: Checksum of {name} file did not check out, file has been tampered with."
        ));
    }

    log_info!("SHA256 checksum of {} is valid.", job.url);
    Ok(())
}

/// The keyrings with the keys that we trust, `$SYSTEMD_OPENPGP_KEYRING` instead if it is set.
fn find_keyrings(keyring_override: Option<String>) -> Result<Vec<String>> {
    let mut keyrings = Vec::new();
    if let Some(k) = keyring_override {
        keyrings.push(k);
    } else {
        keyring_add_if_exists(&mut keyrings, USER_KEYRING_PATH);
        if keyrings.is_empty() {
            keyring_add_if_exists(&mut keyrings, USER_KEYRING_PATH_LEGACY);
        }
        keyring_add_if_exists(&mut keyrings, VENDOR_KEYRING_PATH);
    }
    if keyrings.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "No OpenPGP keyrings found, checked '{USER_KEYRING_PATH}', '{USER_KEYRING_PATH_LEGACY}', and '{VENDOR_KEYRING_PATH}'."
        ));
    }
    Ok(keyrings)
}

fn exec_gpg(cmd: &[CString]) -> ! {
    let _ = execvp(c"gpg2", cmd);
    let Err(e) = execvp(c"gpg", cmd);
    log_error_errno!(e, "Failed to execute gpg");
    // SAFETY: does not return, and takes no pointers.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

fn run_gpg(
    gpg_pipe: (OwnedFd, OwnedFd),
    sig_file_path: &str,
    keyring_override: Option<String>,
    payload: &[u8],
) -> Result {
    let gpg_home = mkdtemp_malloc(Some("/tmp/gpghomeXXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary home for gpg"))?;
    let _remove = RemoveOnDrop(Some(gpg_home.clone()));

    let keyring_sources = find_keyrings(keyring_override)?;

    let mut cmd: Vec<String> = [
        "gpg",
        "--no-options",
        "--no-default-keyring",
        "--no-auto-key-locate",
        "--no-auto-check-trustdb",
        "--batch",
        "--trust-model=always",
        "--auto-key-import",
        "--import-options=merge-only,import-clean",
    ]
    .map(Into::into)
    .into();
    cmd.push(format!("--homedir={gpg_home}"));

    // With --auto-key-import gpg writes keys that come with the signature to the keyring, so it only gets a copy.
    for (i, source) in keyring_sources.iter().enumerate() {
        let copy = format!("{gpg_home}/keyring-{i}.gpg");
        copy_file(source, &copy, OFlag::empty(), 0o600, CopyFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to copy keyring '{source}'"))?;
        cmd.push(format!("--keyring={copy}"));
    }
    cmd.extend(["--verify", sig_file_path, "-"].map(Into::into));
    let cmd = cmd
        .into_iter()
        .map(|c| CString::new(c).map_err(|_e| Errno::EINVAL))
        .collect::<Result<Vec<_>>>()
        .map_err(|e| log_error_errno!(e, "Failed to build gpg command line"))?;

    let (read, write) = gpg_pipe;
    let r = pidref_safe_fork_full(
        "(gpg)",
        Some([read.as_raw_fd(), -1, libc::STDERR_FILENO]),
        &mut [],
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::REARRANGE_STDIO
            | ForkFlags::LOG
            | ForkFlags::RLIMIT_NOFILE_SAFE,
    )?;
    let ForkResult::Parent(pidref) = r else {
        exec_gpg(&cmd);
    };
    let mut child = KillOnDrop {
        pidref,
        signal: libc::SIGKILL,
    };
    drop(read);

    if !payload.is_empty() {
        loop_write(write.as_fd(), payload)
            .map_err(|e| log_error_errno!(e, "Failed to write to pipe"))?;
    }
    drop(write);

    let status =
        pidref_wait_for_terminate_and_check(Some("gpg"), &child.pidref, WaitFlags::LOG_ABNORMAL)?;
    child.pidref.take();
    if status != libc::EXIT_SUCCESS {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "DOWNLOAD INVALID: Signature verification failed."
        ));
    }
    log_info!("Signature verification succeeded.");
    Ok(())
}

fn verify_gpg(payload: &[u8], signature: &[u8]) -> Result {
    let keyring_override = secure_getenv("SYSTEMD_OPENPGP_KEYRING").filter(|k| !k.is_empty());
    if let Some(k) = &keyring_override
        && !(path_is_absolute(k) && path_is_normalized(k))
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "$SYSTEMD_OPENPGP_KEYRING must be an absolute, normalized path, got '{k}'."
        ));
    }

    let gpg_pipe = pipe2(OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create pipe for gpg"))?;

    let (sig_file, sig_file_path) = mkostemp_safe("/tmp/sigXXXXXX")
        .map_err(|e| log_error_errno!(e, "Failed to create temporary file"))?;
    let r = loop_write(sig_file.as_fd(), signature)
        .map_err(|e| log_error_errno!(e, "Failed to write to temporary file"));
    drop(sig_file);
    let r = r.and_then(|()| run_gpg(gpg_pipe, &sig_file_path, keyring_override, payload));
    let _ = unlink(sig_file_path.as_str());
    r
}

/// The jobs whose files are covered by the checksum file.
#[derive(Clone, Copy, Default)]
pub struct VerifiedJobs {
    pub settings_job: Option<JobIdx>,
    pub roothash_job: Option<JobIdx>,
    pub roothash_signature_job: Option<JobIdx>,
    pub verity_job: Option<JobIdx>,
}

#[expect(clippy::panic_in_result_fn, reason = "assertions that C has, too")]
pub fn pull_verify(
    m: &Manager,
    verify: Option<ImportVerify>,
    main_job: JobIdx,
    checksum_job: Option<JobIdx>,
    signature_job: Option<JobIdx>,
    other_jobs: VerifiedJobs,
) -> Result {
    let main_job = &m.jobs[main_job];
    let get = |j: Option<JobIdx>| j.map(|j| &m.jobs[j]);
    assert!(
        main_job.state == PullJobState::Done,
        "the main job was successful"
    );

    let Some(verify) = verify.filter(|v| *v != ImportVerify::No) else {
        return Ok(());
    };

    let name = import_url_last_component(&main_job.url).map_err(|e| {
        log_error_errno!(e, "Failed to extract filename from URL '{}'", main_job.url)
    })?;
    if signature_style_from_filename(Some(&name)).is_some() {
        return Err(log_error_synthetic!(
            Errno::ELOOP,
            "Main download is a signature file, can't verify it."
        ));
    }

    let verify_job = if is_checksum_file(Some(&name)) {
        log_debug!(
            "Main download is a checksum file, can't validate its checksum with itself, skipping."
        );
        main_job
    } else {
        assert!(main_job.calc_checksum, "the job was asked for a checksum");
        assert!(!main_job.checksum.is_empty(), "the job has a checksum");
        let checksum_job = get(checksum_job)
            .filter(|j| j.state == PullJobState::Done)
            .ok_or(Errno::EINVAL)?;

        if checksum_job.payload.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Checksum is empty, cannot verify."
            ));
        }

        verify_one(checksum_job, Some(main_job))?;
        verify_one(checksum_job, get(other_jobs.settings_job))?;
        verify_one(checksum_job, get(other_jobs.roothash_job))?;
        verify_one(checksum_job, get(other_jobs.roothash_signature_job))?;
        verify_one(checksum_job, get(other_jobs.verity_job))?;
        checksum_job
    };

    if verify != ImportVerify::Signature {
        return Ok(());
    }

    let signature_job = get(signature_job)
        .filter(|j| j.state == PullJobState::Done)
        .ok_or(Errno::EINVAL)?;
    if signature_job.payload.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Signature is empty, cannot verify."
        ));
    }

    verify_gpg(&verify_job.payload, &signature_job.payload)
}

pub fn verification_style_from_url(url: &str) -> Result<VerificationStyle> {
    match import_url_last_component(url)?.as_str() {
        "SHA256SUMS" => Ok(VerificationStyle::PerDirectory),
        last if last.ends_with(".sha256") => Ok(VerificationStyle::PerFile),
        _ => Err(Errno::EINVAL),
    }
}

/// For checksum files: tries `SHA256SUMS` next.
pub fn pull_job_restart_with_sha256sum(m: &mut Manager, j: JobIdx) -> Result<Option<String>> {
    let url = &m.jobs[j].url;
    let style = verification_style_from_url(url).map_err(|e| {
        log_error_errno!(e, "Failed to determine verification style of URL '{url}'")
    })?;
    if style == VerificationStyle::PerDirectory {
        return Ok(None);
    }

    log_debug!("Got 404 for '{url}', now trying to get SHA256SUMS instead.");
    import_url_change_last_component(url, Some("SHA256SUMS"))
        .map(Some)
        .map_err(|e| log_error_errno!(e, "Failed to replace SHA256SUMS suffix"))
}

pub fn signature_style_from_url(url: &str) -> Result<(SignatureStyle, String)> {
    let last = import_url_last_component(url)?;
    let style = signature_style_from_filename(Some(&last)).ok_or(Errno::EINVAL)?;
    Ok((style, last))
}

/// For signatures: after the first file `*.sha256.gpg`, `SHA256SUMS.gpg` and `SHA256SUMS.asc` are tried in this order.
pub fn pull_job_restart_with_signature(m: &mut Manager, j: JobIdx) -> Result<Option<String>> {
    let url = &m.jobs[j].url;
    let (style, last) = signature_style_from_url(url)
        .map_err(|e| log_error_errno!(e, "Failed to determine signature style of URL '{url}'"))?;

    let (what, next, suffix) = match style {
        SignatureStyle::AscPerDirectory => return Ok(None),
        SignatureStyle::AscPerFile => {
            let last = last.strip_suffix(".asc").unwrap_or(&last);
            (".sha256.gpg", format!("{last}.gpg"), ".sha256.asc")
        }
        SignatureStyle::GpgPerFile => ("SHA256SUMS.gpg", "SHA256SUMS.gpg".into(), "SHA256SUMS"),
        SignatureStyle::GpgPerDirectory => {
            ("SHA256SUMS.asc", "SHA256SUMS.asc".into(), "SHA256SUMS.gpg")
        }
    };
    log_debug!("Got 404 for '{url}', now trying to get {what} instead.");
    import_url_change_last_component(url, Some(&next))
        .map(Some)
        .map_err(|e| log_error_errno!(e, "Failed to replace {suffix} suffix"))
}

/// Whether to calculate a checksum, which is for everything but checksum and signature files.
pub fn pull_url_needs_checksum(url: &str) -> Result<bool> {
    match import_url_last_component(url) {
        Err(Errno::EADDRNOTAVAIL) => Ok(false),
        name => {
            let name = Some(name?);
            let name = name.as_deref();
            Ok(!is_checksum_file(name) && signature_style_from_filename(name).is_none())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles() {
        use SignatureStyle as Sig;
        for (name, style) in [
            ("SHA256SUMS.gpg", Some(Sig::GpgPerDirectory)),
            ("SHA256SUMS.asc", Some(Sig::AscPerDirectory)),
            ("x.sha256.gpg", Some(Sig::GpgPerFile)),
            ("x.sha256.asc", Some(Sig::AscPerFile)),
            ("x.gpg", None),
            ("SHA256SUMS", None),
        ] {
            assert_eq!(signature_style_from_filename(Some(name)), style, "{name}");
        }
        assert_eq!(pull_url_needs_checksum("http://a/x.raw"), Ok(true));
        assert_eq!(pull_url_needs_checksum("http://a/SHA256SUMS"), Ok(false));
        assert_eq!(pull_url_needs_checksum("http://a/x.sha256.asc"), Ok(false));
        assert_eq!(pull_url_needs_checksum("http://a/"), Ok(false));
        assert_eq!(pull_url_needs_checksum("waldo"), Err(Errno::EINVAL));
    }

    #[test]
    fn paths() {
        assert_eq!(
            pull_make_path(
                "http://a.b/c",
                Some(b"\"x\""),
                "/r",
                Some(".raw-"),
                Some(".raw")
            ),
            "/r/.raw-http:\\x2f\\x2fa\\x2eb\\x2fc.\\x22x\\x22.raw"
        );
        assert_eq!(
            pull_make_path("http://a", None, "/r", None, None),
            "/r/http:\\x2f\\x2fa"
        );
        let long = format!("http://a/{}", "x".repeat(300));
        let p = pull_make_path(&long, None, "/r", Some(".tar-"), None);
        assert_eq!(p, format!("/r/.tar-{}", hash_url(&long)));
    }

    #[test]
    fn old_etags() {
        let dir = mkdtemp_malloc(None).unwrap();
        let _remove = RemoveOnDrop(Some(dir.clone()));
        let find = |dt, prefix, suffix| pull_find_old_etags("http://a/b", &dir, dt, prefix, suffix);
        assert_eq!(find(Type::File, Some(".raw-"), Some(".raw")), Ok(vec![]));
        for etag in ["\"one\"", "two"] {
            let p = pull_make_path(
                "http://a/b",
                Some(etag.as_bytes()),
                &dir,
                Some(".raw-"),
                Some(".raw"),
            );
            std::fs::write(p, "").unwrap();
        }
        let p = pull_make_path(
            "http://a/c",
            Some(b"\"3\""),
            &dir,
            Some(".raw-"),
            Some(".raw"),
        );
        std::fs::write(p, "").unwrap();
        // "two" is not a valid entity tag.
        assert_eq!(
            find(Type::File, Some(".raw-"), Some(".raw")),
            Ok(vec!["\"one\"".into()])
        );
        assert_eq!(
            find(Type::Directory, Some(".raw-"), Some(".raw")),
            Ok(vec![])
        );
        assert_eq!(
            pull_find_old_etags(
                "http://a/b",
                "/there/is/no/such/dir",
                Type::File,
                None,
                None
            ),
            Ok(vec![])
        );
    }

    #[test]
    fn lines() {
        let payload = b"aa  x\naabb  y\nbb  y\n";
        assert_eq!(find_line(payload, b"aa  x\n"), Some(&b""[..]));
        // The first place is in the middle of a line, C stops there as well.
        assert_eq!(find_line(payload, b"bb  y\n"), Some(&b"aa  x\naa"[..]));
        assert_eq!(find_line(payload, b"cc  y\n"), None);
    }
}
