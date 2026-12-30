//! systemd-socket-activate: `src/socket-activate/socket-activate.c`

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::ExitCode;

use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::env_util::{strv_env_replace, strv_env_replace_passthrough};
use sd_basic::errno::errno_is_accept_again;
use sd_basic::escape::cescape;
use sd_basic::fd_util::{close_all_fds, fd_cloexec, fdname_is_valid, rearrange_stdio};
use sd_basic::log::{
    LOG_DEBUG, log_close, log_open, log_set_open_when_needed, log_settle_target, program_name,
};
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::sd_daemon::sd_listen_fds;
use sd_basic::signal_util::{signalfd_new, sigprocmask_many};
use sd_basic::socket_address::{getpeername_pretty, getsockname_pretty};
use sd_basic::socket_netlink::make_socket_fd;
use sd_basic::strv::strv_split;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_warning};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, OptionParserMode, VERSION, option, option_long,
};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const SD_LISTEN_FDS_START: RawFd = 3;

struct Args {
    listen: Vec<String>,
    accept: bool,
    socket_type: i32,
    setenv: Vec<String>,
    /// None if there was no --fdname=.
    fdnames: Option<Vec<String>>,
    inetd: bool,
    now: bool,
    command: Vec<OsString>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-socket-activate"],
    abstract_: "Listen on sockets and launch child on connection.",
    argspec: &["COMMAND…"],
    footer: "Note: file descriptors from sd_listen_fds() will be passed through.",
    man_pages: &["systemd-socket-activate(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("l", "listen", "ADDR", "Listen for raw connections at ADDR"),
    option(
        "d",
        "datagram",
        "",
        "Listen on datagram instead of stream socket",
    ),
    option_long(
        "seqpacket",
        "",
        "Listen on SOCK_SEQPACKET instead of stream socket",
    ),
    option(
        "a",
        "accept",
        "",
        "Spawn separate child for each connection",
    ),
    option(
        "E",
        "setenv",
        "NAME[=VALUE]",
        "Pass an environment variable to children",
    ),
    option_long("environment", "NAME[=VALUE]", ""),
    option_long(
        "fdname",
        "NAME[:NAME...]",
        "Specify names for file descriptors",
    ),
    option_long("inetd", "", "Enable inetd file descriptor passing protocol"),
    option_long(
        "now",
        "",
        "Start instantly instead of waiting for connection",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        listen: Vec::new(),
        accept: false,
        socket_type: libc::SOCK_STREAM,
        setenv: Vec::new(),
        fdnames: None,
        inetd: false,
        now: false,
        command: Vec::new(),
    };
    let invalid = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));

    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "listen" => args.listen.push(opts.arg().into()),
            "datagram" => {
                if args.socket_type == libc::SOCK_SEQPACKET {
                    return invalid("--datagram may not be combined with --seqpacket.");
                }
                args.socket_type = libc::SOCK_DGRAM;
            }
            "seqpacket" => {
                if args.socket_type == libc::SOCK_DGRAM {
                    return invalid("--seqpacket may not be combined with --datagram.");
                }
                args.socket_type = libc::SOCK_SEQPACKET;
            }
            "accept" => args.accept = true,
            "setenv" | "environment" => {
                strv_env_replace_passthrough(&mut args.setenv, opts.arg()).map_err(|e| {
                    log_error_errno!(e, "Cannot assign environment variable {}", opts.arg())
                })?;
            }
            "fdname" => {
                let mut names = strv_split(opts.arg(), Some(":"));
                for name in names.iter().filter(|n| !fdname_is_valid(n)) {
                    log_warning!("File descriptor name \"{}\" is not valid.", cescape(name));
                }
                if names.is_empty() {
                    names.push(String::new());
                }
                args.fdnames.get_or_insert_default().extend(names);
            }
            "inetd" => args.inetd = true,
            "now" => args.now = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.command = opts.args_os().to_vec();

    if args.command.is_empty() {
        return invalid(&format!(
            "{}: command to execute is missing.",
            program_name()
        ));
    }
    if args.socket_type == libc::SOCK_DGRAM && args.accept {
        return invalid(
            "Datagram sockets do not accept connections. The --datagram and --accept options may not be combined.",
        );
    }
    if args.accept && args.now {
        return invalid("--now cannot be used in conjunction with --accept.");
    }
    if args.fdnames.is_some() && args.inetd {
        log_warning!("--fdname= has no effect with --inetd present.");
    }
    Ok(Some(args))
}

