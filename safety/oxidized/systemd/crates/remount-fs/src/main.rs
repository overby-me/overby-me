//! systemd-remount-fs: `src/remount-fs/remount-fs.c`. The root file system, /usr/ and the API file systems are mounted
//! before anybody looks at /etc/fstab, so its options are applied to them afterwards.

sd_basic::link_shared_library!();

use std::collections::HashMap;
use std::ffi::{CString, OsString};
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use nix::unistd::execv;
use sd_basic::env_util::getenv_bool;
use sd_basic::exit_status::{ExitClean, is_clean_exit};
use sd_basic::fstab_util::fstab_enabled;
use sd_basic::libmount_util::libmount_parse_fstab;
use sd_basic::mount_setup::mount_point_is_api;
use sd_basic::path_util::path_equal;
use sd_basic::pidref::waitid_status;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::signal_util::signal_to_string;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_warning_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

const MOUNT_PATH: &str = "/usr/bin/mount";

/// The mounts that are being changed, by the process that does it.
type Pids = HashMap<libc::pid_t, String>;

fn exec_mount(path: &str, force_rw: bool) -> Errno {
    let options = if force_rw { "remount,rw" } else { "remount" };
    let argv: std::result::Result<Vec<CString>, _> = [MOUNT_PATH, path, "-o", options]
        .into_iter()
        .map(CString::new)
        .collect();
    let Ok(argv) = argv else {
        return Errno::EINVAL;
    };
    match execv(&argv[0], &argv) {
        Err(e) => e,
        Ok(never) => match never {},
    }
}

fn do_remount(path: &str, force_rw: bool, pids: &mut Pids) -> Result {
    log_debug!("Remounting {path}...");
    let name = if force_rw {
        "(remount-rw)"
    } else {
        "(remount)"
    };
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    match pidref_safe_fork(name, flags)? {
        ForkResult::Child(_) => {
            let e = exec_mount(path, force_rw);
            log_error_errno!(e, "Failed to execute {MOUNT_PATH}");
            // SAFETY: the exit handlers are the parent's.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
        ForkResult::Parent(pidref) => {
            pids.insert(pidref.pid, path.to_owned());
            Ok(())
        }
    }
}

/// Returns whether fstab mentions the root file system.
fn remount_by_fstab(pids: &mut Pids) -> Result<bool> {
    if !fstab_enabled() {
        return Ok(false);
    }
    let table = match libmount_parse_fstab() {
        Err(Errno::ENOENT) => return Ok(false),
        table => table.map_err(|e| log_error_errno!(e, "Failed to parse fstab"))?,
    };
    let mut has_root = false;
    for fs in &table {
        if path_equal(&fs.target, "/") {
            has_root = true;
        } else if !path_equal(&fs.target, "/usr") && !mount_point_is_api(&fs.target) {
            continue;
        }
        do_remount(&fs.target, false, pids)?;
    }
    Ok(has_root)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    if argv.len() > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }

    umask(Mode::from_bits_truncate(0o022));

    let mut pids = Pids::new();
    if !remount_by_fstab(&mut pids)? {
        // systemd-gpt-auto-generator sets this. A line in /etc/fstab takes precedence.
        match getenv_bool("SYSTEMD_REMOUNT_ROOT_RW") {
            Ok(true) => do_remount("/", true, &mut pids)?,
            Ok(false) | Err(Errno::ENXIO) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to parse $SYSTEMD_REMOUNT_ROOT_RW, ignoring");
            }
        }
    }

    let mut r = Ok(0);
    while !pids.is_empty() {
        let status = match waitid_status(libc::P_ALL, 0, 0) {
            Err(Errno::EINTR) => continue,
            status => status.map_err(|e| log_error_errno!(e, "waitid() failed"))?,
        };
        let Some(status) = status else { continue };
        let Some(path) = pids.remove(&status.pid) else {
            continue;
        };
        if is_clean_exit(status.code, status.status, ExitClean::Command, None) {
            continue;
        }
        if status.code == libc::CLD_EXITED {
            log_error!(
                "{MOUNT_PATH} for {path} exited with exit status {}.",
                status.status
            );
        } else {
            log_error!(
                "{MOUNT_PATH} for {path} terminated by signal {}.",
                signal_to_string(status.status)
            );
        }
        r = Err(Errno::ENOEXEC);
    }
    r
}

fn main() -> ExitCode {
    main_function(run)
}
