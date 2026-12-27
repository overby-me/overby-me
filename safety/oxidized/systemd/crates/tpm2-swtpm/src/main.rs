//! systemd-tpm2-swtpm: `src/tpm2-setup/tpm2-swtpm.c`
//!
//! Turns into a swtpm(8) with the state in the ESP, which is made in the initrd if it does not exist yet.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{AtFlags, OFlag};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, unlinkat};
use sd_basic::chase::{ChaseFlags, chase, chaseat};
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fileio::{
    ReadFullFileFlags, WriteDataFileFlags, read_full_file_full, write_data_file_atomic_at,
};
use sd_basic::hexdecoct::hexmem;
use sd_basic::hmac::hmac_sha256;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::memory_util::Erased;
use sd_basic::path_lookup::runtime_directory;
use sd_basic::path_util::find_executable;
use sd_basic::path_util::path_join;
use sd_basic::process_util::exec_path;
use sd_basic::rm_rf::{RemoveFlags, rm_rf_children};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning};
use sd_boot_shared::find_esp::find_esp_and_warn;
use sd_shared::daemon_util::sd_notify;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_tpm2::swtpm_util::{SWTPM_MANUFACTURED_MARKER, manufacture_swtpm};

const BOOT_SECRET_SIZE: usize = 32;

/// The secret that the stub gets from the firmware, `None` if there is none.
fn load_boot_secret() -> Result<Option<Erased>> {
    let bs = if in_initrd() {
        "/.extra/boot-secret"
    } else {
        "/run/systemd/stub/boot-secret"
    };
    let flags = ReadFullFileFlags::SECURE | ReadFullFileFlags::VERIFY_REGULAR;
    let secret = match read_full_file_full(AT_FDCWD, bs, None, Some(BOOT_SECRET_SIZE), flags, None)
    {
        Err(Errno::ENOENT) => {
            log_warning!("Boot secret ({bs}) not found, not encrypting software TPM state!");
            return Ok(None);
        }
        r => Erased::from(r.map_err(|e| log_error_errno!(e, "Failed to read '{bs}'"))?),
    };
    if secret.len() < BOOT_SECRET_SIZE {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Boot secret too short, refusing."
        ));
    }
    Ok(Some(secret))
}

/// The file with the key for swtpm, removed when dropped. If we become swtpm, that removes it.
struct SecretFile(String);

impl Drop for SecretFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn prepare_secret(runtime_dir: &str) -> Result<Option<SecretFile>> {
    let Some(boot_secret) = load_boot_secret()? else {
        return Ok(None);
    };
    let secret = Erased::from(hmac_sha256(&boot_secret, "systemd swtpm tag v1").to_vec());
    let path = path_join(&[runtime_dir, "secret"]);
    // swtpm takes keys of 16 bytes.
    let hex = Erased::from(hexmem(&secret[..16]).into_bytes());
    write_data_file_atomic_at(AT_FDCWD, &path, &hex, WriteDataFileFlags::MODE_0400)
        .map_err(|e| log_error_errno!(e, "Failed to write secret file"))?;
    Ok(Some(SecretFile(path)))
}

