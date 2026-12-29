//! `src/systemctl/systemctl-start-special.c`: verbs about the state of the whole system.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::unistd::{AccessFlags, access};
use sd_basic::config::KEXEC;
use sd_basic::efivars::is_efi_boot;
use sd_basic::errno::errno_of;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::log::{LOG_DEBUG, LOG_INFO};
use sd_basic::parse_util::safe_atou8;
use sd_basic::path_util::path_join;
use sd_basic::process_util::{ForkFlags, ForkResult, execvp_safe, must_be_root, pidref_safe_fork};
use sd_basic::reboot_util::{kexec_loaded, update_reboot_parameter_and_warn};
use sd_basic::runtime_scope::runtime_scope_cmdline_option_to_string;
use sd_basic::strv::{strv_split_full, strv_uniq};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_full,
    log_notice,
};
use sd_boot_shared::bootspec::{
    BootConfig, boot_config_default_entry, boot_config_load_auto,
    boot_config_select_special_entries,
};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_shared::log_error_synthetic;

use crate::kexec::kexec_maybe_decompress_kernel;
use crate::logind::*;
use crate::start_unit::{verb_start, verb_to_action};
use crate::systemctl::{Action, Context};
use crate::trivial_method::verb_trivial_method;
use crate::util::{BusFocus, halt_now};

/// The last one wins if an argument comes up more than once.
fn deduplicate_kernel_cmdline(cmdline: &str) -> Result<String> {
    let flags = ExtractFlags::KEEP_QUOTE | ExtractFlags::RETAIN_ESCAPE | ExtractFlags::RELAX;
    let mut l = strv_split_full(cmdline, None, flags)?;
    l.reverse();
    strv_uniq(&mut l);
    l.reverse();
    Ok(l.join(" "))
}

/// The options of the entry, then those of the running kernel, then those of the command line.
fn assemble_kernel_cmdline(c: &Context, options: &[String]) -> Result<String> {
    let mut l = options.join(" ");
    let more = [&c.reuse_kernel_cmdline, &c.kernel_cmdline];
    let more: Vec<_> = more
        .into_iter()
        .flatten()
        .filter(|o| !o.is_empty())
        .collect();
    if more.is_empty() {
        return Ok(l);
    }
    for o in more {
        if !l.is_empty() {
            l.push(' ');
        }
        l.push_str(o);
    }
    deduplicate_kernel_cmdline(&l)
        .map_err(|e| log_error_errno!(e, "Failed to deduplicate kernel command line"))
}

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "powerpc64",
    target_arch = "s390x"
))]
fn kexec_file_load(kernel: BorrowedFd, initrd: Option<BorrowedFd>, options: &CStr) -> Result {
    const KEXEC_FILE_NO_INITRAMFS: libc::c_ulong = 0x4;
    let flags = if initrd.is_some() {
        0
    } else {
        KEXEC_FILE_NO_INITRAMFS
    };
    // SAFETY: the length is that of the string with its NUL.
    let r = unsafe {
        libc::syscall(
            libc::SYS_kexec_file_load,
            kernel.as_raw_fd(),
            initrd.map_or(-1, |fd| fd.as_raw_fd()),
            options.count_bytes() + 1,
            options.as_ptr(),
            flags,
        )
    };
    Errno::result(r).map(drop)
}

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "powerpc64",
    target_arch = "s390x"
)))]
fn kexec_file_load(_: BorrowedFd, _: Option<BorrowedFd>, _: &CStr) -> Result {
    Err(Errno::ENOSYS)
}

/// Loads an image, or what is in it if the kernel does not know the format.
fn kexec_load(
    kernel: &str,
    kernel_fd: BorrowedFd,
    initrd_fd: Option<BorrowedFd>,
    options: &CStr,
) -> Result {
    let e = match kexec_file_load(kernel_fd, initrd_fd, options) {
        // On arm64 it is EINVAL, on most others ENOEXEC.
        Err(e @ (Errno::ENOEXEC | Errno::EINVAL)) => e,
        r => return r,
    };
    log_debug_errno!(e, "Kernel rejected image, trying decompression/extraction");
    match kexec_maybe_decompress_kernel(kernel, kernel_fd, initrd_fd.is_none()) {
        Ok(Some(k)) => {
            let initrd_fd = initrd_fd.or(k.initrd.as_ref().map(AsFd::as_fd));
            kexec_file_load(k.kernel.as_fd(), initrd_fd, options)
        }
        Ok(None) => Err(e),
        Err(extract_error) => {
            log_debug_errno!(
                extract_error,
                "Failed to decompress/extract kernel image, ignoring"
            );
            Err(e)
        }
    }
}

