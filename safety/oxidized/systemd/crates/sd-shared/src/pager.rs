//! `src/shared/pager.c`: a pager between us and the terminal.

use std::ffi::CString;
use std::io::{BufReader, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::{Mutex, PoisonError};

use nix::fcntl::OFlag;
use nix::unistd::{dup2_stderr, dup2_stdin, dup2_stdout, pipe2};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::env_util::{getenv, secure_getenv_bool, set_unset_env};
use sd_basic::fd_util::{fd_dup, safe_close, stdio_fds};
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::io_util::loop_write;
use sd_basic::locale_util::is_locale_utf8;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::pidref::{PidRef, pidref_kill, pidref_wait_for_terminate};
use sd_basic::process_util::{ForkFlags, ForkResult, is_main_thread, pidref_safe_fork};
use sd_basic::signal_util::ignore_signals;
use sd_basic::string_util::WHITESPACE;
use sd_basic::strv::strv_split;
use sd_basic::terminal_util::{columns, lines};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_full_errno,
    log_warning_errno,
};

use crate::ansi_color::terminal_is_dumb;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PagerFlags: u32 {
        const DISABLE = 1 << 0;
        const JUMP_TO_END = 1 << 1;
    }
}

struct Pager {
    pidref: PidRef,
    /// The standard streams that lead to the pager, and what they were before.
    redirected: Vec<(RawFd, Option<OwnedFd>)>,
}

static PAGER: Mutex<Option<Pager>> = Mutex::new(None);

pub fn pager_have() -> bool {
    PAGER.lock().is_ok_and(|p| p.is_some())
}

/// Whether the user is somebody else than the one the session belongs to.
fn running_with_escalated_privileges() -> bool {
    if getenv("SUDO_UID").is_some() {
        return true;
    }
    match sd_basic::cgroup_util::cg_pid_get_owner_uid(0) {
        Ok(uid) => uid != nix::unistd::geteuid().as_raw(),
        Err(e) => {
            log_debug_errno!(
                e,
                "sd_pid_get_owner_uid() failed, enabling pager secure mode"
            );
            true
        }
    }
}

/// Sets up the environment of the pager. Returns whether one from our environment is trusted, and
/// whether it has to be secure.
fn setup_environment(less_opts: &str) -> Result<(bool, bool)> {
    set_unset_env("LESS", Some(less_opts), true)
        .map_err(|e| log_error_errno!(e, "Failed to set environment variable LESS"))?;
    let less_charset =
        getenv("SYSTEMD_LESSCHARSET").or_else(|| is_locale_utf8().then(|| "utf-8".to_owned()));
    if let Some(charset) = less_charset {
        set_unset_env("LESSCHARSET", Some(&charset), true)
            .map_err(|e| log_error_errno!(e, "Failed to set environment variable LESSCHARSET"))?;
    }

    // A pager from the environment is only trusted if the user has decided about
    // the secure mode, which not every pager implements.
    let setting = secure_getenv_bool("SYSTEMD_PAGERSECURE");
    let trust_pager = setting.is_ok();
    let secure = match setting {
        Ok(b) => b,
        Err(Errno::ENXIO) => running_with_escalated_privileges(),
        Err(e) => {
            log_warning_errno!(e, "Unable to parse $SYSTEMD_PAGERSECURE, assuming true");
            true
        }
    };
    set_unset_env("LESSSECURE", secure.then_some("1"), true)
        .map_err(|e| log_error_errno!(e, "Failed to adjust environment variable LESSSECURE"))?;
    Ok((trust_pager, secure))
}

fn write_name(fd: BorrowedFd<'_>, name: &str) -> Result {
    loop_write(fd, format!("{name}\n"))
        .map_err(|e| log_error_errno!(e, "Failed to write pager name to socket"))
}

/// Only returns if it fails, with the reason.
fn execvp(args: &[&str]) -> Errno {
    let args: std::result::Result<Vec<CString>, _> =
        args.iter().map(|a| CString::new(*a)).collect();
    // Arguments come from the environment, which has no NUL.
    let Ok(args) = args else {
        return Errno::EINVAL;
    };
    let Err(e) = nix::unistd::execvp(&args[0], &args);
    e
}

/// The child: becomes a pager, or acts as one until there is no more input. Errors were logged.
fn run_pager(
    pipe: (OwnedFd, OwnedFd),
    exe_name: (OwnedFd, OwnedFd),
    pager_args: Option<&[String]>,
    less_opts: &str,
) -> Result {
    dup2_stdin(&pipe.0)
        .map_err(|e| log_error_errno!(e, "Failed to duplicate file descriptor to STDIN"))?;
    drop(pipe);
    let (trust_pager, secure) = setup_environment(less_opts)?;
    let level = |e| {
        if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_WARNING
        }
    };

    if let Some(args) = pager_args.filter(|_| trust_pager) {
        write_name(exe_name.1.as_fd(), &args[0])?;
        let e = execvp(&args.iter().map(String::as_str).collect::<Vec<_>>());
        log_full_errno!(
            level(e),
            e,
            "Failed to execute '{}', using fallback pagers",
            args[0]
        );
    }

    // "pager" is an alternative on Debian. Only less and our own implement the secure mode.
    for (pager, next) in [("pager", "less"), ("less", "more"), ("more", "(built-in)")] {
        if secure && pager != "less" {
            continue;
        }
        write_name(exe_name.1.as_fd(), pager)?;
        let e = execvp(&[pager]);
        log_full_errno!(
            level(e),
            e,
            "Failed to execute '{pager}', will try '{next}' next"
        );
    }
    write_name(exe_name.1.as_fd(), "(built-in)")?;
    // Tells the parent to start sending data.
    drop(exe_name);
    let [stdin, stdout, _] = stdio_fds();
    copy_bytes(stdin, stdout, u64::MAX, CopyFlags::empty())
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Internal pager failed"))
}

