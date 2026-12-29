//! systemd-tpm2-generator: `src/tpm2-setup/tpm2-generator.c`
//!
//! Makes the boot wait for tpm2.target if the firmware says that there is a TPM and its driver is not loaded yet, and
//! starts a software TPM if there is none and the kernel command line asks for one.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::dropin::write_drop_in;
use sd_basic::efivars::is_efi_boot;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::find_executable;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse};
use sd_basic::special::{SPECIAL_SYSINIT_TARGET, SPECIAL_TPM2_TARGET};
use sd_basic::tpm2_util::Tpm2Support;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full, log_warning, log_warning_errno,
    log_warning_errno_field,
};
use sd_shared::generator::{SYSTEM_DATA_UNIT_DIR, generator_add_symlink, generator_setup};
use sd_shared::log_full_synthetic;
use sd_shared::main_func::main_function;
use sd_tpm2::tpm2_util::tpm2_support;

const SWTPM_SERVICE: &str = "systemd-tpm2-swtpm.service";

#[derive(Default)]
struct Args {
    /// `None`: nothing was said
    tpm2_wait: Option<bool>,
    tpm2_software_fallback: bool,
}

impl Args {
    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) {
        let parse = |name: &str| match value.map_or(Ok(true), parse_boolean) {
            Ok(b) => Some(b),
            Err(e) => {
                log_full_synthetic!(
                    sd_basic::log::LOG_WARNING,
                    e,
                    "Failed to parse '{name}=' kernel command line argument, ignoring: {}",
                    value.unwrap_or_default()
                );
                None
            }
        };
        if proc_cmdline_key_streq(key, "systemd.tpm2_wait") {
            self.tpm2_wait = parse("systemd.tpm2_wait").or(self.tpm2_wait);
        } else if proc_cmdline_key_streq(key, "systemd.tpm2_software_fallback") {
            self.tpm2_software_fallback =
                parse("systemd.tpm2_software_fallback").unwrap_or(self.tpm2_software_fallback);
        }
    }
}

fn generate_tpm_target_symlink(
    args: &Args,
    dest: &str,
    support: Tpm2Support,
    software_fallback_enabled: bool,
) -> Result {
    if args.tpm2_wait == Some(false) {
        log_debug!(
            "Not generating tpm2.target synchronization point, as this was explicitly turned off via kernel command line."
        );
        return Ok(());
    }
    if args.tpm2_wait.is_none() && !software_fallback_enabled {
        if support.contains(Tpm2Support::DRIVER) {
            log_debug!(
                "Not generating tpm2.target synchronization point, as TPM2 device is already present."
            );
            return Ok(());
        }
        if !support.contains(Tpm2Support::FIRMWARE) {
            log_debug!(
                "Not generating tpm2.target synchronization point, as firmware reports no TPM2 present."
            );
            return Ok(());
        }
    }
    let unit = format!("{SYSTEM_DATA_UNIT_DIR}/{SPECIAL_TPM2_TARGET}");
    generator_add_symlink(dest, SPECIAL_SYSINIT_TARGET, "wants", &unit)
        .map_err(|e| log_error_errno!(e, "Failed to hook in tpm2.target"))
}

/// True if there are units for a software TPM now.
fn generate_swtpm_symlink(args: &Args, dest: &str, support: Tpm2Support) -> Result<bool> {
    if !args.tpm2_software_fallback {
        return Ok(false);
    }
    if support.intersects(Tpm2Support::DRIVER | Tpm2Support::FIRMWARE) {
        log_debug!("Not generating software TPM units, as a TPM2 device is otherwise available.");
        return Ok(false);
    }
    if !is_efi_boot() {
        // The state of the TPM is stored in the ESP.
        log_warning!(
            "TPM software fallback requested but not booted in EFI mode, not pulling in software TPM unit."
        );
        return Ok(false);
    }
    match find_executable("swtpm") {
        Err(Errno::ENOENT) => {
            log_warning_errno_field!(
                Errno::ENOENT,
                "TPM software fallback requested but swtpm not available, not pulling in software TPM unit."
            );
            return Ok(false);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to determine if 'swtpm' is available"))?,
    };

    let unit = format!("{SYSTEM_DATA_UNIT_DIR}/{SWTPM_SERVICE}");
    generator_add_symlink(dest, SPECIAL_SYSINIT_TARGET, "wants", &unit)
        .map_err(|e| log_error_errno!(e, "Failed to hook in systemd-tpm2-swtpm.service"))?;

    let dependencies = if in_initrd() {
        "Wants=sysefi.mount\nAfter=sysefi.mount\n"
    } else {
        // Without XBOOTLDR the ESP is mounted to /boot. The automounts would do for starting, but only the mounts
        // themselves see to it that swtpm ends before they are unmounted.
        "After=boot.automount efi.automount boot.mount efi.mount\n"
    };
    let data =
        format!("# Automatically generated by systemd-tpm2-generator\n\n[Unit]\n{dependencies}");
    write_drop_in(dest, SWTPM_SERVICE, Some(50), "esp", &data).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to hook ESP mount before systemd-tpm2-swtpm.service"
        )
    })?;
    Ok(true)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let dest = generator_setup(&argv)?.dest;
    let mut args = Args::default();
    let parsed = proc_cmdline_parse(
        |key, value| {
            args.parse_proc_cmdline_item(key, value);
            Ok(())
        },
        ProcCmdlineFlags::STRIP_RD_PREFIX,
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }

    if args.tpm2_wait == Some(false) && !args.tpm2_software_fallback {
        log_debug!(
            "Not generating tpm2.target synchronization point or activating software TPM, as turned off via kernel command line."
        );
        return Ok(0);
    }

    let support = tpm2_support();
    if !support.contains(Tpm2Support::SYSTEM | Tpm2Support::SUBSYSTEM | Tpm2Support::LIBRARIES) {
        let explicit = args.tpm2_wait == Some(true) || args.tpm2_software_fallback;
        log_full!(
            if explicit { LOG_NOTICE } else { LOG_DEBUG },
            "Not generating tpm2.target synchronization point or activating software TPM, as userspace support for TPM2 is not complete."
        );
        return Ok(0);
    }

    let software_fallback_enabled = generate_swtpm_symlink(&args, &dest, support)?;
    generate_tpm_target_symlink(&args, &dest, support, software_fallback_enabled)?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
