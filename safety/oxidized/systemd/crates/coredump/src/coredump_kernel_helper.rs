//! `src/coredump/coredump-kernel-helper.c`: invoked by the kernel through `/proc/sys/kernel/core_pattern`.

use std::os::fd::{FromRawFd, OwnedFd};

use sd_basic::coredump_util::disable_coredumps;
use sd_basic::fd_util::{fd_move_above_stdio, make_null_stdio};
use sd_basic::log::{LogTarget, log_set_target_and_open};
use sd_basic::signal_util::signal_to_string;
use sd_basic::{Result, log_debug, log_error_errno, log_info, log_notice};

use crate::coredump_config::CoredumpConfig;
use crate::coredump_context::{
    CoredumpContext, coredump_context_build_iovw, coredump_context_is_journald,
    coredump_context_is_pid1, coredump_context_new, coredump_context_parse_from_argv,
};
use crate::coredump_send::{coredump_send, coredump_send_to_container};
use crate::coredump_submit::coredump_submit;

/// Logged early, so that it is not lost if the system is about to shut down.
pub fn log_process(context: &CoredumpContext) {
    log_info!(
        "Process {} ({}) of user {} terminated abnormally with signal {}/{}, processing...",
        context.pidref.pid,
        context.comm,
        context.uid,
        context.signo,
        signal_to_string(context.signo)
    );
}

pub fn coredump_kernel_helper(argv: &[String]) -> Result {
    let mut context = coredump_context_new();

    // The kernel leaves stdout and stderr closed, and files that we open must not end up there.
    // SAFETY: the kernel passed the core file as descriptor 0, make_null_stdio() opens another one there.
    context.input_fd = Some(fd_move_above_stdio(unsafe { OwnedFd::from_raw_fd(0) }));
    make_null_stdio()
        .map_err(|e| log_error_errno!(e, "Failed to connect stdin/stdout/stderr to /dev/null"))?;

    let config = CoredumpConfig::load();

    log_debug!("Processing coredump received from the kernel...");
    coredump_context_parse_from_argv(&mut context, argv.get(1..).unwrap_or_default())?;

    if !coredump_context_is_journald(&context) {
        log_set_target_and_open(LogTarget::JournalOrKmsg);
    }
    log_process(&context);

    if matches!(coredump_send_to_container(&mut context), Ok(true)) {
        return Ok(());
    }

    if coredump_context_is_pid1(&context) {
        log_notice!("Due to PID 1 having crashed coredump collection will now be turned off.");
        disable_coredumps();
    }
    if coredump_context_is_journald(&context) || coredump_context_is_pid1(&context) {
        return coredump_submit(&config, &mut context);
    }

    coredump_context_build_iovw(&mut context)?;
    coredump_send(&context)
}
