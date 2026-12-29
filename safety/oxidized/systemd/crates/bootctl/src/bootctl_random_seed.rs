//! `src/bootctl/bootctl-random-seed.c`

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{UnlinkatFlags, fsync, syncfs, unlinkat};
use sd_basic::efivars::{efi_get_variable_size, efi_loader_variable, efi_set_variable};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::fd_util::fd_get_path;
use sd_basic::fs_util::open_mkdir_at;
use sd_basic::glyph_util::{Glyph, optional_glyph};
use sd_basic::io_util::loop_write;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::sha256::Sha256;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno_field, log_error, log_error_errno,
    log_error_errno_field, log_info, log_notice, log_notice_errno, log_warning_errno_field,
};
use sd_boot_shared::find_esp::find_esp_and_warn;
use sd_shared::log_error_synthetic;

use crate::bootctl_util::touch_variables;
use crate::{Args, GracefulMode, arg_graceful};

const RANDOM_EFI_SEED_SIZE: usize = 32;

/// Returns whether it warned: everybody would know the seed.
fn random_seed_verify_permissions(fd: BorrowedFd<'_>, expected_type: libc::mode_t) -> Result<bool> {
    let full_path = fd_get_path(fd)
        .map_err(|e| log_error_errno!(e, "Unable to determine full path of random seed fd"))?;
    let st = fstat(fd).map_err(|e| log_error_errno!(e, "Unable to stat {full_path}"))?;
    if (st.st_mode ^ expected_type) & libc::S_IFMT != 0 {
        return Err(log_error_synthetic!(
            Errno::EBADF,
            "Unexpected inode type when validating random seed access mode on '{full_path}'."
        ));
    }
    if st.st_mode & 0o007 == 0 {
        return Ok(false);
    }

    let (sign, space) = (
        optional_glyph(Glyph::WarningSign),
        optional_glyph(Glyph::Space),
    );
    if expected_type == libc::S_IFREG {
        log_error!(
            "{sign}{space}Random seed file '{full_path}' is world accessible, which is a security \
             hole!{space}{sign}"
        );
    } else {
        log_error!(
            "{sign}{space} Mount point '{full_path}' which backs the random seed file is world accessible, \
             which is a security hole! {space}{sign}"
        );
    }
    Ok(true)
}

/// The token makes sure that images that are used on several machines do not all start with the same seed.
fn set_system_token(args: &mut Args) -> Result {
    if !touch_variables(args) {
        return Ok(());
    }
    match secure_getenv_bool("SYSTEMD_WRITE_SYSTEM_TOKEN") {
        Ok(true) | Err(Errno::ENXIO) => {}
        Ok(false) => {
            log_notice!(
                "Not writing system token, because $SYSTEMD_WRITE_SYSTEM_TOKEN is set to false."
            );
            return Ok(());
        }
        Err(e) => {
            log_warning_errno_field!(e, "Failed to parse $SYSTEMD_WRITE_SYSTEM_TOKEN, ignoring.");
        }
    }

    let variable = efi_loader_variable("LoaderSystemToken");
    match efi_get_variable_size(&variable) {
        Ok(token_size) if token_size >= RANDOM_EFI_SEED_SIZE => {
            // The firmware may not like it if this is written at every boot.
            log_debug!("System token already written, not updating.");
            return Ok(());
        }
        Ok(token_size) => log_debug!(
            "Existing system token size ({token_size}) does not match our expectations \
             ({RANDOM_EFI_SEED_SIZE}), replacing."
        ),
        Err(e @ Errno::ENODATA) => {
            log_debug_errno_field!(
                e,
                "LoaderSystemToken EFI variable is invalid (too short?), replacing."
            );
        }
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(log_error_errno!(e, "Failed to test system token validity")),
    }

    let mut buffer = [0; RANDOM_EFI_SEED_SIZE];
    crypto_random_bytes(&mut buffer)
        .map_err(|e| log_error_errno!(e, "Failed to acquire random seed"))?;

    // Only root is to read this, though the kernel ignores the mode.
    let _umask = UmaskGuard::new(0o077);
    match efi_set_variable(&variable, &buffer) {
        Ok(()) => log_info!(
            "Successfully initialized system token in EFI variable with {RANDOM_EFI_SEED_SIZE} bytes."
        ),
        Err(e) if arg_graceful(args) == GracefulMode::No => {
            return Err(log_error_errno!(
                e,
                "Failed to write 'LoaderSystemToken' EFI variable"
            ));
        }
        Err(e) => {
            let hint = if e == Errno::EINVAL {
                " (firmware problem?)"
            } else {
                ""
            };
            log_notice_errno!(
                e,
                "Unable to write 'LoaderSystemToken' EFI variable{hint}, ignoring"
            );
        }
    }
    Ok(())
}

