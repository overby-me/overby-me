//! `src/core/import-creds.c`: credentials from the VMM, the boot loader and the initrd.
//!
//! Boot loader credentials come from the EFI system partition, which can be edited offline. They go
//! to /run/credentials/@encrypted and still have to be authenticated before use. All others go to
//! /run/credentials/@system: those from fw_cfg, SMBIOS strings, the kernel command line (which
//! everybody can read) and an earlier initrd. The environment variables that are set for the two
//! directories are how later code finds them.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::mount::MsFlags;
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use sd_basic::confidential_virt::{ConfidentialVirtualization, detect_confidential_virtualization};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::creds_util::{
    CREDENTIAL_SIZE_MAX, CREDENTIALS_TOTAL_SIZE_MAX, ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY,
    SYSTEM_CREDENTIALS_DIRECTORY, credential_name_valid, get_credentials_dir,
    get_encrypted_credentials_dir, read_credential_with_decryption_string,
};
use sd_basic::efi_loader::efi_measured_smbios;
use sd_basic::env_util::set_unset_env;
use sd_basic::escape::cescape;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::read_virtual_file_at;
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::symlink_idempotent;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::initrd_util::in_initrd;
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_WARNING};
use sd_basic::mkdir::{MkdirFlags, mkdir_safe_label};
use sd_basic::mount_util::{
    credentials_fs_mount_flags, make_mount_point, mount_credentials_fs, mount_nofollow_verbose,
};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::parse_util::safe_atou64;
use sd_basic::path_util::{path_equal, path_is_absolute, path_is_valid};
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_get_bool, proc_cmdline_key_streq, proc_cmdline_parse,
};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all, readdir_all_at};
use sd_basic::smbios11::read_smbios11_field;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::virt::in_container;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_full, log_info, log_notice, log_warning, log_warning_errno, log_warning_errno_field,
};

const INITRD_CREDENTIALS_DIRECTORY: &str = "/run/credentials/@initrd";
const QEMU_FWCFG_PATH: &str = "/sys/firmware/qemu_fw_cfg/by_name/opt/io.systemd.credentials";
const LINE_MAX: usize = 2048;

/// All sources of a directory share one, so that the limit is about their sum.
#[derive(Default)]
struct ImportCredentialsContext {
    target_dir_fd: Option<OwnedFd>,
    size_sum: u64,
    n_credentials: u32,
}

/// The first of several errors.
fn gather(ret: &mut Result, r: Result) {
    if ret.is_ok() {
        *ret = r;
    }
}

fn open_dir(path: &str, flags: OFlag) -> Result<OwnedFd> {
    open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | flags,
        Mode::empty(),
    )
}

