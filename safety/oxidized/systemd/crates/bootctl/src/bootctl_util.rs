//! `src/bootctl/bootctl-util.c`

use std::os::fd::BorrowedFd;
use std::sync::Once;

use nix::fcntl::AT_FDCWD;
use nix::unistd::{AccessFlags, access};
use sd_basic::efivars::{efi_loader_variable, efivar_path, is_efi_boot, set_efi_boot};
use sd_basic::env_util::secure_getenv;
use sd_basic::fileio::read_one_line_file;
use sd_basic::id128::Id128;
use sd_basic::sync_util::syncfs_path;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_notice,
    log_warning, log_warning_errno,
};
use sd_boot_shared::boot_entry::boot_entry_token_ensure;
use sd_boot_shared::pe_binary::{pe_load_headers_and_sections, pe_read_section_text_by_name};
use sd_shared::log_error_synthetic;

use crate::Args;

#[cfg(target_arch = "x86_64")]
const EFI_MACHINE_TYPE_NAME: &str = "x64";
#[cfg(target_arch = "x86")]
const EFI_MACHINE_TYPE_NAME: &str = "ia32";
#[cfg(target_arch = "aarch64")]
const EFI_MACHINE_TYPE_NAME: &str = "aa64";
#[cfg(target_arch = "arm")]
const EFI_MACHINE_TYPE_NAME: &str = "arm";
#[cfg(target_arch = "riscv32")]
const EFI_MACHINE_TYPE_NAME: &str = "riscv32";
#[cfg(target_arch = "riscv64")]
const EFI_MACHINE_TYPE_NAME: &str = "riscv64";
#[cfg(target_arch = "loongarch64")]
const EFI_MACHINE_TYPE_NAME: &str = "loongarch64";
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv32",
    target_arch = "riscv64",
    target_arch = "loongarch64"
)))]
const EFI_MACHINE_TYPE_NAME: &str = "";

/// `RET_GATHER()`: keeps the first error.
pub fn gather(r: &mut Result, other: Result) {
    if r.is_ok() {
        *r = other;
    }
}

/// Whether to change EFI variables: as asked for, or else if they are those of the system we work on. Says once why
/// not.
pub fn touch_variables(args: &Args) -> bool {
    static ONCE: Once = Once::new();
    if let Some(b) = args.touch_variables {
        return set_efi_boot(b);
    }
    if args.root.is_some() {
        let what = if args.image.is_some() {
            "image"
        } else {
            "root directory"
        };
        ONCE.call_once(|| log_notice!("Operating on {what}, skipping EFI variable modifications."));
        return set_efi_boot(false);
    }
    if !is_efi_boot() {
        ONCE.call_once(|| {
            log_notice!(
                "Not booted with EFI or running in a container, skipping EFI variable modifications."
            );
        });
        return false;
    }
    true
}

/// For commands that do nothing else.
pub fn verify_touch_variables_allowed(args: &Args, command: &str) -> Result {
    match args.touch_variables {
        Some(true) => {
            set_efi_boot(true);
            return Ok(());
        }
        Some(false) => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "'{command}' operation cannot be combined with --variables=no."
            ));
        }
        None => {}
    }
    if args.root.is_some() {
        let what = if args.image.is_some() {
            "image"
        } else {
            "root directory"
        };
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Acting on {what}, refusing EFI variable setup."
        ));
    }
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "'{command}' operation not supported in a container."
        ));
    }
    if !is_efi_boot() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Not booted with UEFI."
        ));
    }
    match access(
        efivar_path(&efi_loader_variable("LoaderInfo")).as_str(),
        AccessFlags::F_OK,
    ) {
        Ok(()) => Ok(()),
        Err(e @ Errno::ENOENT) => {
            log_error_errno_field!(e, "Not booted with a supported boot loader.");
            Err(Errno::EOPNOTSUPP)
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to detect whether boot loader supports '{command}' operation"
        )),
    }
}

pub fn sync_everything(args: &Args) -> Result {
    let mut r = Ok(());
    for (path, what) in [(&args.esp_path, "the ESP"), (&args.xbootldr_path, "$BOOT")] {
        if let Some(path) = path {
            let k = syncfs_path(AT_FDCWD, path)
                .map_err(|e| log_error_errno!(e, "Failed to synchronize {what} '{path}'"));
            gather(&mut r, k);
        }
    }
    r
}

/// The architecture of the firmware, as in the names of EFI programs. 32 bit firmware may run a 64 bit system.
pub fn get_efi_arch() -> &'static str {
    if !cfg!(target_arch = "x86_64") {
        return EFI_MACHINE_TYPE_NAME;
    }
    match read_one_line_file("/sys/firmware/efi/fw_platform_size").as_deref() {
        Ok("64") | Err(Errno::ENOENT) => EFI_MACHINE_TYPE_NAME,
        Ok("32") => "ia32",
        Ok(platform_size) => {
            log_warning!(
                "Unknown EFI firmware word size '{platform_size}', using machine type '{EFI_MACHINE_TYPE_NAME}'."
            );
            EFI_MACHINE_TYPE_NAME
        }
        Err(e) => {
            log_warning_errno!(
                *e,
                "Error reading EFI firmware word size, assuming machine type '{EFI_MACHINE_TYPE_NAME}'"
            );
            EFI_MACHINE_TYPE_NAME
        }
    }
}

/// Product and version of a boot loader or stub, like `systemd-boot 262.2`. `ESRCH` if it has none.
pub fn get_file_version(fd: BorrowedFd<'_>) -> Result<String> {
    let none = |why: &str| {
        log_debug!("EFI binary {why}");
        Err(Errno::ESRCH)
    };
    let (_, sections) = match pe_load_headers_and_sections(fd) {
        Err(Errno::EBADMSG) => {
            return none("is not a valid PE file, assuming no version information.");
        }
        r => r?,
    };
    let sdmagic = match pe_read_section_text_by_name(fd, &sections, ".sdmagic", 4 * 1024) {
        Err(Errno::ENXIO | Errno::EBADMSG) => {
            return none("has no .sdmagic section, assuming no version information.");
        }
        r => r.map_err(|e| log_debug_errno!(e, "Failed to read .sdmagic section of EFI binary"))?,
    };
    let Some(p) = sdmagic.strip_prefix("#### LoaderInfo: ") else {
        return none(".sdmagic section lacks LoaderInfo marker.");
    };
    let Some(marker) = p.strip_suffix(" ####").filter(|m| !m.is_empty()) else {
        return none("has malformed LoaderInfo marker.");
    };
    log_debug!("EFI binary LoaderInfo marker: \"{marker}\"");
    Ok(marker.to_owned())
}

/// Makes sure that `args.entry_token` has a token, and returns it.
pub fn settle_entry_token(args: &mut Args) -> Result<String> {
    let conf_root = secure_getenv("KERNEL_INSTALL_CONF_ROOT");
    let root = args.root.as_deref();
    boot_entry_token_ensure(
        root,
        conf_root.as_deref(),
        Id128::NULL,
        false,
        &mut args.entry_token,
    )?;
    let token = args.entry_token.token.clone().unwrap_or_default();
    log_debug!("Using entry token: {token}");
    Ok(token)
}
