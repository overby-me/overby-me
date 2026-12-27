//! systemd-quotacheck: `src/quotacheck/quotacheck.c`

sd_basic::link_shared_library!();

use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use nix::unistd::{AccessFlags, access, execv};
use sd_basic::creds_util::read_credential_string;
use sd_basic::log::LOG_WARNING;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse, proc_cmdline_value_missing};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::{
    Errno, Result, log_debug_errno, log_full_errno_field, log_warning_errno, string_table,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

const QUOTACHECK: &str = "/usr/bin/quotacheck";

string_table! {
    enum QuotaCheckMode {
        Auto = "auto",
        Force = "force",
        Skip = "skip",
    }
}

fn parse_proc_cmdline_item(mode: &mut QuotaCheckMode, key: &str, value: Option<&str>) {
    match (key, value) {
        ("quotacheck.mode", value) => {
            if proc_cmdline_value_missing(key, value) {
                return;
            }
            let value = value.unwrap_or_default();
            match QuotaCheckMode::from_string(value) {
                Some(m) => *mode = m,
                None => {
                    log_full_errno_field!(
                        LOG_WARNING,
                        Errno::EINVAL,
                        "Invalid quotacheck.mode= value, ignoring: {value}"
                    );
                }
            }
        }
        ("forcequotacheck", None) => *mode = QuotaCheckMode::Force,
        _ => {}
    }
}

fn parse_credentials(mode: &mut QuotaCheckMode) {
    match read_credential_string("quotacheck.mode") {
        Err(e) => {
            log_debug_errno!(e, "Failed to read credential 'quotacheck.mode', ignoring");
        }
        Ok(value) => match QuotaCheckMode::from_string(&value) {
            Some(m) => *mode = m,
            None => {
                log_full_errno_field!(
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Invalid 'quotacheck.mode' credential, ignoring: {value}"
                );
            }
        },
    }
}

/// Only returns if it fails. Without a path all file systems are checked.
fn exec_quotacheck(path: Option<&OsStr>) {
    let mut argv = vec![
        OsStr::new(QUOTACHECK),
        OsStr::new(if path.is_some() { "-nug" } else { "-anug" }),
    ];
    argv.extend(path);
    let argv: std::result::Result<Vec<CString>, _> = argv
        .into_iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect();
    if let Ok(argv) = argv {
        let Err(_) = execv(&argv[0], &argv);
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    if argv.len() > 2 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program expects one or no arguments."
        ));
    }

    umask(Mode::from_bits_truncate(0o022));

    let mut mode = QuotaCheckMode::Auto;
    let parsed = proc_cmdline_parse(
        |key, value| {
            parse_proc_cmdline_item(&mut mode, key, value);
            Ok(())
        },
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    parse_credentials(&mut mode);

    match mode {
        QuotaCheckMode::Skip => return Ok(0),
        // systemd-fsck creates this when errors were corrected. Otherwise the quota is right.
        QuotaCheckMode::Auto => match access("/run/systemd/quotacheck", AccessFlags::F_OK) {
            Ok(()) => {}
            Err(Errno::ENOENT) => return Ok(0),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to check whether /run/systemd/quotacheck exists, ignoring"
                );
                return Ok(0);
            }
        },
        QuotaCheckMode::Force => {}
    }

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::WAIT
        | ForkFlags::LOG;
    if let ForkResult::Child(_) = pidref_safe_fork("(quotacheck)", flags)? {
        exec_quotacheck(argv.get(1).map(OsString::as_os_str));
        // SAFETY: the exit handlers are the parent's.
        unsafe { libc::_exit(libc::EXIT_FAILURE) }
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