fn open_file_at(dir_fd: BorrowedFd<'_>, name: &str) -> Result<OwnedFd> {
    openat(
        dir_fd,
        name,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

impl ImportCredentialsContext {
    /// Mounts something that is never swapped out at the directory if `with_mount`.
    fn acquire_credential_directory(
        &mut self,
        path: &str,
        with_mount: bool,
    ) -> Result<BorrowedFd<'_>> {
        if self.target_dir_fd.is_none() {
            let is_mount_point = match path_is_mount_point(path) {
                Ok(b) => b,
                Err(Errno::ENOENT) => {
                    mkdir_safe_label(path, 0o700, 0, 0, MkdirFlags::WARN_MODE)
                        .map_err(|e| log_error_errno!(e, "Failed to create {path} mount point"))?;
                    false
                }
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to determine if {path} is a mount point"
                    ));
                }
            };
            if is_mount_point {
                let flags =
                    MsFlags::MS_BIND | MsFlags::MS_REMOUNT | credentials_fs_mount_flags(false);
                let _ = mount_nofollow_verbose(LOG_WARNING, None, path, None, flags, None);
            } else if with_mount {
                let _ = mount_credentials_fs(path);
            }

            let fd = open_dir(path, OFlag::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open {path}"))?;
            self.target_dir_fd = Some(fd);
        }
        self.target_dir_fd
            .as_ref()
            .map(AsFd::as_fd)
            .ok_or(Errno::EBADF)
    }

    fn credential_size_ok(&self, name: &str, size: u64) -> bool {
        let (max, total_max) = (
            CREDENTIAL_SIZE_MAX as u64,
            CREDENTIALS_TOTAL_SIZE_MAX as u64,
        );
        if size > max {
            log_warning!(
                "Credential '{name}' is larger than allowed limit ({} > {}), skipping.",
                format_bytes(size),
                format_bytes(max)
            );
            return false;
        }
        if size > total_max - self.size_sum {
            log_warning!(
                "Accumulated credential size would be above allowed limit ({}+{} > {}), skipping '{name}'.",
                format_bytes(self.size_sum),
                format_bytes(size),
                format_bytes(total_max)
            );
            return false;
        }
        true
    }

    /// Creates a credential of `size` bytes with `write`. The first one of a name wins, returns
    /// whether this is it. Failures are logged as "Failed to `what`".
    fn add(
        &mut self,
        dir: &str,
        with_mount: bool,
        name: &str,
        size: u64,
        what: &str,
        write: impl FnOnce(BorrowedFd<'_>) -> Result,
    ) -> Result<bool> {
        let dir_fd = self.acquire_credential_directory(dir, with_mount)?;
        let flags =
            OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW;
        let fd = match openat(dir_fd, name, flags, Mode::from_bits_truncate(0o400)) {
            Ok(fd) => fd,
            Err(Errno::EEXIST) => {
                log_debug_errno_field!(Errno::EEXIST, "Credential '{name}' set twice, ignoring.");
                return Ok(false);
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to create {dir}/{name}")),
        };
        if let Err(e) = write(fd.as_fd()) {
            let _ = unlinkat(dir_fd, name, UnlinkatFlags::NoRemoveDir);
            return Err(log_error_errno!(e, "Failed to {what}"));
        }

        self.size_sum += size;
        self.n_credentials += 1;
        Ok(true)
    }

    fn add_data(&mut self, name: &str, data: &[u8]) -> Result<bool> {
        if !self.credential_size_ok(name, data.len() as u64) {
            return Ok(false);
        }
        let size = data.len() as u64;
        self.add(
            SYSTEM_CREDENTIALS_DIRECTORY,
            true,
            name,
            size,
            "write credential",
            |fd| loop_write(fd, data),
        )
    }

    /// Copies a file of the directory, if it is a regular one.
    fn add_file(
        &mut self,
        source_dir_fd: BorrowedFd<'_>,
        file: &str,
        name: &str,
        dir: &str,
        with_mount: bool,
    ) -> Result<bool> {
        let cfd = match open_file_at(source_dir_fd, file) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(e, "Failed to open {file}, ignoring");
                return Ok(false);
            }
        };
        let st = match fstat(&cfd) {
            Ok(st) => st,
            Err(e) => {
                log_warning_errno!(e, "Failed to stat {file}, ignoring");
                return Ok(false);
            }
        };
        if let Err(e) = stat_verify_regular(&st) {
            log_warning_errno!(e, "Credential file {file} is not a regular file, ignoring");
            return Ok(false);
        }
        let size = st.st_size as u64;
        if !self.credential_size_ok(name, size) {
            return Ok(false);
        }
        self.add(
            dir,
            with_mount,
            name,
            size,
            &format!("create credential '{name}'"),
            |fd| copy_bytes(cfd.as_fd(), fd, size, CopyFlags::empty()).map(drop),
        )
    }
}

fn finalize_credentials_dir(dir: &str, envvar: &str) -> Result {
    match make_mount_point(dir) {
        Ok(_) => {
            let flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | credentials_fs_mount_flags(true);
            let _ = mount_nofollow_verbose(LOG_WARNING, None, dir, None, flags, None);
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to make '{dir}' a mount point, ignoring");
        }
    }
    set_unset_env(envvar, Some(dir), true)
        .map_err(|e| log_error_errno!(e, "Failed to set ${envvar} environment variable"))
}

fn import_credentials_from_initrd_path(
    c: &mut ImportCredentialsContext,
    source_path: &str,
    target_dir: &str,
    with_mount: bool,
) -> Result {
    let source_dir_fd = match open_dir(source_path, OFlag::O_NOFOLLOW) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            log_debug!("No credentials passed via {source_path}.");
            return Ok(());
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to open '{source_path}', ignoring");
            return Ok(());
        }
    };
    let flags =
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::MUST_BE_REGULAR;
    let entries = match readdir_all(source_dir_fd.as_fd(), flags) {
        Ok(entries) => entries,
        Err(e) => {
            log_warning_errno!(e, "Failed to read '{source_path}' contents, ignoring");
            return Ok(());
        }
    };

    for de in entries {
        let file = de.name.to_string_lossy();
        // The suffix only makes sense in the ESP.
        let Some(name) = file.strip_suffix(".cred") else {
            continue;
        };
        if !credential_name_valid(name) {
            log_warning!("Credential '{file}' has invalid name, ignoring.");
            continue;
        }
        if c.add_file(source_dir_fd.as_fd(), &file, name, target_dir, with_mount)? {
            log_debug!("Successfully copied boot credential '{name}'.");
        }
    }
    Ok(())
}