fn setup_swtpm(state_dir: &str, state_fd: &OwnedFd, secret: Option<&str>) -> Result {
    const VOLATILE_STATE: &str = "tpm2-00.volatilestate";
    if in_initrd() {
        match unlinkat(state_fd, VOLATILE_STATE, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(nix::errno::Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to remove '{VOLATILE_STATE}'")),
        }
    }

    // Without the marker the TPM may be incomplete, however much there is of it.
    match faccessat(
        state_fd,
        SWTPM_MANUFACTURED_MARKER,
        AccessFlags::F_OK,
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(()) => {
            log_debug!(
                "TPM state directory holds a fully manufactured TPM, not manufacturing a TPM."
            );
            return Ok(());
        }
        Err(nix::errno::Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check for TPM manufacture marker"
            ));
        }
    }
    if !in_initrd() {
        return Err(log_error_synthetic!(
            Errno::ESTALE,
            "swtpm TPM state directory has not been initialized in the initrd, refusing."
        ));
    }

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let wipe_fd = fd_reopen(state_fd.as_fd(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to reopen swtpm state directory"))?;
    rm_rf_children(wipe_fd, RemoveFlags::PHYSICAL, None)
        .map_err(|e| log_error_errno!(e, "Failed to clear incomplete swtpm state directory"))?;
    log_debug!("TPM state directory holds no fully manufactured TPM, manufacturing a TPM.");
    manufacture_swtpm(state_dir, secret)
}

fn find_state_dir() -> Result<(String, OwnedFd)> {
    let flags = ChaseFlags::TRIGGER_AUTOFS
        | ChaseFlags::PROHIBIT_SYMLINKS
        | ChaseFlags::MKDIR_0755
        | ChaseFlags::MUST_BE_DIRECTORY;
    let failed = |e| log_error_errno!(e, "Failed to open swtpm state directory in ESP");
    let (path, fd) = if in_initrd() {
        // What mounts the ESP this early uses this place only.
        let c = chase(
            "/loader/swtpm",
            Some("/sysefi"),
            flags | ChaseFlags::PREFIX_ROOT,
        )
        .map_err(failed)?;
        (c.path, c.fd)
    } else {
        let esp = find_esp_and_warn(None, None, Some(false)).map_err(|e| match e {
            Errno::ENOKEY => log_full_synthetic!(sd_basic::log::LOG_ERR, e, "No ESP discovered."),
            _ => e,
        })?;
        let c = chaseat(esp.fd.as_fd(), esp.fd.as_fd(), "/loader/swtpm", flags).map_err(failed)?;
        (path_join(&[&esp.path, &c.path]), c.fd)
    };
    Ok((path, fd.ok_or(Errno::ENOENT).map_err(failed)?))
}

fn run(_argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let (runtime_dir, _) = runtime_directory(RuntimeScope::System, "systemd/swtpm")
        .map_err(|e| log_error_errno!(e, "Unable to determine runtime directory"))?;
    let swtpm = find_executable("swtpm")
        .map_err(|e| log_error_errno!(e, "Failed to find 'swtpm' binary"))?;
    let (state_dir, state_fd) = find_state_dir()?;
    let secret = prepare_secret(&runtime_dir)?;
    let secret_path = secret.as_ref().map(|s| s.0.as_str());
    setup_swtpm(&state_dir, &state_fd, secret_path)?;

    let mut args: Vec<String> = [&swtpm, "chardev", "--vtpm-proxy", "--tpm2"]
        .map(str::to_owned)
        .to_vec();
    // In the initrd the daemon is stopped for a moment only, to be started again on the host: a shutdown command to the
    // TPM would be wrong then.
    let flags = if in_initrd() {
        "startup-clear,disable-auto-shutdown"
    } else {
        "startup-clear"
    };
    args.push(format!("--flags={flags}"));
    args.push(format!("--ctrl=type=unixio,path={runtime_dir}/socket"));
    args.extend(secret_path.map(|s| format!("--key=file={s},format=hex,mode=aes-cbc,remove=true")));
    args.push(format!("--tpmstate=dir={state_dir},mode=0600"));
    if log_get_max_level() >= LOG_DEBUG {
        log_debug!(
            "Chain-loading: {}",
            quote_command_line(&args, ShellEscapeFlags::EMPTY)
        );
    }

    // swtpm does not know how to do that itself.
    sd_notify("READY=1");
    // SAFETY: there are no other threads.
    unsafe { std::env::remove_var("NOTIFY_SOCKET") };
    let environment: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    Err(log_error_errno!(
        exec_path(&swtpm, &args, &environment),
        "Failed to chainload swtpm"
    ))
}

fn main() -> ExitCode {
    main_function(run)
}
