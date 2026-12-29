//! systemd-bless-boot-generator: `src/bless-boot/bless-boot-generator.c`
//!
//! Lets systemd-bless-boot.service mark this boot as good once it got far enough, if boots are counted.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::efivars::{efi_loader_variable, efivar_path, is_efi_boot};
use sd_basic::errno::errno_of;
use sd_basic::initrd_util::in_initrd;
use sd_basic::special::SPECIAL_BASIC_TARGET;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{Errno, Result, log_debug, log_debug_errno_field, log_error_errno};
use sd_shared::generator::{generator_add_symlink, generator_setup, generator_soft_rebooted};
use sd_shared::main_func::main_function;

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    if in_initrd() {
        log_debug!("Skipping generator, running in the initrd.");
        return Ok(0);
    }
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        log_debug!("Skipping generator, running in a container.");
        return Ok(0);
    }
    if generator_soft_rebooted() {
        log_debug!("Skipping generator, current system is entered via soft-reboot.");
        return Ok(0);
    }
    if !is_efi_boot() {
        log_debug!("Skipping generator, not an EFI boot.");
        return Ok(0);
    }
    let variable = efivar_path(&efi_loader_variable("LoaderBootCountPath"));
    if let Err(e) = std::fs::metadata(variable) {
        let e = errno_of(&e);
        if e == Errno::ENOENT {
            log_debug_errno_field!(
                Errno::ENOENT,
                "Skipping generator, not booted with boot counting in effect."
            );
            return Ok(0);
        }
        return Err(log_error_errno!(
            e,
            "Failed to check if LoaderBootCountPath EFI variable exists"
        ));
    }

    // From basic.target, which all normal boots reach, but not rescue.target or emergency.target.
    generator_add_symlink(
        &directories.early,
        SPECIAL_BASIC_TARGET,
        "wants",
        "systemd-bless-boot.service",
    )?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