fn load_kexec_kernel(c: &Context) -> Result {
    if kexec_loaded() {
        if c.kernel_cmdline.is_some() || c.reuse_kernel_cmdline.is_some() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--kernel-cmdline=/--kernel-cmdline-reuse specified but kexec kernel already loaded"
            ));
        }
        log_debug!("Kexec kernel already loaded.");
        return Ok(());
    }

    let mut config = BootConfig::default();
    boot_config_load_auto(&mut config, None, None).map_err(|e| {
        if e == Errno::ENOKEY {
            log_error_errno_field!(
                e,
                "No kexec kernel loaded and autodetection failed.\n{}",
                if is_efi_boot() {
                    "Cannot automatically load kernel: ESP mount point not found."
                } else {
                    "Automatic loading works only on systems booted with EFI."
                }
            );
        }
        e
    })?;
    boot_config_select_special_entries(&mut config, false);
    let e = boot_config_default_entry(&config).ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENOENT,
            "No boot loader entry suitable as default, refusing to guess."
        )
    })?;
    log_debug!("Found default boot loader entry in file \"{}\"", e.path);

    let unsupported = |message: &str| Err(log_error_synthetic!(Errno::EOPNOTSUPP, "{message}"));
    let Some(kernel) = &e.kernel else {
        return unsupported(
            "Boot entry does not refer to Linux kernel, which is not supported currently.",
        );
    };
    if e.initrd.len() > 1 {
        return unsupported(
            "Boot entry specifies multiple initrds, which is not supported currently.",
        );
    }
    let in_root = |path: &str| path_join(&[e.root.as_deref().unwrap_or(""), path]);
    let (kernel, initrd) = (in_root(kernel), e.initrd.first().map(|i| in_root(i)));
    let options = assemble_kernel_cmdline(c, &e.options)?;

    log_full!(
        if c.quiet { LOG_DEBUG } else { LOG_INFO },
        "{} kexec_file_load() kernel=\"{kernel}\" cmdline=\"{options}\"{}",
        if c.dry_run { "Would call" } else { "Calling" },
        initrd
            .as_ref()
            .map_or_else(String::new, |i| format!(" initrd=\"{i}\""))
    );
    if c.dry_run {
        return Ok(());
    }

    let open = |path: &str, what: &str| {
        File::open(path)
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to open {what} '{path}'"))
    };
    let kernel_fd = open(&kernel, "kernel")?;
    let initrd_fd = initrd.as_ref().map(|i| open(i, "initrd")).transpose()?;
    let cmdline = CString::new(options.as_str()).map_err(|_e| Errno::EINVAL)?;
    let Err(e) = kexec_load(
        &kernel,
        kernel_fd.as_fd(),
        initrd_fd.as_ref().map(AsFd::as_fd),
        &cmdline,
    ) else {
        return Ok(());
    };
    log_debug_errno!(
        e,
        "kexec_file_load() failed, falling back to {KEXEC} binary"
    );

    // It may know the format, by way of the older kexec_load().
    access(KEXEC, AccessFlags::X_OK)
        .map_err(|e| log_error_errno!(e, "{KEXEC} is not available"))?;
    let mut args = vec![KEXEC, "--load", &kernel, "--append", &options];
    if let Some(initrd) = &initrd {
        args.extend(["--initrd", initrd]);
    }
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    let flags = ForkFlags::WAIT
        | ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    if let ForkResult::Child(_) = pidref_safe_fork("(kexec)", flags)? {
        execvp_safe(KEXEC, &args);
        // SAFETY: ends the child without running what belongs to the parent.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
    Ok(())
}

fn set_exit_code(c: &mut Context, code: u8) -> Result {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    bus_call_method(&bus, &BUS_SYSTEMD_MGR, "SetExitCode", &(code,))
        .map(drop)
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to set exit code: {e}"))
}

