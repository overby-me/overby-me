//! `src/coredump/coredumpctl-debugger.c`

use sd_basic::stdio::stdout;
use std::ffi::CString;
use std::io::Write;

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::unistd::execvp;
use sd_basic::log::log_open;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::signal_util::{default_signals, ignore_signals, sigterm_process_group_handler};
use sd_basic::{Errno, Result, log_error_errno};
use sd_journal::sd_journal::sd_journal_get_data;
use sd_shared::log_error_synthetic;

use crate::Args;
use crate::coredumpctl_core::acquire_core;
use crate::coredumpctl_info::print_entry;
use crate::coredumpctl_journal::{acquire_journal, focus};
use crate::coredumpctl_util::{resolve_filename, retrieve};

fn run_debugger(debugger_call: &[String]) -> Result<i32> {
    let argv: Vec<_> = debugger_call
        .iter()
        .map(|a| CString::new(a.as_str()).ok())
        .collect::<Option<_>>()
        .ok_or(Errno::EINVAL)?;
    let name = &debugger_call[0];

    let child = pidref_safe_fork(
        &format!("({name})"),
        ForkFlags::RESET_SIGNALS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::RLIMIT_NOFILE_SAFE
            | ForkFlags::LOG
            | ForkFlags::FLUSH_STDIO,
    )?;
    match child {
        ForkResult::Child(_) => {
            let Err(e) = execvp(&argv[0], &argv);
            let _ = log_open();
            log_error_errno!(e, "Failed to invoke {name}");
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
        ForkResult::Parent(pidref) => {
            pidref_wait_for_terminate_and_check(Some(name), &pidref, WaitFlags::LOG_ABNORMAL)
        }
    }
}

pub fn verb_run_debug(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let debugger = args
        .debugger
        .clone()
        .or_else(|| std::env::var("SYSTEMD_DEBUGGER").ok())
        .unwrap_or_else(|| "gdb".to_owned());
    let mut debugger_call = vec![debugger.clone()];
    debugger_call.extend(args.debugger_args.iter().cloned());

    if args.field.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Option --field/-F only makes sense with list"
        ));
    }
    let mut j = acquire_journal(args, argv.get(1..).unwrap_or_default())?;
    focus(&mut j)?;

    if !args.quiet {
        let _ = print_entry(args, &mut stdout(), &mut j, false, None);
        let _ = writeln!(stdout());
    }

    let data = sd_journal_get_data(&mut j, "COREDUMP_EXE")
        .map_err(|e| log_error_errno!(e, "Failed to retrieve COREDUMP_EXE field"))?;
    let exe = retrieve(&data, "COREDUMP_EXE").unwrap_or_default();
    if exe.ends_with(" (deleted)") {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Binary already deleted."
        ));
    }
    if !exe.starts_with('/') {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Binary is not an absolute path."
        ));
    }
    let exe = resolve_filename(args.root.as_deref(), &exe)?;

    let core = acquire_core(args, &mut j, None)?.ok_or(Errno::ENOENT)?;
    debugger_call.extend([exe, "-c".to_owned(), core.path().to_owned()]);

    if let Some(root) = &args.root {
        match debugger.as_str() {
            "gdb" => debugger_call.extend(["-iex".to_owned(), format!("set sysroot {root}")]),
            "lldb" => debugger_call.extend([
                "-O".to_owned(),
                format!("platform select --sysroot {root} host"),
            ]),
            _ => {}
        }
    }

    // Ctrl+C is for the debugger, and it is to end with us.
    let _ = ignore_signals(&[libc::SIGINT]);
    let handler = SigHandler::SigAction(sigterm_process_group);
    // SAFETY: the handler only calls functions that are safe in signal handlers.
    let _ = unsafe {
        sigaction(
            Signal::SIGTERM,
            &SigAction::new(handler, SaFlags::SA_SIGINFO, SigSet::empty()),
        )
    };
    let r = run_debugger(&debugger_call);
    let _ = default_signals(&[libc::SIGINT, libc::SIGTERM]);
    r
}

extern "C" fn sigterm_process_group(
    signal: i32,
    info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    // SAFETY: called as a signal handler, with what the kernel passed.
    unsafe { sigterm_process_group_handler(signal, info, context) }
}