/// Whether SIGINT is not meant for the pager, as told by the name of the one that was started.
fn no_quit_on_interrupt(exe_name: OwnedFd, less_opts: &str) -> Result<bool> {
    let mut file = BufReader::new(std::fs::File::from(exe_name));
    let mut last = None;
    while let Some(line) = read_line(&mut file, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read from socket"))?
    {
        last = Some(line);
    }
    let r = last.as_deref() == Some("less") && !less_opts.contains('K');
    log_debug!(
        "Pager executable is \"{}\", options \"{less_opts}\", quit_on_interrupt: {}",
        last.as_deref().unwrap_or("(null)"),
        if r { "no" } else { "yes" }
    );
    Ok(r)
}

fn new_pipe(what: &str) -> Result<(OwnedFd, OwnedFd)> {
    pipe2(OFlag::O_CLOEXEC).map_err(|e| log_error_errno!(e, "Failed to create {what} pipe"))
}

pub fn pager_open(flags: PagerFlags) {
    // Errors were logged, and the output goes to the terminal then.
    let _ = pager_open_internal(flags);
}

fn pager_open_internal(flags: PagerFlags) -> Result {
    if flags.contains(PagerFlags::DISABLE) || pager_have() || terminal_is_dumb() {
        return Ok(());
    }
    if !is_main_thread() {
        log_error!("Pager invoked from wrong thread.");
        return Err(Errno::EPERM);
    }

    let pager_args = getenv("SYSTEMD_PAGER")
        .or_else(|| getenv("PAGER"))
        .map(|p| strv_split(&p, Some(WHITESPACE)));
    if pager_args
        .as_ref()
        .is_some_and(|a| a.is_empty() || a == &["cat"])
    {
        return Ok(());
    }

    // Before standard output is the pipe, so that we ask the terminal.
    columns();
    lines();

    let pipe = new_pipe("pager")?;
    let exe_name = new_pipe("exe_name")?;

    let mut less_opts = getenv("SYSTEMD_LESS").unwrap_or_else(|| "FRSXMK".to_owned());
    if flags.contains(PagerFlags::JUMP_TO_END) {
        less_opts.push_str(" +G");
    }

    // K quits on ctrl-c, which is what the death signal matches.
    let fork_flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGINT
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    let pidref = match pidref_safe_fork("(pager)", fork_flags)? {
        ForkResult::Child(_) => {
            let r = run_pager(pipe, exe_name, pager_args.as_deref(), &less_opts);
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(r.is_err().into()) }
        }
        ForkResult::Parent(pidref) => pidref,
    };

    // Known to pager_close() from here on, whatever fails below.
    let mut pager = PAGER.lock().unwrap_or_else(PoisonError::into_inner);
    let pager = pager.insert(Pager {
        pidref,
        redirected: Vec::new(),
    });
    let [_, stdout, stderr] = stdio_fds();
    let failed = |e| log_error_errno!(e, "Failed to duplicate pager pipe");
    let stored = fd_dup(stdout).ok();
    dup2_stdout(&pipe.1).map_err(failed)?;
    pager.redirected.push((libc::STDOUT_FILENO, stored));
    let stored = fd_dup(stderr).ok();
    dup2_stderr(&pipe.1).map_err(failed)?;
    pager.redirected.push((libc::STDERR_FILENO, stored));

    drop(exe_name.1);
    if no_quit_on_interrupt(exe_name.0, &less_opts)? {
        let _ = ignore_signals(&[libc::SIGINT]);
    }
    Ok(())
}

/// Tells the pager that there is no more output, and waits for it.
pub fn pager_close() {
    let Some(pager) = PAGER.lock().ok().and_then(|mut p| p.take()) else {
        return;
    };
    let _ = sd_basic::stdio::stdout().flush();
    for (fd, stored) in pager.redirected {
        let restored = stored.is_some_and(|s| {
            if fd == libc::STDOUT_FILENO {
                dup2_stdout(s).is_ok()
            } else {
                dup2_stderr(s).is_ok()
            }
        });
        if !restored {
            // The end of the stream is what ends the input of the pager.
            // SAFETY: one of the standard streams, and we write nothing more to them.
            unsafe { safe_close(fd) };
        }
    }
    let _ = pidref_kill(&pager.pidref, libc::SIGCONT);
    let _ = pidref_wait_for_terminate(&pager.pidref);
}

/// Has man(1) show a page, given as "name(section)" or as a name alone. With `null_stdio` nothing is shown, and the
/// result says whether man would. Whatever goes wrong in man is `EPROTO`.
pub fn show_man_page(desc: &str, null_stdio: bool) -> Result {
    let args = match desc.strip_suffix(')').and_then(|d| d.rsplit_once('(')) {
        Some((page, section)) => vec!["man", section, page],
        None => vec!["man", desc],
    };
    let mut flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG
        | ForkFlags::WAIT;
    flags.set(ForkFlags::REARRANGE_STDIO, null_stdio);
    if let ForkResult::Child(_) = pidref_safe_fork("(man)", flags)? {
        log_error_errno!(execvp(&args), "Failed to execute man");
        // SAFETY: ends the child without running what belongs to the parent.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
    Ok(())
}