/// What was placed in the initrd. This has to happen now, since the transition to the host erases
/// it.
fn import_credentials_boot(system_ctx: &mut ImportCredentialsContext) -> Result {
    if !in_initrd() {
        return Ok(());
    }

    // By systemd-stub, from the EFI system partition: for this boot menu entry, and for all.
    let mut encrypted_ctx = ImportCredentialsContext::default();
    for p in ["/.extra/credentials/", "/.extra/global_credentials/"] {
        import_credentials_from_initrd_path(
            &mut encrypted_ctx,
            p,
            ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY,
            false,
        )?;
    }

    // By somebody on the host who answers for them, like systemd-vmspawn.
    let n_system_before = system_ctx.n_credentials;
    import_credentials_from_initrd_path(
        system_ctx,
        "/.extra/system_credentials/",
        SYSTEM_CREDENTIALS_DIRECTORY,
        true,
    )?;

    if encrypted_ctx.n_credentials > 0 {
        log_debug!(
            "Imported {} encrypted credentials from boot loader.",
            encrypted_ctx.n_credentials
        );
        finalize_credentials_dir(
            ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY,
            "ENCRYPTED_CREDENTIALS_DIRECTORY",
        )?;
    }
    let n = system_ctx.n_credentials - n_system_before;
    if n > 0 {
        log_debug!("Imported {n} trusted credentials from boot loader.");
    }
    Ok(())
}

fn proc_cmdline_item(c: &mut ImportCredentialsContext, key: &str, value: Option<&str>) -> Result {
    let base64 = if proc_cmdline_key_streq(key, "systemd.set_credential") {
        false
    } else if proc_cmdline_key_streq(key, "systemd.set_credential_binary") {
        true
    } else {
        return Ok(());
    };

    let Some((name, data)) = value.and_then(|v| v.split_once(':')) else {
        log_warning!(
            "Credential assignment through kernel command line lacks ':' character, ignoring: {}",
            value.unwrap_or("(null)")
        );
        return Ok(());
    };
    if !credential_name_valid(name) {
        log_warning!("Credential name '{name}' is invalid, ignoring.");
        return Ok(());
    }

    let binary;
    let data = if base64 {
        match unbase64mem(data) {
            Ok(b) => {
                binary = b;
                &binary[..]
            }
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to decode binary credential '{name}' data, ignoring"
                );
                return Ok(());
            }
        }
    } else {
        data.as_bytes()
    };
    if c.add_data(name, data)? {
        log_debug!("Successfully processed kernel command line credential '{name}'.");
    }
    Ok(())
}