/// # Safety
/// The descriptor stays open for as long as the result is used.
unsafe fn borrow<'a>(fd: RawFd) -> BorrowedFd<'a> {
    // SAFETY: passed on to the caller.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// The sockets are descriptors of their own from 3 on, as the protocol wants it. Returns how many
/// there are, and what to wait on unless the command is started right away.
#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts the numbers of the descriptors, too: with others the command gets the wrong ones"
)]
fn open_sockets(args: &Args) -> Result<(RawFd, Option<Epoll>)> {
    let n = sd_listen_fds(true).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to read listening file descriptors from environment"
        )
    })?;
    if n > 0 {
        log_info!("Received {n} descriptors via the environment.");
        for fd in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + n {
            // SAFETY: passed to us, and open until we execute something or exit.
            fd_cloexec(unsafe { borrow(fd) }, args.accept)?;
        }
    }
    let mut count = n;

    if !args.listen.is_empty() {
        // Whatever else is open, by us for logging or by others, would be in the way.
        let except: Vec<RawFd> = (SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + n).collect();
        log_close();
        log_set_open_when_needed(true);
        log_settle_target();
        // SAFETY: we have opened nothing but the log so far, which is closed.
        unsafe { close_all_fds(&except) }
            .map_err(|e| log_error_errno!(e, "Failed to close all file descriptors"))?;

        let flags = if args.accept { libc::SOCK_CLOEXEC } else { 0 };
        for address in &args.listen {
            let fd = make_socket_fd(LOG_DEBUG, address, args.socket_type, flags)
                .map_err(|e| log_error_errno!(e, "Failed to open '{address}'"))?;
            assert_eq!(
                fd.into_raw_fd(),
                SD_LISTEN_FDS_START + count,
                "the sockets have to follow each other"
            );
            count += 1;
        }

        let _ = log_open();
        log_set_open_when_needed(false);
    }

    if count > 1 && !args.accept && args.inetd {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--inetd only supported with a single file descriptor, or with --accept."
        ));
    }
    if let Some(names) = args.fdnames.as_ref().filter(|_| !args.inetd) {
        if !args.accept && names.len() != count as usize {
            log_warning!(
                "The number of fd names is different from the number of fds: {} vs {count}",
                names.len()
            );
        }
        if args.accept && names.len() > 1 {
            log_warning!("More than one fd name specified with --accept.");
        }
    }

    let epoll = if args.now {
        None
    } else {
        Some(
            Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
                .map_err(|e| log_error_errno!(e, "Failed to create epoll object"))?,
        )
    };
    for fd in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + count {
        // SAFETY: passed to us or opened above, and open until we execute something or exit.
        let socket = unsafe { borrow(fd) };
        let name = getsockname_pretty(socket).unwrap_or_else(|_| "n/a".into());
        log_info!("Listening on {name} as {fd}.");
        if let Some(epoll) = &epoll {
            epoll
                .add(socket, EpollEvent::new(EpollFlags::EPOLLIN, fd as u64))
                .map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to add event on epoll fd:{} for fd:{fd}",
                        epoll.0.as_raw_fd()
                    )
                })?;
        }
    }
    Ok((count, epoll))
}

