//! systemd-notify: `src/notify/notify.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;
use std::time::Duration;

use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use sd_basic::env_util::{getenv, strv_env_merge};
use sd_basic::escape::cescape;
use sd_basic::fd_util::fdname_is_valid;
use sd_basic::fdset::FdSet;
use sd_basic::log::LOG_ERR;
use sd_basic::parse_util::{parse_fd, safe_atou64};
use sd_basic::pidref::{
    PidRef, pidref_acquire_pidfd_id, pidref_equal, pidref_is_set, pidref_kill, pidref_set_parent,
    pidref_set_pid, pidref_set_pidstr, pidref_set_self,
};
use sd_basic::string_util::find_line_startswith;
use sd_basic::time::now;
use sd_basic::user_util::{UserCredsFlags, get_user_creds_ids, parse_uid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno_field, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_shared::daemon_util::{sd_booted, sd_pid_notify_barrier, sd_pid_notify_with_fds};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::notify_recv::{notify_recv, notify_socket_prepare};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

/// `EXIT_EXEC`, what a service whose binary cannot be executed ends with.
const EXIT_EXEC: i32 = 203;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Notify,
    Booted,
    Fork,
}

struct Args {
    action: Action,
    ready: bool,
    reloading: bool,
    stopping: bool,
    pid: PidRef,
    status: Option<String>,
    uid: Option<libc::uid_t>,
    gid: Option<libc::gid_t>,
    no_block: bool,
    env: Vec<String>,
    /// What to execute afterwards, or the command to fork off.
    exec: Vec<OsString>,
    fds: Vec<OwnedFd>,
    fdname: Option<String>,
    quiet: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-notify"],
    abstract_: "Notify the service manager about service status updates.",
    argspec: &[
        "[VARIABLE=VALUE…]",
        "--exec [VARIABLE=VALUE…] ; -- CMDLINE…",
        "--fork -- CMDLINE…",
    ],
    man_pages: &["systemd-notify(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "ready",
        "",
        "Inform the service manager about service start-up/reload completion",
    ),
    option_long(
        "reloading",
        "",
        "Inform the service manager about configuration reloading",
    ),
    option_long(
        "stopping",
        "",
        "Inform the service manager about service shutdown",
    ),
    option_long("pid", "PID", "Set main PID of daemon").optional_arg(),
    option_long("uid", "USER", "Set user to send from"),
    option_long("status", "TEXT", "Set status text"),
    option_long(
        "booted",
        "",
        "Check if the system was booted up with systemd",
    ),
    option_long("no-block", "", "Do not wait until operation finished"),
    option_long(
        "exec",
        "",
        "Execute command line separated by ';' once done",
    ),
    option_long(
        "fd",
        "FD",
        "Pass specified file descriptor along with the message",
    ),
    option_long(
        "fdname",
        "NAME",
        "Name to assign to passed file descriptors",
    ),
    option_long(
        "fork",
        "",
        "Receive notifications from child rather than sending them",
    ),
    option("q", "quiet", "", "Do not show PID of child when forking"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The service manager if we run below one, which for `systemd --user` is not PID 1.
fn get_manager_pid() -> Option<PidRef> {
    let e = getenv("MANAGERPID")?;
    let manager = pidref_set_pidstr(&e)
        .inspect_err(|r| {
            log_warning_errno_field!(r, "$MANAGERPID is set to an invalid PID, ignoring: {e}");
        })
        .ok()?;

    if let Some(e) = getenv("MANAGERPIDFDID") {
        let id = safe_atou64(&e)
            .inspect_err(|r| {
                log_warning_errno_field!(
                    r,
                    "$MANAGERPIDFDID is not set to a valid inode number, ignoring: {e}"
                );
            })
            .ok()?;
        pidref_acquire_pidfd_id(&manager)
            .map_err(|e| log_warning_errno!(e, "Unable to acquire pidfd ID for manager"))
            .ok()?;
        if id != manager.fd_id.get() {
            log_debug!(
                "$MANAGERPIDFDID doesn't match process currently referenced by $MANAGERPID, suppressing."
            );
            return None;
        }
    }
    Some(manager)
}

/// Our parent, or ourselves if that is the service manager, which would be
/// confused by a message from itself.
fn pidref_parent_if_applicable() -> Result<PidRef> {
    let parent = pidref_set_parent()
        .map_err(|e| log_debug_errno!(e, "Failed to create reference to our parent process"))?;
    if parent.pid == 1 || get_manager_pid().is_some_and(|m| pidref_equal(&parent, &m)) {
        return pidref_set_self();
    }
    Ok(parent)
}

/// A user by name or number, who does not have to exist in the latter case.
fn get_user(name: &str) -> Result<(libc::uid_t, Option<libc::gid_t>)> {
    match get_user_creds_ids(name, UserCredsFlags::empty()) {
        Ok((_, uid, gid)) => Ok((uid, Some(gid))),
        Err(Errno::ESRCH) => parse_uid(name).map(|uid| (uid, None)),
        Err(e) => Err(e),
    }
}

/// None if there is nothing left to do.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each option, like in C's parse_argv()"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        action: Action::Notify,
        ready: false,
        reloading: false,
        stopping: false,
        pid: PidRef::NULL,
        status: None,
        uid: None,
        gid: None,
        no_block: false,
        env: Vec::new(),
        exec: Vec::new(),
        fds: Vec::new(),
        fdname: None,
        quiet: false,
    };
    let mut do_exec = false;
    let mut passed: Option<FdSet> = None;

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "ready" => args.ready = true,
            "reloading" => args.reloading = true,
            "stopping" => args.stopping = true,
            "pid" => {
                let arg = opts.optional_arg().unwrap_or("");
                args.pid = match arg {
                    "" | "auto" => pidref_parent_if_applicable(),
                    "parent" => pidref_set_parent(),
                    "self" => pidref_set_self(),
                    pid => pidref_set_pidstr(pid),
                }
                .map_err(|e| log_error_errno!(e, "Failed to refer to --pid='{arg}'"))?;
            }
            "uid" => {
                let (uid, gid) = get_user(opts.arg())
                    .map_err(|e| log_error_errno!(e, "Can't resolve user {}", opts.arg()))?;
                (args.uid, args.gid) = (Some(uid), gid.or(args.gid));
            }
            "status" => args.status = Some(opts.arg().to_string()),
            "booted" => args.action = Action::Booted,
            "no-block" => args.no_block = true,
            "exec" => do_exec = true,
            "fd" => {
                let nr = parse_fd(opts.arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse file descriptor: {}", opts.arg())
                })?;
                if passed.is_none() {
                    passed = Some(FdSet::new_fill(Some(false)).map_err(|e| {
                        log_error_errno!(e, "Failed to take possession of passed file descriptors")
                    })?);
                }
                let fd = if nr < 3 {
                    // We keep using the standard streams, hence this is a copy.
                    // SAFETY: the call takes numbers only.
                    let copy = unsafe { libc::fcntl(nr, libc::F_DUPFD_CLOEXEC, 3) };
                    let copy = Errno::result(copy)
                        .map_err(|e| log_error_errno!(e, "Failed to duplicate file descriptor"))?;
                    // SAFETY: the descriptor is new, so nobody else owns it.
                    unsafe { OwnedFd::from_raw_fd(copy) }
                } else {
                    let removed = passed.as_mut().map_or(Err(Errno::EBADF), |p| p.remove(nr));
                    removed.map_err(|e| {
                        log_error_errno!(
                            e,
                            "Specified file descriptor '{nr}' not passed or specified more than once"
                        )
                    })?
                };
                args.fds.push(fd);
            }
            "fdname" => {
                if !fdname_is_valid(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "File descriptor name invalid: {}",
                        opts.arg()
                    ));
                }
                args.fdname = Some(opts.arg().to_string());
            }
            "fork" => args.action = Action::Fork,
            "quiet" => args.quiet = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let have_env = args.ready
        || args.stopping
        || args.reloading
        || args.status.is_some()
        || pidref_is_set(&args.pid)
        || !args.fds.is_empty();
    let rest = opts.args_os();

    match args.action {
        Action::Notify => {
            if args.fdname.is_some() && args.fds.is_empty() {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "No file descriptors passed, but --fdname= used, refusing."
                ));
            }

            let mut env = rest;
            if do_exec {
                let Some(i) = rest.iter().position(|a| a == ";") else {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "If --exec is used, argument list must contain ';' separator, refusing."
                    ));
                };
                if i + 1 == rest.len() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Empty command line specified after ';' separator, refusing."
                    ));
                }
                env = &rest[..i];
                args.exec = rest[i + 1..].to_vec();
            }
            if !have_env && env.is_empty() {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "{}",
                    if do_exec {
                        "No notify message specified with --exec, refusing."
                    } else {
                        "Nothing to notify about was specified."
                    }
                ));
            }
            args.env = env
                .iter()
                .map(|e| e.to_string_lossy().into_owned())
                .collect();

            if let Some(n) = passed.as_ref().map(FdSet::len).filter(|n| *n > 0) {
                log_warning!(
                    "Warning: {n} more file descriptors passed than referenced with --fd=."
                );
            }
        }
        Action::Booted if !rest.is_empty() => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--booted takes no parameters, refusing."
            ));
        }
        Action::Fork if rest.is_empty() => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--fork requires a command to be specified, refusing."
            ));
        }
        Action::Booted | Action::Fork => args.exec = rest.to_vec(),
    }

    if have_env && args.action != Action::Notify {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--ready, --reloading, --stopping, --pid=, --status=, --fd= may not be combined with --fork or \
             --booted, refusing."
        ));
    }
    Ok(Some(args))
}