fn import_credentials_proc_cmdline(c: &mut ImportCredentialsContext) -> Result {
    proc_cmdline_parse(
        |key, value| proc_cmdline_item(c, key, value),
        ProcCmdlineFlags::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to parse /proc/cmdline"))
}

fn import_credentials_qemu(c: &mut ImportCredentialsContext) -> Result {
    // The firmware is not trusted in a confidential VM, and /sys is not ours in a container.
    if in_container() || detect_confidential_virtualization() != ConfidentialVirtualization::None {
        return Ok(());
    }

    let source_dir_fd = match open_dir(QEMU_FWCFG_PATH, OFlag::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            log_debug!("No credentials passed via fw_cfg.");
            return Ok(());
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to open '{QEMU_FWCFG_PATH}', ignoring");
            return Ok(());
        }
    };
    let entries = match readdir_all(
        source_dir_fd.as_fd(),
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT,
    ) {
        Ok(entries) => entries,
        Err(e) => {
            log_warning_errno!(e, "Failed to read '{QEMU_FWCFG_PATH}' contents, ignoring");
            return Ok(());
        }
    };

    for de in entries {
        let name = de.name.to_string_lossy();
        if !credential_name_valid(&name) {
            log_warning!("Credential '{name}' has invalid name, ignoring.");
            continue;
        }
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let vfd = match openat(&source_dir_fd, name.as_ref(), flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(e, "Failed to open '{QEMU_FWCFG_PATH}'/{name}/, ignoring");
                continue;
            }
        };
        let szs = match read_virtual_file_at(vfd.as_fd(), "size", Some(LINE_MAX)) {
            Ok((szs, _)) => String::from_utf8_lossy(&szs).trim().to_owned(),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read '{QEMU_FWCFG_PATH}'/{name}/size, ignoring"
                );
                continue;
            }
        };
        let sz = match safe_atou64(&szs) {
            Ok(v) => v,
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Failed to parse size of credential '{name}', ignoring: {szs}"
                );
                continue;
            }
        };
        if !c.credential_size_ok(&name, sz) {
            continue;
        }

        // Not a symlink, since the kernel says that the raw file is empty.
        let rfd = match open_file_at(vfd.as_fd(), "raw") {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(e, "Failed to open '{QEMU_FWCFG_PATH}'/{name}/raw, ignoring");
                continue;
            }
        };
        let what = format!("create credential '{name}'");
        if c.add(SYSTEM_CREDENTIALS_DIRECTORY, true, &name, sz, &what, |fd| {
            copy_bytes(rfd.as_fd(), fd, sz, CopyFlags::empty()).map(drop)
        })? {
            log_debug!("Successfully copied qemu fw_cfg credential '{name}'.");
        }
    }
    Ok(())
}

/// An assignment in one of the OEM strings, as name and value.
fn parse_smbios_string(string: &[u8]) -> Option<(String, Vec<u8>)> {
    let (assignment, base64) = if let Some(n) = string.strip_prefix(b"io.systemd.credential:") {
        (n, false)
    } else if let Some(n) = string.strip_prefix(b"io.systemd.credential.binary:") {
        (n, true)
    } else {
        log_debug!("Ignoring OEM string: {}", cescape(string));
        return None;
    };

    let Some(eq) = assignment.iter().position(|b| *b == b'=') else {
        log_warning!("SMBIOS OEM string lacks '=' character, ignoring.");
        return None;
    };
    let name = String::from_utf8_lossy(&assignment[..eq]).into_owned();
    if !credential_name_valid(&name) {
        log_warning!("SMBIOS credential name '{name}' is not valid, ignoring.");
        return None;
    }

    let data = &assignment[eq + 1..];
    if !base64 {
        return Some((name, data.to_vec()));
    }
    match unbase64mem(data) {
        Ok(data) => Some((name, data)),
        Err(e) => {
            log_warning_errno!(e, "Failed to base64 decode credential '{name}', ignoring");
            None
        }
    }
}

fn import_credentials_smbios(c: &mut ImportCredentialsContext) -> Result {
    if in_container() {
        return Ok(());
    }

    // The strings are controlled by the host. In a confidential VM we only accept them if sd-boot or
    // sd-stub measured them, which the firmware does not do, and which there is a register for with
    // TDX only.
    let cv = detect_confidential_virtualization();
    if cv != ConfidentialVirtualization::None {
        if cv != ConfidentialVirtualization::Tdx {
            return Ok(());
        }
        match efi_measured_smbios(LOG_DEBUG) {
            Err(_) => return Ok(()),
            Ok(false) => {
                log_debug!(
                    "Boot loader did not measure the SMBIOS table, ignoring SMBIOS credentials in confidential VM."
                );
                return Ok(());
            }
            Ok(true) => {}
        }
    }

    for i in 0..=u32::MAX {
        let data = match read_smbios11_field(i, CREDENTIALS_TOTAL_SIZE_MAX) {
            Ok(data) => data,
            Err(Errno::ENOENT) => break,
            Err(e) => {
                log_warning_errno!(e, "Failed to read SMBIOS type #11 object {i}, ignoring");
                break;
            }
        };
        for string in data.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            if let Some((name, value)) = parse_smbios_string(string)
                && c.add_data(&name, &value)?
            {
                log_debug!("Successfully processed SMBIOS credential '{name}'.");
            }
        }
    }
    Ok(())
}