pub fn verb_start_special(args: &[String], data: usize, c: &mut Context) -> Result<i32> {
    let a = verb_to_action(&args[0]).ok_or(Errno::EINVAL)?;

    logind_check_inhibitors(c, a)?;
    if c.force >= 2 {
        must_be_root()?;
    }

    // These can also be performed by signal.
    let termination_action = matches!(a, Action::Halt | Action::Poweroff | Action::Reboot);
    if termination_action {
        prepare_firmware_setup(c)?;
        prepare_boot_loader_menu(c)?;
        prepare_boot_loader_entry(c)?;
    }

    // Also if it is no reboot, since the string is told to our supervisor, too.
    if let Some(argument) = &c.reboot_argument
        && (termination_action || a == Action::Kexec)
    {
        update_reboot_parameter_and_warn(Some(argument), false)?;
    }

    if a == Action::Kexec {
        if let Err(e) = load_kexec_kernel(c) {
            if c.force == 0 {
                return Err(e);
            }
            log_notice!("Failed to load kexec kernel, continuing without.");
        }
    } else if a == Action::Exit
        && let Some(code) = args.get(1)
    {
        // Without an argument it stays what it was set to before.
        let code = safe_atou8(code).map_err(|e| log_error_errno_field!(e, "Invalid exit code."))?;
        set_exit_code(c, code)?;
    }

    if termination_action && c.force >= 2 {
        return halt_now(c, a).map(|()| 0);
    }

    let r = if c.force >= 1 && (termination_action || matches!(a, Action::Kexec | Action::Exit)) {
        verb_trivial_method(args, data, c)
    } else {
        // First try logind, so that polkit can ask for authentication.
        match a {
            Action::Poweroff
            | Action::Reboot
            | Action::Kexec
            | Action::Halt
            | Action::SoftReboot => {
                if c.when != 0 {
                    match logind_schedule_shutdown(c, a) {
                        Err(Errno::ENOSYS) => {}
                        r => return r.map(|()| 0),
                    }
                } else {
                    match logind_reboot(c, a) {
                        Ok(()) => return Ok(0),
                        // It needs authentication, is not supported or already in progress.
                        Err(e @ (Errno::EACCES | Errno::EOPNOTSUPP | Errno::EINPROGRESS)) => {
                            return Err(e);
                        }
                        Err(_) => {}
                    }
                }
                // logind does not wait either.
                c.no_block = true;
            }
            Action::Suspend
            | Action::Hibernate
            | Action::HybridSleep
            | Action::SuspendThenHibernate => {
                // If logind is there and refuses, it has a reason.
                match logind_reboot(c, a) {
                    Ok(()) => return Ok(0),
                    Err(e) if e != Errno::ENOSYS && c.force == 0 => return Err(e),
                    Err(_) => {}
                }
                c.no_block = true;
            }
            Action::Sleep => return logind_reboot(c, a).map(|()| 0),
            // Behaves like its close relatives above.
            Action::Exit => c.no_block = true,
            _ => {}
        }
        verb_start(args, data, c)
    };

    if termination_action && c.force < 2 && matches!(r, Err(Errno::ENOENT | Errno::ETIMEDOUT)) {
        log_notice!(
            "It is possible to perform action directly, see discussion of --force --force in man:systemctl(1)."
        );
    }
    r
}

pub fn verb_start_system_special(args: &[String], data: usize, c: &mut Context) -> Result<i32> {
    if !c.is_system() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Bad action for {} mode.",
            runtime_scope_cmdline_option_to_string(c.runtime_scope)
        ));
    }
    verb_start_special(args, data, c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_cmdline() {
        assert_eq!(
            deduplicate_kernel_cmdline("a b=1 a c \"x y\" b=1").as_deref(),
            Ok("a c \"x y\" b=1")
        );
        assert_eq!(deduplicate_kernel_cmdline("").as_deref(), Ok(""));

        let options = ["root=/dev/sda1", "quiet", "quiet"].map(String::from);
        let mut c = Context::default();
        assert_eq!(
            assemble_kernel_cmdline(&c, &options).as_deref(),
            Ok("root=/dev/sda1 quiet quiet")
        );
        c.reuse_kernel_cmdline = Some("quiet rw".into());
        c.kernel_cmdline = Some("root=/dev/sda1".into());
        assert_eq!(
            assemble_kernel_cmdline(&c, &options).as_deref(),
            Ok("quiet rw root=/dev/sda1")
        );
        assert_eq!(
            assemble_kernel_cmdline(&c, &[]).as_deref(),
            Ok("quiet rw root=/dev/sda1")
        );
    }
}
