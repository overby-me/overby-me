//! `src/analyze/analyze-unit-gdb.c`

use std::ffi::CString;

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::unistd::execvp;
use sd_basic::env_util::secure_getenv;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::signal_util::{ignore_signals, sigterm_process_group_handler};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus_shared::bus_util::BusTransport;
use sd_shared::log_error_synthetic;

use crate::analyze::{Args, acquire_bus, get_property};

/// The name of the unit that was meant, and its main process. `what` is for the message if it is not on this machine.
pub fn get_main_pid(args: &Args, name: &str, what: &str) -> Result<(String, u32)> {
    if args.transport != BusTransport::Local {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot spawn a {what} for a remote service."
        ));
    }
    let unit =
        unit_name_mangle_with_suffix(name, Some("as unit"), UnitNameMangle::WARN, ".service")
            .map_err(|e| log_error_errno!(e, "Failed to mangle name '{name}'"))?;
    let bus = acquire_bus(args)?;
    let pid = get_property::<u32>(
        &bus,
        &unit_dbus_path_from_name(&unit),
        "org.freedesktop.systemd1.Service",
        "MainPID",
    )
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get the main PID of {unit}: {e}"))?;
    if pid == 0 {
        return Err(log_error_synthetic!(
            Errno::ESRCH,
            "Unit {unit} has no MainPID (hint: inactive?)"
        ));
    }
    Ok((unit, pid))
}

/// Becomes the program, or ends the process. For a child.
pub fn exec_or_exit(argv: &[String], failed: impl FnOnce(Errno)) -> ! {
    let argv: Vec<CString> = argv
        .iter()
        .filter_map(|a| CString::new(a.as_str()).ok())
        .collect();
    match argv.first() {
        None => failed(Errno::EINVAL),
        Some(program) => {
            let Err(e) = execvp(program, &argv);
            failed(e);
        }
    }
    // SAFETY: ends the child without running what belongs to the parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

extern "C" fn sigterm_process_group(
    signal: i32,
    info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    // SAFETY: called as a signal handler, with what the kernel passed.
    unsafe { sigterm_process_group_handler(signal, info, context) }
}

pub fn verb_unit_gdb(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let (_, pid) = get_main_pid(args, &argv[1], "debugger")?;

    let debugger = args
        .debugger
        .clone()
        .or_else(|| secure_getenv("SYSTEMD_DEBUGGER"))
        .unwrap_or_else(|| "gdb".into());
    let mut debugger_call = vec![debugger.clone()];
    match debugger.as_str() {
        "gdb" => {
            debugger_call.push(format!("--pid={pid}"));
            if let Some(root) = &args.root {
                debugger_call.extend(["-iex".into(), format!("set sysroot {root}")]);
            }
        }
        "lldb" => {
            debugger_call.push(format!("--attach-pid={pid}"));
            if let Some(root) = &args.root {
                debugger_call.extend([
                    "-O".into(),
                    format!("platform select --sysroot {root} host"),
                ]);
            }
        }
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "The debugger must be either 'gdb' or 'lldb'."
            ));
        }
    }
    debugger_call.extend(args.debugger_args.iter().cloned());

    // SIGINT is for the debugger, and it is to end with us.
    let _ = ignore_signals(&[libc::SIGINT]);
    let handler = SigHandler::SigAction(sigterm_process_group);
    // SAFETY: the handler only calls functions that are safe in signal handlers.
    let _ = unsafe {
        sigaction(
            Signal::SIGTERM,
            &SigAction::new(handler, SaFlags::SA_SIGINFO, SigSet::empty()),
        )
    };

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    match pidref_safe_fork(&format!("({debugger})"), flags)
        .map_err(|e| log_error_errno!(e, "Fork failed"))?
    {
        ForkResult::Child(_) => exec_or_exit(&debugger_call, |e| {
            log_error_errno!(e, "Failed to invoke '{debugger}'");
        }),
        ForkResult::Parent(pidref) => {
            pidref_wait_for_terminate_and_check(Some(&debugger), &pidref, WaitFlags::LOG)
        }
    }
}
