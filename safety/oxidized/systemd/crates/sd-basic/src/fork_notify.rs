//! `src/shared/fork-notify.c`: starts a program and waits until it says that it is ready.

use std::os::fd::{AsFd, AsRawFd};

use crate::build_path::invoke_callout_binary;
use crate::chase::{ChaseFlags, chase_fd};
use crate::chattr_util::{FS_NOCOW_FL, chattr_fd};
use crate::config::LIBEXECDIR;
use crate::escape::{ShellEscapeFlags, quote_command_line};
use crate::exit_status::{EXIT_EXEC, EXIT_MEMORY};
use crate::io_util::ppoll_usec;
use crate::notify_recv::notify_recv_with_fds_strv;
use crate::parse_util::safe_atoi;
use crate::path_util::{find_executable, find_executable_full};
use crate::pidref::{
    KillOnDrop, PidRef, pidref_equal, pidref_is_set, pidref_kill, pidref_wait_for_terminate_full,
};
use crate::process_util::{
    ForkFlags, ForkResult, WaitFlags, is_main_thread, pidref_safe_fork_full,
    pidref_wait_for_terminate_and_check,
};
use crate::runtime_scope::RuntimeScope;
use crate::signal_util::signal_to_string;
use crate::socket_address::setsockopt_int;
use crate::socket_util::{socket, socket_autobind};
use crate::strv::{strv_contains, strv_find_startswith};
use crate::time::USEC_INFINITY;
use crate::{Errno, Result};

fn log_child_exit(child: &PidRef) {
    // The status is only for the log: a child that is gone before it was ready failed, no matter how.
    match pidref_wait_for_terminate_full(child, USEC_INFINITY) {
        Ok(s) if s.code == libc::CLD_EXITED && s.status == 0 => {
            log_debug!("Child process {} exited successfully.", child.pid);
        }
        Ok(s) if s.code == libc::CLD_EXITED => {
            log_debug!(
                "Child process {} died with a failure exit status {}, ignoring.",
                child.pid,
                s.status
            );
        }
        Ok(s) if s.code == libc::CLD_KILLED => {
            let signal = signal_to_string(s.status);
            log_debug!(
                "Child process {} was killed by signal {signal}, ignoring.",
                child.pid
            );
        }
        Ok(s) if s.code == libc::CLD_DUMPED => {
            let signal = signal_to_string(s.status);
            log_debug!(
                "Child process {} dumped core by signal {signal}, ignoring.",
                child.pid
            );
        }
        Ok(s) => log_debug!("Got unexpected exit code {} from child, ignoring.", s.code),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to wait for child process {}, ignoring",
                child.pid
            );
        }
    }
    log_debug!(
        "Child {} died before sending notification message.",
        child.pid
    );
}

/// Returns whether the child is ready, or its error if it told one.
fn on_child_notify(fd: std::os::fd::BorrowedFd<'_>, child: &PidRef) -> Result<bool> {
    let mut msg = match notify_recv_with_fds_strv(fd) {
        Err(Errno::EAGAIN) => return Ok(false),
        r => r?,
    };
    msg.fds.close(true);

    if !pidref_equal(child, &msg.pidref) {
        log_warning!(
            "Received notification message from unexpected process {} (expected {}), ignoring.",
            msg.pidref.pid,
            child.pid
        );
        return Ok(false);
    }
    if strv_contains(&msg.tags, "READY=1") {
        return Ok(true);
    }
    if let Some(e) = strv_find_startswith(&msg.tags, "ERRNO=") {
        match safe_atoi(e) {
            Ok(error) if error > 0 => return Err(Errno::from_raw(error)),
            Ok(error) => {
                log_debug!("Received non-positive ERRNO= notification message, ignoring: {error}");
            }
            Err(r) => {
                log_debug_errno_field!(
                    r,
                    "Received invalid ERRNO= notification message, ignoring: {e}"
                );
            }
        }
    }
    Ok(false)
}

/// `child_handler` runs in the child, where only little is safe. The child is killed when the returned
/// value is dropped.
pub fn fork_notify(argv: &[String], child_handler: Option<&dyn Fn()>) -> Result<ForkNotify> {
    if !is_main_thread() {
        return Err(Errno::EPERM);
    }

    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to create notification socket"))?;
    let address = socket_autobind(fd.as_fd())
        .map_err(|e| log_debug_errno!(e, "Failed to bind notification socket"))?;
    setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
        .map_err(|e| log_debug_errno!(e, "Failed to enable SO_PASSCRED on notification socket"))?;
    if let Err(e) = setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PASSPIDFD, 1) {
        log_debug_errno!(
            e,
            "Failed to enable SO_PASSPIDFD on notification socket, ignoring"
        );
    }

    log_debug!(
        "Invoking '{}' as child.",
        quote_command_line(argv, ShellEscapeFlags::EMPTY)
    );

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::REARRANGE_STDIO;
    let child = match pidref_safe_fork_full("(fork-notify)", Some([-1, 1, 2]), &mut [], flags)? {
        ForkResult::Parent(child) => KillOnDrop {
            pidref: child,
            signal: libc::SIGKILL,
        },
        ForkResult::Child(_) => {
            if crate::env_util::set_unset_env("NOTIFY_SOCKET", Some(&address), true).is_err() {
                exit_child(EXIT_MEMORY);
            }
            if let Some(handler) = child_handler {
                handler();
            }
            let e = invoke_callout_binary(&argv[0], argv);
            log_debug_errno!(e, "Failed to invoke {}", argv[0]);
            exit_child(EXIT_EXEC);
        }
    };

    let pidfd = child.pidref.pidfd().ok_or(Errno::EOPNOTSUPP)?;
    let mut fds = [fd.as_raw_fd(), pidfd.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        match ppoll_usec(&mut fds, USEC_INFINITY) {
            Err(Errno::EINTR) => continue,
            r => r?,
        };
        // Look for messages first, it may have sent one and exited then.
        if fds[0].revents != 0 && on_child_notify(fd.as_fd(), &child.pidref)? {
            break;
        }
        if fds[0].revents == 0 && fds[1].revents != 0 {
            log_child_exit(&child.pidref);
            return Err(Errno::EPROTO);
        }
    }
    Ok(ForkNotify(child))
}

