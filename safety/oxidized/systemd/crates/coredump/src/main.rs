//! `src/coredump/coredump.c`: takes core files from the kernel, stores them and logs what crashed.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
    suggested: "libdw.so.1", "libelf.so.1";
}

mod coredump_backtrace;
mod coredump_config;
mod coredump_context;
mod coredump_kernel_helper;
mod coredump_manager;
mod coredump_receive;
mod coredump_send;
mod coredump_submit;
mod coredump_vacuum;
mod coredump_worker;

use std::ffi::OsString;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::process::ExitCode;

use sd_basic::coredump_util::{SuidDumpMode, set_dumpable};
use sd_basic::log::{
    LOG_DEBUG, LogTarget, log_parse_environment, log_set_target_and_open, log_setup,
};
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::main_function;

fn run(argv: Vec<OsString>) -> Result<i32> {
    let argv: Vec<_> = argv
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mode = argv.get(1).map(String::as_str);

    // This one does not log to the kernel, may dump core itself, and does not care about descriptors that were
    // passed by accident.
    if mode == Some("--backtrace") {
        return coredump_backtrace::coredump_backtrace(&argv).map(|()| 0);
    }

    if mode == Some("--check-requirements") {
        log_setup();
        return coredump_manager::coredump_manager_check_requirements(LOG_DEBUG).map(|()| 0);
    }

    // Never enter a loop.
    let _ = set_dumpable(SuidDumpMode::Disable);

    if mode == Some("--manager") {
        return coredump_manager::coredump_manager();
    }

    // It might be journald that crashed, so do not log to it for now.
    log_parse_environment();
    log_set_target_and_open(LogTarget::Kmsg);

    match sd_listen_fds(false)
        .map_err(|e| log_error_errno!(e, "Failed to determine the number of file descriptors"))?
    {
        // Invoked by the kernel
        0 => coredump_kernel_helper::coredump_kernel_helper(&argv).map(|()| 0),
        1 => {
            // SAFETY: the service manager passed the descriptor for us to own.
            let fd = unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START) };
            coredump_receive::coredump_receive(fd.as_fd()).map(|()| 0)
        }
        _ => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Received unexpected number of file descriptors."
        )),
    }
}

fn main() -> ExitCode {
    main_function(run)
}
