//! `src/shared/main-func.c`: what surrounds the `run()` of a program.

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use sd_basic::Result;
use sd_basic::ask_password_agent::ask_password_agent_close;
use sd_basic::log::{log_parse_proc_cmdline_item, log_setup as log_setup_basic};
use sd_basic::polkit_agent::polkit_agent_close;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse};

use crate::pager::pager_close;

/// The log target and level from the environment, and from the kernel command
/// line for what the service manager starts.
pub fn log_setup() {
    if invoked_by_systemd() || std::process::id() == 1 {
        let _ = proc_cmdline_parse(
            |key, value| {
                log_parse_proc_cmdline_item(key, value);
                Ok(())
            },
            ProcCmdlineFlags::STRIP_RD_PREFIX,
        );
    }
    log_setup_basic();
}

pub fn invoked_by_systemd() -> bool {
    std::env::var("SYSTEMD_EXEC_PID").is_ok_and(|e| e.parse() == Ok(std::process::id()))
}

fn main_prepare() -> Vec<OsString> {
    // The runtime ignores SIGPIPE, but writing to a closed pipe shall end us quietly.
    // SAFETY: nothing else runs yet.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    std::env::args_os().collect()
}

fn main_finalize(r: Result<i32>, exit_status: u8) {
    if let Err(e) = r {
        crate::daemon_util::sd_notify(&format!("ERRNO={}", e as i32));
    }
    crate::daemon_util::sd_notify(&format!("EXIT_STATUS={exit_status}"));
    let _ = std::io::stdout().flush();
    ask_password_agent_close();
    polkit_agent_close();
    pager_close();
}

fn main_with(run: fn(Vec<OsString>) -> Result<i32>, status: fn(&Result<i32>) -> u8) -> ExitCode {
    let r = run(main_prepare());
    let s = status(&r);
    main_finalize(r, s);
    ExitCode::from(s)
}

/// An error is a failure, everything else means success.
pub fn main_function(run: fn(Vec<OsString>) -> Result<i32>) -> ExitCode {
    main_with(run, |r| r.is_err() as u8)
}

/// The same, but a positive result is the exit status.
pub fn main_function_with_positive_failure(run: fn(Vec<OsString>) -> Result<i32>) -> ExitCode {
    main_with(run, |r| r.map_or(1, |r| r as u8))
}