pub fn install_random_seed(args: &mut Args, esp: &str, esp_fd: BorrowedFd<'_>) -> Result {
    const NAME: &str = "random-seed";
    if !args.install_random_seed {
        return Ok(());
    }

    let _ = random_seed_verify_permissions(esp_fd, libc::S_IFDIR);
    let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let loader_dir_fd = open_mkdir_at(esp_fd, "loader", flags, 0o775)
        .map_err(|e| log_error_errno!(e, "Failed to open loader directory '{esp}/loader'"))?;

    let mut buffer = [0; RANDOM_EFI_SEED_SIZE];
    crypto_random_bytes(&mut buffer)
        .map_err(|e| log_error_errno!(e, "Failed to acquire random seed"))?;
    // The sizes are hashed as well, so that it is clear what belongs to what.
    let mut hash_state = Sha256::new();
    let mut process = |data: &[u8]| {
        hash_state.process_bytes(data.len().to_ne_bytes());
        hash_state.process_bytes(data);
    };
    process(&buffer);

    let mut warned = false;
    let mut refreshed = false;
    let flags = OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NOCTTY;
    match openat(&loader_dir_fd, NAME, flags, Mode::empty()) {
        Err(Errno::ENOENT) => process(&[]),
        Err(e) => return Err(log_error_errno!(e, "Failed to open old random seed file")),
        Ok(fd) => {
            warned = random_seed_verify_permissions(fd.as_fd(), libc::S_IFREG).unwrap_or(false);
            let n = nix::unistd::read(&fd, &mut buffer)
                .map_err(|e| log_error_errno!(e, "Failed to read old random seed file"))?;
            process(&buffer[..n]);
            refreshed = n > 0;
        }
    }
    let buffer = hash_state.finish();

    let tmp = tempfn_random(NAME, Some("bootctl"))?;
    let flags = OFlag::O_CREAT
        | OFlag::O_EXCL
        | OFlag::O_NOFOLLOW
        | OFlag::O_NOCTTY
        | OFlag::O_WRONLY
        | OFlag::O_CLOEXEC;
    let fd = openat(
        &loader_dir_fd,
        tmp.as_str(),
        flags,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open random seed file for writing"))?;
    let r = (|| {
        if !warned {
            let _ = random_seed_verify_permissions(fd.as_fd(), libc::S_IFREG);
        }
        loop_write(fd.as_fd(), buffer)
            .map_err(|e| log_error_errno!(e, "Failed to write random seed file"))?;
        fsync(&fd)
            .and_then(|()| fsync(&loader_dir_fd))
            .map_err(|e| log_error_errno!(e, "Failed to sync random seed file"))?;
        renameat(&loader_dir_fd, tmp.as_str(), &loader_dir_fd, NAME)
            .map_err(|e| log_error_errno!(e, "Failed to move random seed file into place"))
    })();
    if r.is_err() {
        let _ = unlinkat(&loader_dir_fd, tmp.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    r?;
    syncfs(&fd).map_err(|e| log_error_errno!(e, "Failed to sync ESP file system"))?;

    log_info!(
        "Random seed file {esp}/loader/random-seed successfully {} ({} bytes).",
        if refreshed { "refreshed" } else { "written" },
        buffer.len()
    );
    set_system_token(args)
}

pub fn verb_random_seed(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let esp = match find_esp_and_warn(args.root.as_deref(), args.esp_path.as_deref(), Some(false)) {
        Err(e @ Errno::ENOKEY) => {
            if arg_graceful(args) == GracefulMode::No {
                return Err(log_error_errno_field!(e, "Unable to find ESP."));
            }
            log_notice!("No ESP found, not initializing random seed.");
            return Ok(0);
        }
        r => r?,
    };
    args.esp_path = Some(esp.path.clone());
    install_random_seed(args, &esp.path, esp.fd.as_fd()).map(|()| 0)
}