fn join(command: &[OsString]) -> String {
    command
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Only returns if it fails.
fn execvp(command: &[OsString]) -> Errno {
    let args: Vec<CString> = command
        .iter()
        .filter_map(|a| CString::new(a.as_os_str().as_bytes().to_vec()).ok())
        .collect();
    nix::unistd::execvp(&args[0], &args).unwrap_err()
}

/// Returns true once the child has said that it is ready.
fn on_notify_socket(fd: &OwnedFd, child: &PidRef) -> Result<bool> {
    loop {
        let (text, sender) = match notify_recv(fd) {
            Ok(message) => message,
            Err(Errno::EAGAIN) => return Ok(false),
            Err(e) => return Err(e),
        };
        if !pidref_equal(child, &sender) {
            log_warning!(
                "Received notification message from unexpected process {} (expected {}), ignoring.",
                sender.pid,
                child.pid
            );
            continue;
        }
        if find_line_startswith(&text, "READY=1")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('\n'))
        {
            log_debug!("Received READY=1, exiting.");
            return Ok(true);
        }
        log_debug!(
            "Received notification message without READY=1, ignoring: {}",
            cescape(&text)
        );
    }
}

/// The result of a child that is gone, None as long as it runs.
///
/// Exiting cleanly without having been ready is fine: we are no service
/// manager, but a tool to put something into the background.
fn on_child(child: &PidRef) -> Result<Option<i32>> {
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};

    match waitpid(
        nix::unistd::Pid::from_raw(child.pid),
        Some(WaitPidFlag::WNOHANG),
    )? {
        WaitStatus::Exited(_, 0) => {
            log_debug!("Child exited successfully. (But no READY=1 message was sent!)");
            Ok(Some(0))
        }
        WaitStatus::Exited(_, status) => {
            log_debug!("Child failed with exit status {status}.");
            Ok(Some(status))
        }
        WaitStatus::Signaled(_, signal, _) => {
            log_debug!(
                "Child terminated by signal {}.",
                signal.as_str().trim_start_matches("SIG")
            );
            Err(Errno::EPROTO)
        }
        _ => Ok(None),
    }
}