fn join(command: &[OsString]) -> String {
    command
        .iter()
        .map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Only returns if it fails.
fn exec_process(args: &Args, start_fd: RawFd, n_fds: usize) -> Errno {
    let mut envp: Vec<String> = Vec::new();
    for var in ["TERM", "COLORTERM", "NO_COLOR", "PATH", "USER", "HOME"] {
        let entry = std::env::vars_os()
            .map(|(name, value)| format!("{}={}", name.to_string_lossy(), value.to_string_lossy()));
        envp.extend(entry.into_iter().find(|e| e.starts_with(var)));
    }

    if args.inetd {
        // SAFETY: as below.
        let r = unsafe { rearrange_stdio(start_fd, start_fd, libc::STDERR_FILENO) };
        if let Err(e) = r {
            return log_error_errno!(e, "Failed to move fd to stdin+stdout");
        }
    } else {
        if start_fd != SD_LISTEN_FDS_START {
            // SAFETY: we are about to be replaced, so whoever had this descriptor does not use it any more.
            let r = Errno::result(unsafe { libc::dup2(start_fd, SD_LISTEN_FDS_START) });
            if let Err(e) = r {
                return log_error_errno!(e, "Failed to dup connection");
            }
            // SAFETY: as above.
            unsafe { libc::close(start_fd) };
        }
        envp.push(format!("LISTEN_FDS={n_fds}"));
        envp.push(format!("LISTEN_PID={}", std::process::id()));
        if let Ok(id) = pidfd_get_inode_id_self_cached() {
            envp.push(format!("LISTEN_PIDFDID={id}"));
        }
        if let Some(names) = &args.fdnames {
            let mut names = names.clone();
            if let [name] = names.as_slice() {
                names = vec![name.clone(); n_fds];
            }
            envp.push(format!("LISTEN_FDNAMES={}", names.join(":")));
        }
    }
    for s in &args.setenv {
        if let Err(e) = strv_env_replace(&mut envp, s) {
            return e;
        }
    }

    let joined = join(&args.command);
    log_info!("Executing: {joined}");
    let argv: Vec<CString> = args
        .command
        .iter()
        .filter_map(|a| CString::new(a.as_bytes().to_vec()).ok())
        .collect();
    let envp: Vec<CString> = envp
        .into_iter()
        .filter_map(|e| CString::new(OsString::from(e).into_vec()).ok())
        .collect();
    let e = nix::unistd::execvpe(&argv[0], &argv, &envp).unwrap_err();
    log_error_errno!(e, "Failed to execute '{joined}'")
}

fn fork_and_exec_process(args: &Args, fd: &OwnedFd) -> Result {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    match pidref_safe_fork("(activate)", flags)? {
        ForkResult::Child(_) => {
            exec_process(args, fd.as_raw_fd(), 1);
            // SAFETY: skips the exit handlers, which are the parent's.
            unsafe { libc::_exit(1) }
        }
        ForkResult::Parent(child) => {
            log_info!("Spawned '{}' as PID {}.", join(&args.command), child.pid);
            Ok(())
        }
    }
}

fn do_accept(args: &Args, fd: RawFd) -> Result {
    let accepted = match nix::sys::socket::accept(fd) {
        // SAFETY: the descriptor is new, so nobody else owns it.
        Ok(accepted) => unsafe { OwnedFd::from_raw_fd(accepted) },
        Err(e) if errno_is_accept_again(e) => return Ok(()),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to accept connection on fd:{fd}"
            ));
        }
    };
    let or_na = |name: Result<String>| name.unwrap_or_else(|_| "n/a".into());
    log_info!(
        "Connection from {} to {}",
        or_na(getpeername_pretty(accepted.as_fd(), true)),
        or_na(getsockname_pretty(accepted.as_fd()))
    );
    fork_and_exec_process(args, &accepted)
}

/// What upstream does in a signal handler, where it is not safe to log.
fn reap_children(signals: &OwnedFd) {
    let mut buffer = [0u8; size_of::<libc::signalfd_siginfo>()];
    while nix::unistd::read(signals, &mut buffer).is_ok() {}
    loop {
        let (pid, status) = match waitid(Id::All, WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG) {
            Ok(WaitStatus::Exited(pid, status)) => (pid, status),
            Ok(WaitStatus::Signaled(pid, signal, _)) => (pid, signal as i32),
            Ok(_) | Err(Errno::ECHILD) => return,
            Err(e) => {
                log_error_errno!(e, "Failed to reap children");
                return;
            }
        };
        log_info!("Child {pid} died with code {status}");
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let (n, epoll) = open_sockets(&args)?;
    if n == 0 {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "No sockets to listen on specified or passed in."
        ));
    }

    let mut signals = None;
    if args.accept
        && let Some(epoll) = &epoll
    {
        let fd = sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGCHLD])
            .and_then(|_| signalfd_new(&[libc::SIGCHLD], libc::SFD_NONBLOCK | libc::SFD_CLOEXEC))
            .and_then(|fd| {
                epoll.add(
                    &fd,
                    EpollEvent::new(EpollFlags::EPOLLIN, fd.as_raw_fd() as u64),
                )?;
                Ok(fd)
            })
            .map_err(|e| log_error_errno!(e, "Failed to install SIGCHLD handler"))?;
        signals = Some(fd);
    }

    // Now all sockets are open.
    let _notify = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);

    loop {
        let mut fd = SD_LISTEN_FDS_START;
        if let Some(epoll) = &epoll {
            let mut events = [EpollEvent::empty()];
            match epoll.wait(&mut events, EpollTimeout::NONE) {
                Ok(_) => fd = events[0].data() as RawFd,
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(log_error_errno!(e, "epoll_wait() failed")),
            }
            if let Some(signals) = signals.as_ref().filter(|s| s.as_raw_fd() == fd) {
                reap_children(signals);
                continue;
            }
            log_info!("Communication attempt on fd {fd}.");
        }
        if !args.accept {
            return Err(exec_process(&args, SD_LISTEN_FDS_START, n as usize));
        }
        do_accept(&args, fd)?;
    }
}

fn main() -> ExitCode {
    main_function(run)
}
