//! `src/nspawn/nspawn-stub-pid1.c`: an init process for payloads that are none.

use nix::sys::signal::Signal;
use nix::unistd::{ForkResult, fork, setsid};
use sd_basic::argv_util::rename_process;
use sd_basic::constants::DEFAULT_TIMEOUT_USEC;
use sd_basic::exit_status::EXIT_EXCEPTION;
use sd_basic::fd_util::close_all_fds;
use sd_basic::id128::Id128;
use sd_basic::log::{log_close, log_open};
use sd_basic::process_util::{kill_and_sigcont, prctl_with_address};
use sd_basic::signal_util::{reset_all_signal_handlers, sigset_add_many};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, now};
use sd_basic::{Errno, Result, log_error_errno, log_warning, log_warning_errno};

const PR_SET_MM: i32 = 35;
const PR_SET_MM_ENV_START: u64 = 10;
const PR_SET_MM_ENV_END: u64 = 11;

/// What /proc/self/environ shows from now on.
fn reset_environ(new_environment: &'static [u8]) -> Result {
    let range = new_environment.as_ptr_range();
    for (what, address) in [
        (PR_SET_MM_ENV_START, range.start),
        (PR_SET_MM_ENV_END, range.end),
    ] {
        // SAFETY: the kernel only remembers the address, and what is there stays.
        unsafe { prctl_with_address(PR_SET_MM, what, address as u64, 0, 0)? };
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Reboot,
    Poweroff,
}

fn empty_sigset() -> libc::sigset_t {
    // SAFETY: plain old data, for which zeroes are valid.
    let mut ss = unsafe { std::mem::zeroed() };
    // SAFETY: the pointer is to a sigset_t.
    unsafe { libc::sigemptyset(&raw mut ss) };
    ss
}

/// Forks, and returns in the child, which is process 2. Process 1 stays here, reaps all processes and
/// understands a couple of standard signals.
pub fn stub_pid1(uuid: Id128) -> Result {
    let mut oldmask = empty_sigset();
    let mut fullmask = empty_sigset();
    // SAFETY: the pointer is to a sigset_t.
    unsafe { libc::sigfillset(&raw mut fullmask) };
    // SAFETY: both pointers are to initialized sets.
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, &raw const fullmask, &raw mut oldmask) };

    // SAFETY: there is only this thread.
    let pid =
        match unsafe { fork() }.map_err(|e| log_error_errno!(e, "Failed to fork child pid"))? {
            ForkResult::Child => {
                // SAFETY: the set was filled in above.
                unsafe {
                    libc::sigprocmask(libc::SIG_SETMASK, &raw const oldmask, std::ptr::null_mut())
                };
                setsid().map_err(|e| {
                    log_error_errno!(e, "Failed to become session leader in payload process")
                })?;
                return Ok(());
            }
            ForkResult::Parent { child } => child.as_raw(),
        };

    let r = run_pid1(uuid, pid);
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(r.unwrap_or(libc::EXIT_FAILURE)) }
}

fn run_pid1(uuid: Id128, pid: libc::pid_t) -> Result<i32> {
    let _ = reset_all_signal_handlers();

    log_close();
    // SAFETY: this process goes on from here with nothing of its parent's, and does not return from its functions.
    let _ = unsafe { close_all_fds(&[]) };
    let _ = log_open();

    // SAFETY: no argument.
    match Errno::result(unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCNOTTY) }) {
        Ok(_) => log_warning!(
            "Expected TIOCNOTTY to fail, but it succeeded in init stub process, ignoring."
        ),
        Err(Errno::ENOTTY) => {}
        Err(e) => {
            log_warning_errno!(
                e,
                "Unexpected error from TIOCNOTTY ioctl in init stub process, ignoring"
            );
        }
    }

    // The container must not see the environment of the host, and its clients look for $container and
    // $container_uuid in /proc/1/environ.
    let new_environment = format!("container=systemd-nspawn\0container_uuid={uuid}\0");
    let _ = reset_environ(new_environment.leak().as_bytes());
    let _ = rename_process("(sd-stubinit)");

    // SIGTERM (reexecute), SIGHUP (reload) and all others are ignored.
    let rtmin = libc::SIGRTMIN();
    let (halt, poweroff, reboot, kexec) = (3, 4, 5, 6);
    let is_poweroff = |s| [halt, poweroff, halt + 10, poweroff + 10].contains(&(s - rtmin));
    let mut waitmask = empty_sigset();
    sigset_add_many(
        &mut waitmask,
        &[
            libc::SIGCHLD,
            libc::SIGINT,
            rtmin + halt,
            rtmin + poweroff,
            rtmin + reboot,
            rtmin + kexec,
            rtmin + halt + 10,
            rtmin + poweroff + 10,
            rtmin + reboot + 10,
            rtmin + kexec + 10,
        ],
    )?;

    let mut state = State::Running;
    let mut quit_usec = USEC_INFINITY;
    loop {
        // SAFETY: plain old data, which the kernel fills in.
        let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        Errno::result(unsafe {
            libc::waitid(libc::P_ALL, 0, &raw mut si, libc::WEXITED | libc::WNOHANG)
        })
        .map_err(|e| log_error_errno!(e, "Failed to reap children"))?;
        // SAFETY: waitid() sets it, or leaves the zero there.
        let si_pid = unsafe { si.si_pid() };

        let current_usec = now(libc::CLOCK_MONOTONIC);
        if si_pid == pid || current_usec >= quit_usec {
            match state {
                State::Reboot => {
                    // SAFETY: no pointers. This only returns if it fails.
                    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
                    return Err(log_error_errno!(Errno::last(), "Failed to reboot"));
                }
                State::Poweroff => {
                    // SAFETY: as above. If this fails a normal exit has to do.
                    unsafe { libc::reboot(libc::RB_POWER_OFF) };
                }
                State::Running => {}
            }
            return Ok(if si_pid == pid && si.si_code == libc::CLD_EXITED {
                // SAFETY: valid for SIGCHLD.
                unsafe { si.si_status() }
            } else {
                EXIT_EXCEPTION
            });
        }
        if si_pid != 0 {
            continue;
        }

        let timeout = if quit_usec == USEC_INFINITY {
            None
        } else {
            let left = quit_usec - current_usec;
            Some(libc::timespec {
                tv_sec: (left / USEC_PER_SEC) as i64,
                tv_nsec: (left % USEC_PER_SEC * 1000) as i64,
            })
        };
        let timeout = timeout
            .as_ref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: set and timeout outlive the call.
        match Errno::result(unsafe {
            libc::sigtimedwait(&raw const waitmask, &raw mut si, timeout)
        }) {
            Ok(_) => {}
            Err(Errno::EINTR | Errno::EAGAIN) => continue,
            Err(e) => return Err(log_error_errno!(e, "Failed to wait for signal")),
        }

        if si.si_signo == libc::SIGCHLD || state != State::Running {
            continue;
        }
        state = if is_poweroff(si.si_signo) {
            State::Poweroff
        } else {
            State::Reboot
        };

        // Shells ignore SIGTERM, but react to SIGHUP. In this order, since for services that handle
        // both SIGHUP tends to mean something else.
        if kill_and_sigcont(pid, libc::SIGTERM) != Err(Errno::ESRCH) {
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), Signal::SIGHUP);
        }

        quit_usec = now(libc::CLOCK_MONOTONIC) + DEFAULT_TIMEOUT_USEC;
    }
}