fn action_fork(args: &Args) -> Result<i32> {
    const FORWARD_SIGNALS: [Signal; 8] = [
        Signal::SIGHUP,
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGQUIT,
        Signal::SIGTSTP,
        Signal::SIGCONT,
        Signal::SIGUSR1,
        Signal::SIGUSR2,
    ];

    let c = join(&args.exec);
    let (notify_fd, address) = notify_socket_prepare()
        .map_err(|e| log_error_errno!(e, "Failed to prepare notify socket"))?;

    let _ = sd_basic::stdio::stdout().flush();
    // SAFETY: we have a single thread, so the child may do as it likes.
    let child = match unsafe { nix::unistd::fork() } {
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to fork child in order to execute '{c}'"
            ));
        }
        Ok(nix::unistd::ForkResult::Child) => {
            // Output of the child belongs to whoever reads its log, not to who reads our PID.
            let flags = libc::O_RDWR | libc::O_CLOEXEC;
            // SAFETY: the path is a constant string.
            let null = unsafe { libc::open(c"/dev/null".as_ptr(), flags) };
            // SAFETY: nobody owns the standard streams, and this is the child, which has its own.
            let replaced = |fd| null >= 0 && unsafe { libc::dup2(null, fd) } >= 0;
            if !replaced(0) || !replaced(1) {
                // SAFETY: ends the process at once, since the exit handlers are the parent's.
                unsafe { libc::_exit(1) };
            }
            // SAFETY: the child has only this thread.
            unsafe { std::env::set_var("NOTIFY_SOCKET", &address) };
            log_debug!("Executing: {c}");
            let e = execvp(&args.exec);
            log_error_errno!(e, "Failed to execute '{c}'");
            // SAFETY: skips the exit handlers, which are the parent's.
            unsafe { libc::_exit(EXIT_EXEC) }
        }
        Ok(nix::unistd::ForkResult::Parent { child }) => child,
    };
    let child = pidref_set_pid(child.as_raw()).unwrap_or_else(|_| PidRef::from_pid(child.as_raw()));

    if !args.quiet {
        println!("{}", child.pid);
        let _ = sd_basic::stdio::stdout().flush();
    }

    let mut mask = SigSet::empty();
    mask.add(Signal::SIGCHLD);
    mask.extend(FORWARD_SIGNALS);
    sigprocmask(SigmaskHow::SIG_BLOCK, Some(&mask), None)
        .and_then(|()| SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK))
        .map_err(|e| log_error_errno!(e, "Failed to set up signal forwarding"))
        .and_then(|signals| {
            loop {
                // A message is the more interesting news, so it comes before the child's exit.
                let child_gone = on_child(&child);
                if on_notify_socket(&notify_fd, &child)? {
                    return Ok(0);
                }
                let status =
                    child_gone.map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
                if let Some(status) = status {
                    return Ok(status);
                }
                while let Ok(Some(si)) = signals.read_signal() {
                    if si.ssi_signo != Signal::SIGCHLD as u32 {
                        let _ = pidref_kill(&child, si.ssi_signo as i32);
                    }
                }

                let mut fds = [notify_fd.as_raw_fd(), signals.as_raw_fd()].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                // SAFETY: the array is as long as we say.
                let r = Errno::result(unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) });
                if let Err(e) = r
                    && e != Errno::EINTR
                {
                    return Err(log_error_errno!(e, "Failed to run event loop"));
                }
            }
        })
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };

    if args.action == Action::Fork {
        return action_fork(&args);
    }
    if args.action == Action::Booted {
        let booted = sd_booted();
        match booted {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to determine whether we are booted with systemd, assuming we aren't"
                );
            }
            Ok(b) => log_debug!(
                "The system {} booted with systemd.",
                if b { "was" } else { "was not" }
            ),
        }
        return Ok(!booted.unwrap_or(false) as i32);
    }

    let mut our_env = Vec::new();
    if args.reloading {
        our_env.push("RELOADING=1".to_string());
        our_env.push(format!("MONOTONIC_USEC={}", now(libc::CLOCK_MONOTONIC)));
    }
    if args.ready {
        our_env.push("READY=1".to_string());
    }
    if args.stopping {
        our_env.push("STOPPING=1".to_string());
    }
    if let Some(status) = &args.status {
        our_env.push(format!("STATUS={status}"));
    }
    if pidref_is_set(&args.pid) {
        our_env.push(format!("MAINPID={}", args.pid.pid));
        match pidref_acquire_pidfd_id(&args.pid) {
            Ok(()) => our_env.push(format!("MAINPIDFDID={}", args.pid.fd_id.get())),
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Unable to acquire pidfd id of new main pid {}, ignoring",
                    args.pid.pid
                );
            }
        }
    }
    if !args.fds.is_empty() {
        our_env.push("FDSTORE=1".to_string());
        if let Some(name) = &args.fdname {
            our_env.push(format!("FDNAME={name}"));
        }
    }
    let message = strv_env_merge(&[&our_env, &args.env]).join("\n");

    // Only the real IDs change, which the credentials of the message are made
    // from. The effective ones stay, since faking takes privileges.
    if let Some(gid) = args.gid {
        // SAFETY: the call takes numbers only.
        Errno::result(unsafe { libc::setregid(gid, u32::MAX) })
            .map_err(|e| log_error_errno!(e, "Failed to change GID"))?;
    }
    if let Some(uid) = args.uid {
        // SAFETY: as above.
        Errno::result(unsafe { libc::setreuid(uid, u32::MAX) })
            .map_err(|e| log_error_errno!(e, "Failed to change UID"))?;
    }

    // Without --pid=, pretend that it was the script calling us which sent this.
    if !pidref_is_set(&args.pid)
        && let Ok(parent) = pidref_parent_if_applicable()
    {
        args.pid = parent;
    }

    let no_socket = || {
        log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "No status data could be sent: $NOTIFY_SOCKET was not set"
        )
    };
    let fds: Vec<i32> = args.fds.iter().map(|fd| fd.as_raw_fd()).collect();
    match sd_pid_notify_with_fds(args.pid.pid, &message, &fds) {
        Ok(true) => {}
        Ok(false) => return Err(no_socket()),
        Err(e @ Errno::E2BIG) => {
            return Err(log_full_errno_field!(
                LOG_ERR,
                e,
                "Too many file descriptors passed."
            ));
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to notify service manager")),
    }
    // They shall not leak into what we execute.
    args.fds.clear();

    if !args.no_block {
        match sd_pid_notify_barrier(args.pid.pid, Duration::from_secs(5)) {
            Ok(true) => {}
            Ok(false) => return Err(no_socket()),
            Err(e) => return Err(log_error_errno!(e, "Failed to invoke barrier")),
        }
    }

    if !args.exec.is_empty() {
        let e = execvp(&args.exec);
        return Err(log_error_errno_field!(
            e,
            "Failed to execute command line: {}",
            join(&args.exec)
        ));
    }

    // Messages are what the user asks for, so do not send our own exit status.
    // SAFETY: we have a single thread.
    unsafe { std::env::remove_var("NOTIFY_SOCKET") };
    Ok(0)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
