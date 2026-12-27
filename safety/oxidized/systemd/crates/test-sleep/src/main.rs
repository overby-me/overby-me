//! `src/test/test-sleep.c`: sleeps for a time span, by default until somebody kills it. The tests of coredump and
//! soft-reboot need a program of their own for that.

sd_basic::link_shared_library!();

use std::process::ExitCode;

use sd_basic::time::{USEC_INFINITY, parse_sec, usleep_safe};
use sd_basic::{Result, log_error_errno};
use sd_shared::main_func::main_function;

fn run(argv: Vec<std::ffi::OsString>) -> Result<i32> {
    let usec = match argv
        .into_iter()
        .nth(1)
        .map(|arg| arg.to_string_lossy().into_owned())
    {
        Some(arg) => {
            parse_sec(&arg).map_err(|e| log_error_errno!(e, "Failed to parse timespan '{arg}'"))?
        }
        None => USEC_INFINITY,
    };
    usleep_safe(usec).map_err(|e| log_error_errno!(e, "Failed to sleep"))?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