fn exit_child(status: i32) -> ! {
    // SAFETY: ends the child without running what belongs to the parent.
    unsafe { libc::_exit(status) }
}

/// `fork_notify_terminate()`: the child gets SIGTERM and is waited for when this is dropped.
pub struct ForkNotify(KillOnDrop);

impl Drop for ForkNotify {
    fn drop(&mut self) {
        let child = std::mem::take(&mut self.0.pidref);
        if !pidref_is_set(&child) {
            return;
        }
        if let Err(e) = pidref_kill(&child, libc::SIGTERM)
            && e != Errno::ESRCH
        {
            log_debug_errno!(e, "Failed to send SIGTERM to child {}, ignoring", child.pid);
        }
        let _ = pidref_wait_for_terminate_and_check(None, &child, WaitFlags::empty());
    }
}

impl ForkNotify {
    /// The same for a child that was started in another way.
    pub fn new(child: PidRef) -> Self {
        Self(KillOnDrop {
            pidref: child,
            signal: libc::SIGTERM,
        })
    }

    pub fn pidref(&self) -> &PidRef {
        &self.0.pidref
    }
}

/// Shows the logs of units from now on. `output` is an output mode of journalctl. `None` if there are
/// no units.
pub fn journal_fork(
    scope: RuntimeScope,
    units: &[String],
    output: Option<&str>,
) -> Result<Option<ForkNotify>> {
    if units.is_empty() {
        return Ok(None);
    }
    let mut argv: Vec<String> = [
        "journalctl",
        "-q",
        "--follow",
        "--no-pager",
        "--lines=0",
        "--synchronize-on-exit=yes",
    ]
    .map(Into::into)
    .into();
    let option = if scope == RuntimeScope::System {
        "--unit"
    } else {
        "--user-unit"
    };
    argv.extend(units.iter().map(|u| format!("{option}={u}")));
    argv.extend(output.map(|o| format!("--output={o}")));
    fork_notify(&argv, None).map(Some)
}

/// The limits of what systemd-journal-remote may store.
#[derive(Clone, Copy, Debug, Default)]
pub struct JournalRemoteLimits {
    pub max_use: Option<u64>,
    pub keep_free: Option<u64>,
    pub max_file_size: Option<u64>,
    pub max_files: Option<u64>,
}

/// Receives journals on an address and stores them in a file or directory.
pub fn fork_journal_remote(
    listen_address: &str,
    output: &str,
    limits: &JournalRemoteLimits,
) -> Result<ForkNotify> {
    let is_file = output.ends_with(".journal");
    let mut chase_flags = ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY;
    if is_file {
        chase_flags |= ChaseFlags::PARENT;
    }
    let fd = chase_fd(output, None, chase_flags)
        .map_err(|e| log_error_errno!(e, "Failed to create journal directory for '{output}'"))?;
    if let Err(e) = chattr_fd(fd.as_fd(), FS_NOCOW_FL, FS_NOCOW_FL) {
        log_debug_errno!(
            e,
            "Failed to set NOCOW flag on journal directory for '{output}', ignoring"
        );
    }

    let socket_activate = find_executable("systemd-socket-activate")
        .map_err(|e| log_error_errno!(e, "Failed to find systemd-socket-activate binary"))?;
    let journal_remote = match find_executable("systemd-journal-remote") {
        Err(Errno::ENOENT) => {
            let path = [LIBEXECDIR.to_owned()];
            find_executable_full("systemd-journal-remote", None, Some(&path), false).map(|(p, _)| p)
        }
        r => r,
    }
    .map_err(|e| log_error_errno!(e, "Failed to find systemd-journal-remote binary"))?;

    let mut argv = vec![
        socket_activate,
        "--listen".into(),
        listen_address.into(),
        journal_remote,
    ];
    argv.extend(
        [
            "--output",
            output,
            "--split-mode",
            if is_file { "none" } else { "host" },
        ]
        .map(Into::into),
    );
    for (option, limit) in [
        ("max-use", limits.max_use),
        ("keep-free", limits.keep_free),
        ("max-file-size", limits.max_file_size),
        ("max-files", limits.max_files),
    ] {
        argv.extend(limit.map(|l| format!("--{option}={l}")));
    }

    // The configuration of the system does not concern this instance.
    let config = || {
        if crate::env_util::set_unset_env(
            "SYSTEMD_JOURNAL_REMOTE_CONFIG_FILE",
            Some("/dev/null"),
            true,
        )
        .is_err()
        {
            exit_child(EXIT_MEMORY);
        }
    };
    fork_notify(&argv, Some(&config))
}
