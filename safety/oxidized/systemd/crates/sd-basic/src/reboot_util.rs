//! `src/shared/reboot-util.c`

use std::ffi::CString;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::errno::{Errno, Result};
use crate::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use crate::path_util::NAME_MAX;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use crate::umask_util::UmaskGuard;
use crate::utf8::ascii_is_valid;
use crate::virt::{Virtualization, detect_container};

const REBOOT_PARAM_FILE: &str = "/run/systemd/reboot-param";

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RebootFlags: u32 {
        /// Say what is going to be done, and log all errors.
        const LOG = 1 << 0;
        /// Return right before actually doing it.
        const DRY_RUN = 1 << 1;
        /// Use plain reboot() if it does not work with an argument, or there is none.
        const FALLBACK = 1 << 2;
    }
}

/// The system call with its last argument, which only `LINUX_REBOOT_CMD_RESTART2` has. If it
/// returns at all, it failed or changed a setting.
pub fn raw_reboot(cmd: i32, arg: Option<&str>) -> Result {
    let arg = arg
        .map(|arg| CString::new(arg).map_err(|_e| Errno::EINVAL))
        .transpose()?;
    let ptr = arg.as_ref().map_or(std::ptr::null(), |arg| arg.as_ptr());
    // SAFETY: the argument is NULL or ends with NUL.
    let r = unsafe {
        libc::syscall(
            libc::SYS_reboot,
            libc::LINUX_REBOOT_MAGIC1,
            libc::LINUX_REBOOT_MAGIC2,
            cmd,
            ptr,
        )
    };
    Errno::result(r).map(drop)
}

pub fn reboot_parameter_is_valid(parameter: &str) -> bool {
    ascii_is_valid(parameter) && parameter.len() <= NAME_MAX
}

/// Without a parameter the file is removed, unless `keep`.
pub fn update_reboot_parameter_and_warn(parameter: Option<&str>, keep: bool) -> Result {
    let Some(parameter) = parameter.filter(|p| !p.is_empty()) else {
        if keep {
            return Ok(());
        }
        return match nix::unistd::unlink(REBOOT_PARAM_FILE) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(crate::log_warning_errno!(
                e,
                "Failed to unlink reboot parameter file"
            )),
        };
    };

    if !reboot_parameter_is_valid(parameter) {
        crate::log_error!("Invalid reboot parameter '{parameter}'.");
        return Err(Errno::EINVAL);
    }

    let _umask = UmaskGuard::new(0o022);
    write_string_file(
        REBOOT_PARAM_FILE,
        parameter,
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC,
    )
    .map_err(|e| crate::log_warning_errno!(e, "Failed to write reboot parameter file"))
}

pub fn read_reboot_parameter() -> Result<Option<String>> {
    match read_one_line_file(REBOOT_PARAM_FILE) {
        Ok(p) => Ok(Some(p)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(crate::log_debug_errno!(
            e,
            "Failed to read {REBOOT_PARAM_FILE}"
        )),
    }
}

/// Reboots with the parameter from /run/systemd/reboot-param. A success means that there is none or
/// it did not work, and the caller has to do a plain reboot, or that this is a dry run.
pub fn reboot_with_parameter(flags: RebootFlags) -> Result {
    let level = |level| {
        if flags.contains(RebootFlags::LOG) {
            level
        } else {
            LOG_DEBUG
        }
    };

    if detect_container() == Ok(Virtualization::None) {
        let parameter = match read_one_line_file(REBOOT_PARAM_FILE) {
            Ok(p) => p,
            Err(e) => {
                if e != Errno::ENOENT {
                    crate::log_full_errno!(
                        level(LOG_WARNING),
                        e,
                        "Failed to read reboot parameter file, ignoring"
                    );
                }
                String::new()
            }
        };
        if !parameter.is_empty() {
            crate::log_full!(level(LOG_INFO), "Rebooting with argument '{parameter}'.");
            if flags.contains(RebootFlags::DRY_RUN) {
                return Ok(());
            }
            if let Err(e) = raw_reboot(libc::LINUX_REBOOT_CMD_RESTART2, Some(&parameter)) {
                crate::log_full_errno!(
                    level(LOG_WARNING),
                    e,
                    "Failed to reboot with parameter, retrying without"
                );
            }
        }
    }

    if !flags.contains(RebootFlags::FALLBACK) {
        return Ok(());
    }
    crate::log_full!(level(LOG_INFO), "Rebooting.");
    if flags.contains(RebootFlags::DRY_RUN) {
        return Ok(());
    }
    raw_reboot(libc::LINUX_REBOOT_CMD_RESTART, None)
        .map_err(|e| crate::log_full_errno!(level(LOG_ERR), e, "Failed to reboot"))
}

pub fn shall_restore_state() -> bool {
    static CACHED: AtomicU8 = AtomicU8::new(u8::MAX);
    if let cached @ 0..=1 = CACHED.load(Ordering::Relaxed) {
        return cached == 1;
    }
    let b =
        match proc_cmdline_get_bool("systemd.restore_state", ProcCmdlineFlags::TRUE_WHEN_MISSING) {
            Ok(b) => b.unwrap_or(true),
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "Failed to parse systemd.restore_state= kernel command line option, ignoring"
                );
                true
            }
        };
    CACHED.store(b.into(), Ordering::Relaxed);
    b
}

pub fn kexec_loaded() -> bool {
    match read_one_line_file("/sys/kernel/kexec_loaded") {
        Ok(s) => s.starts_with('1'),
        Err(e) => {
            if e != Errno::ENOENT {
                crate::log_debug_errno!(e, "Unable to read /sys/kernel/kexec_loaded, ignoring");
            }
            false
        }
    }
}

pub fn kexec() -> Result {
    raw_reboot(libc::LINUX_REBOOT_CMD_KEXEC, None)
        .map_err(|e| crate::log_error_errno!(e, "Failed to kexec"))
}

/// Blocks logins once the system goes down, or a bit before that. We leave the traditional
/// /etc/nologin to the administrator.
pub fn create_shutdown_run_nologin_or_warn() -> Result {
    write_string_file(
        "/run/nologin",
        "System is going down. Unprivileged users are not permitted to log in anymore. For technical details, see \
         pam_nologin(8).",
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC | WriteStringFileFlags::LABEL,
    )
    .map_err(|e| crate::log_error_errno!(e, "Failed to create /run/nologin"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_have_to_be_short_and_ascii() {
        assert!(reboot_parameter_is_valid("recovery"));
        assert!(reboot_parameter_is_valid(&"a".repeat(255)));
        assert!(!reboot_parameter_is_valid(&"a".repeat(256)));
        assert!(!reboot_parameter_is_valid("wiederherstellung-ä"));
    }
}