/// Moves what the initrd left for us into our own directory, once after the transition.
fn import_credentials_initrd(c: &mut ImportCredentialsContext) -> Result {
    if in_initrd() {
        return Ok(());
    }

    let source_dir_fd = match open_dir(INITRD_CREDENTIALS_DIRECTORY, OFlag::O_NOFOLLOW) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(Errno::ENOENT, "No credentials passed from initrd.");
            return Ok(());
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to open '{INITRD_CREDENTIALS_DIRECTORY}', ignoring"
            );
            return Ok(());
        }
    };
    let entries = match readdir_all(
        source_dir_fd.as_fd(),
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT,
    ) {
        Ok(entries) => entries,
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to read '{INITRD_CREDENTIALS_DIRECTORY}' contents, ignoring"
            );
            return Ok(());
        }
    };

    for de in entries {
        let name = de.name.to_string_lossy();
        if !credential_name_valid(&name) {
            log_warning!("Credential '{name}' has invalid name, ignoring.");
            continue;
        }
        if c.add_file(
            source_dir_fd.as_fd(),
            &name,
            &name,
            SYSTEM_CREDENTIALS_DIRECTORY,
            true,
        )? {
            log_debug!("Successfully copied initrd credential '{name}'.");
            let _ = unlinkat(&source_dir_fd, name.as_ref(), UnlinkatFlags::NoRemoveDir);
        }
    }

    drop(source_dir_fd);
    if let Err(e) = std::fs::remove_dir(INITRD_CREDENTIALS_DIRECTORY) {
        log_warning_errno!(
            e,
            "Failed to remove {INITRD_CREDENTIALS_DIRECTORY} after import, ignoring"
        );
    }
    Ok(())
}

fn import_credentials_trusted(c: &mut ImportCredentialsContext) -> Result {
    let n_before = c.n_credentials;
    let mut ret = import_credentials_qemu(c);
    gather(&mut ret, import_credentials_smbios(c));
    gather(&mut ret, import_credentials_proc_cmdline(c));
    gather(&mut ret, import_credentials_initrd(c));

    let n = c.n_credentials - n_before;
    if n > 0 {
        log_debug!("Imported {n} credentials from kernel command line/smbios/fw_cfg/initrd.");
    }
    ret
}

/// After the transition from the initrd, which imported everything but its own.
fn merge_credentials_trusted(creds_dir: Option<&str>) -> Result {
    if in_initrd() {
        return Ok(());
    }
    if !creds_dir.is_some_and(|d| path_equal(d, SYSTEM_CREDENTIALS_DIRECTORY)) {
        log_debug!(
            "Not importing initrd credentials, as foreign $CREDENTIALS_DIRECTORY has been set."
        );
        return Ok(());
    }

    let mut c = ImportCredentialsContext::default();
    let r = import_credentials_initrd(&mut c);
    if c.n_credentials > 0 {
        log_debug!("Merged {} credentials from initrd.", c.n_credentials);
        finalize_credentials_dir(SYSTEM_CREDENTIALS_DIRECTORY, "CREDENTIALS_DIRECTORY")?;
    }
    r
}

fn symlink_credential_dir(envvar: &str, path: &str, location: &str) -> Result {
    if !path_is_valid(path) || !path_is_absolute(path) {
        log_error!("String specified via ${envvar} is not a valid absolute path, refusing: {path}");
        return Err(Errno::EINVAL);
    }
    // Most likely we set the variable ourselves, earlier.
    if path_equal(path, location) {
        return Ok(());
    }
    symlink_idempotent(path, location, true)
        .map_err(|e| log_error_errno!(e, "Failed to link ${envvar} to {location}"))
}

/// Where the VMM wants to hear from us, unless it told us in the environment.
fn setenv_notify_socket() {
    let address = match read_credential_with_decryption_string("vmm.notify_socket") {
        Ok(address) => address,
        Err(e) => {
            log_warning_errno!(e, "Failed to read 'vmm.notify_socket' credential, ignoring");
            return;
        }
    };
    if let Some(address) = address.filter(|a| !a.is_empty())
        && let Err(e) = set_unset_env("NOTIFY_SOCKET", Some(&address), true)
    {
        log_warning_errno!(
            e,
            "Failed to set $NOTIFY_SOCKET environment variable, ignoring"
        );
    }
}

