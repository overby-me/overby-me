//! `src/analyze/analyze-unit-shell.c`

use nix::unistd::execv;
use sd_basic::config::DEFAULT_USER_SHELL;
use sd_basic::namespace_util::{NamespaceEnterFlags, NamespaceSelection, namespace_open};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork_full, pidref_wait_for_terminate_and_check,
};
use sd_basic::{Errno, Result, const_cstr, log_debug_errno, log_error_errno};

use crate::analyze::Args;
use crate::analyze_unit_gdb::{exec_or_exit, get_main_pid};

/// Becomes a login shell, or ends the process.
fn exec_shell_or_exit() -> ! {
    let shell = const_cstr!(DEFAULT_USER_SHELL);
    let others = [(c"/bin/bash", c"-bash"), (c"/bin/sh", c"-sh")];
    let others = others.into_iter().filter(|(path, _)| *path != shell);
    let mut error = Errno::ENOENT;
    for (path, arg0) in [(shell, c"-bash")].into_iter().chain(others) {
        let Err(e) = execv(path, &[arg0]);
        log_debug_errno!(
            e,
            "Failed to execute '{}', ignoring",
            path.to_string_lossy()
        );
        error = e;
    }
    log_error_errno!(
        error,
        "Failed to execute '{DEFAULT_USER_SHELL}', '/bin/bash', and '/bin/sh'"
    );
    // SAFETY: ends the child without running what belongs to the parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

pub fn verb_unit_shell(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let (unit, pid) = get_main_pid(args, &argv[1], "unit shell")?;
    let namespaces = namespace_open(pid as libc::pid_t, NamespaceSelection::all())
        .map_err(|e| log_error_errno!(e, "Failed to retrieve FDs of namespaces of {unit}"))?;

    let child = namespace_fork_full(
        "(unit-shell-ns)",
        "(unit-shell)",
        &mut [],
        ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL,
        namespaces.borrow(),
        // Where the unit has no root, as with user units or UserNamespacePath=, there still is a shell, as ourselves.
        NamespaceEnterFlags::KEEP_UID_GID_IF_ROOT_UNMAPPED,
    )
    .map_err(|e| log_error_errno!(e, "Failed to fork and enter the namespace of {unit}"))?;
    match child {
        ForkResult::Child(_) if argv.len() > 2 => exec_or_exit(&argv[2..], |e| {
            log_error_errno!(e, "Failed to execute '{}'", argv[2]);
        }),
        ForkResult::Child(_) => exec_shell_or_exit(),
        ForkResult::Parent(child) => {
            pidref_wait_for_terminate_and_check(Some("(unit-shell)"), &child, WaitFlags::LOG)
        }
    }
}