fn report_credentials_per_func(title: &str, get_directory_func: fn() -> Result<String>) -> usize {
    let d = match get_directory_func() {
        Ok(d) => d,
        // Not set.
        Err(Errno::ENXIO) => return 0,
        Err(e) => {
            log_warning_errno!(e, "Failed to determine {title} directory");
            return 0;
        }
    };
    let entries = match readdir_all_at(
        AT_FDCWD,
        &d,
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT,
    ) {
        Ok(entries) => entries,
        Err(e) => {
            log_warning_errno!(e, "Failed to enumerate credentials directory {d}");
            return 0;
        }
    };
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|de| de.name())
        .filter(|n| credential_name_valid(n))
        .collect();
    if !names.is_empty() {
        log_info!("Received {title}: {}", names.join(", "));
    }
    names.len()
}

fn report_credentials() {
    let p = report_credentials_per_func("regular credentials", get_credentials_dir);
    let q = report_credentials_per_func("untrusted credentials", get_encrypted_credentials_dir);
    log_full!(
        if p > 0 || q > 0 { LOG_INFO } else { LOG_DEBUG },
        "Acquired {p} regular credentials, {q} untrusted credentials."
    );
}

pub fn import_credentials() -> Result {
    let received = |dir: Result<String>, what: &str| match dir {
        Ok(dir) => Some(dir),
        // Not set yet.
        Err(Errno::ENXIO) => None,
        Err(e) => {
            log_warning_errno!(e, "Failed to determine {what} directory, ignoring");
            None
        }
    };
    let creds_dir = received(get_credentials_dir(), "credentials");
    let encrypted_creds_dir = received(get_encrypted_credentials_dir(), "encrypted credentials");

    let mut r;
    if creds_dir.is_some() || encrypted_creds_dir.is_some() {
        log_debug!(
            "Not importing credentials, $CREDENTIALS_DIRECTORY or $ENCRYPTED_CREDENTIALS_DIRECTORY already set."
        );
        r = Ok(());
        if let Some(dir) = &creds_dir {
            r = symlink_credential_dir("CREDENTIALS_DIRECTORY", dir, SYSTEM_CREDENTIALS_DIRECTORY);
        }
        if let Some(dir) = &encrypted_creds_dir {
            let location = ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY;
            gather(
                &mut r,
                symlink_credential_dir("ENCRYPTED_CREDENTIALS_DIRECTORY", dir, location),
            );
        }
        gather(&mut r, merge_credentials_trusted(creds_dir.as_deref()));
    } else {
        let flags = ProcCmdlineFlags::STRIP_RD_PREFIX | ProcCmdlineFlags::TRUE_WHEN_MISSING;
        match proc_cmdline_get_bool("systemd.import_credentials", flags) {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to check systemd.import_credentials= kernel command line option, proceeding"
                );
            }
            Ok(Some(false)) => {
                log_notice!(
                    "systemd.import_credentials=no is set, skipping importing of credentials."
                );
                return Ok(());
            }
            Ok(_) => {}
        }

        let mut system_ctx = ImportCredentialsContext::default();
        r = import_credentials_boot(&mut system_ctx);
        gather(&mut r, import_credentials_trusted(&mut system_ctx));
        if system_ctx.n_credentials > 0 {
            gather(
                &mut r,
                finalize_credentials_dir(SYSTEM_CREDENTIALS_DIRECTORY, "CREDENTIALS_DIRECTORY"),
            );
        }
    }

    report_credentials();
    setenv_notify_socket();
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smbios_strings_are_assignments() {
        let parse = |s: &str| parse_smbios_string(s.as_bytes());
        assert_eq!(
            parse("io.systemd.credential:a.b=c=d"),
            Some(("a.b".into(), b"c=d".to_vec()))
        );
        assert_eq!(
            parse("io.systemd.credential:empty="),
            Some(("empty".into(), Vec::new()))
        );
        assert_eq!(
            parse("io.systemd.credential.binary:x=AAEC"),
            Some(("x".into(), vec![0, 1, 2]))
        );
        for bad in [
            "io.systemd.credential:nothing",
            "io.systemd.credential:/=x",
            "io.systemd.credential:=x",
            "io.systemd.credential.binary:x=A*",
            "io.systemd.stub.kernel-cmdline-extra=foo",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn sizes_are_limited_together() {
        let c = ImportCredentialsContext {
            size_sum: 1024 * 1024 - 10,
            ..Default::default()
        };
        assert!(c.credential_size_ok("x", 10));
        assert!(!c.credential_size_ok("x", 11));
        assert!(!ImportCredentialsContext::default().credential_size_ok("x", 1024 * 1024 + 1));
    }
}
