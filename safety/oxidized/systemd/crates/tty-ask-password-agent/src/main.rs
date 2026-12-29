//! systemd-tty-ask-password-agent: `src/tty-ask-password-agent/tty-ask-password-agent.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::{CString, OsString};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use nix::dir::Type;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, lstat, umask};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use nix::unistd::{AccessFlags, access};
use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, acquire_user_ask_password_directory,
    ask_password_plymouth, ask_password_tty,
};
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigParseStringFlags, config_item_perf_lookup, config_parse,
    config_parse_bool, config_parse_pid, config_parse_string, config_parse_uint64,
};
use sd_basic::config::SYSTEMD_TTY_ASK_PASSWORD_AGENT_BINARY_PATH;
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::env_util::secure_getenv;
use sd_basic::exit_status::{ExitClean, is_clean_exit};
use sd_basic::inotify_util::{inotify_add_watch_and_warn, inotify_init1};
use sd_basic::io_util::{flush_fd, ppoll_usec};
use sd_basic::log::program_name;
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::mkdir::{mkdir_p_label, mkdir_parents_label};
use sd_basic::path_util::{path_is_absolute, path_join};
use sd_basic::process_util::{ForkFlags, ForkResult, pid_is_alive, pidref_safe_fork};
use sd_basic::signal_util::{signalfd_new, sigprocmask, sigset_new};
use sd_basic::terminal_util::{
    AcquireTerminalFlags, TerminalResetFlags, acquire_terminal, get_ctty_devnr,
    get_kernel_consoles, release_terminal, terminal_detach_session,
    terminal_reset_defensive_locked,
};
use sd_basic::time::{USEC_INFINITY, Usec, now};
use sd_basic::wall::wall;
use sd_basic::{
    Errno, Result, config_items, log_debug, log_debug_errno, log_error, log_error_errno, log_info,
    log_warning, log_warning_errno,
};
use sd_shared::daemon_util::sd_notify;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const DIRECTORY: &str = "/run/systemd/ask-password";
const BINARY_PATH: &str = SYSTEMD_TTY_ASK_PASSWORD_AGENT_BINARY_PATH;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    List,
    Query,
    Watch,
    Wall,
}

struct Args {
    action: Action,
    plymouth: bool,
    console: bool,
    device: Option<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-tty-ask-password-agent"],
    abstract_: "Process system password requests.",
    man_pages: &["systemd-tty-ask-password-agent(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("list", "", "Show pending password requests"),
    option_long("query", "", "Process pending password requests"),
    option_long("watch", "", "Continuously process password requests"),
    option_long("wall", "", "Continuously forward password requests to wall"),
    option_long(
        "plymouth",
        "",
        "Ask question with Plymouth instead of on TTY",
    ),
    option_long(
        "console",
        "DEVICE",
        "Ask question on /dev/console (or DEVICE if specified) instead of the current TTY",
    )
    .optional_arg(),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        action: Action::Query,
        plymouth: false,
        console: false,
        device: None,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "list" => args.action = Action::List,
            "query" => args.action = Action::Query,
            "watch" => args.action = Action::Watch,
            "wall" => args.action = Action::Wall,
            "plymouth" => args.plymouth = true,
            "console" => {
                args.console = true;
                match opts.optional_arg() {
                    None => {}
                    Some("") => {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Empty console device path is not allowed."
                        ));
                    }
                    Some(device) => args.device = Some(device.into()),
                }
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{} takes no arguments.",
            program_name()
        ));
    }
    if (args.plymouth || args.console) && !matches!(args.action, Action::Query | Action::Watch) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Options --query and --watch conflict."
        ));
    }
    if args.plymouth && args.console {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Options --plymouth and --console conflict."
        ));
    }
    Ok(Some(args))
}

fn send_passwords(socket_name: &str, passwords: &Passwords) -> Result {
    use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockType, UnixAddr, sendto, socket};

    let address = UnixAddr::new(socket_name)?;
    let mut packet = vec![b'+'];
    // So that no copy is left behind while it grows.
    packet.reserve_exact(passwords.iter().map(|p| p.len() + 1).sum());
    for p in passwords.iter() {
        packet.extend_from_slice(p.as_bytes());
        packet.push(0);
    }

    let r = socket(
        AddressFamily::Unix,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(|e| log_debug_errno!(e, "socket()"))
    .and_then(|fd| {
        sendto(fd.as_raw_fd(), &packet, &address, MsgFlags::MSG_NOSIGNAL)
            .map_err(|e| log_debug_errno!(e, "sendto()"))
    });
    explicit_bzero_safe(&mut packet);
    r.map(drop)
}

/// The pipe by which an agent keeps messages off the terminal it is asking on.
fn wall_block_path(devnr: libc::dev_t) -> String {
    format!(
        "/run/systemd/ask-password-block/{}:{}",
        libc::major(devnr),
        libc::minor(devnr)
    )
}

/// Opening a pipe for writing without blocking only works if somebody reads from it. If that process
/// dies, no matter how, the terminal is not blocked any more.
fn wall_tty_match(path: &str, _is_local: bool) -> bool {
    assert!(path_is_absolute(path), "'{path}' has to be absolute");
    let st = match lstat(path) {
        Ok(st) => st,
        Err(e) => {
            log_debug_errno!(e, "Failed to stat TTY '{path}', not restricting wall");
            return true;
        }
    };
    if st.st_mode & libc::S_IFMT != libc::S_IFCHR {
        log_debug!("TTY '{path}' is not a character device, not restricting wall.");
        return true;
    }
    let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    match open(wall_block_path(st.st_rdev).as_str(), flags, Mode::empty()) {
        Ok(_) => false,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to open the wall pipe for TTY '{path}', not restricting wall"
            );
            true
        }
    }
}

fn wall_tty_block() -> Result<OwnedFd> {
    let devnr = match get_ctty_devnr(0) {
        Ok(devnr) => devnr,
        Err(Errno::ENXIO) => return Err(Errno::ENOTTY),
        Err(e) => return Err(log_error_errno!(e, "Failed to get controlling TTY")),
    };
    let p = wall_block_path(devnr);
    let _ = mkdir_parents_label(&p, 0o700);
    let _ = nix::unistd::mkfifo(p.as_str(), Mode::from_bits_truncate(0o600));
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    open(p.as_str(), flags, Mode::empty()).map_err(|e| log_debug_errno!(e, "Failed to open {p}"))
}

fn agent_ask_password_tty(
    args: &Args,
    message: Option<&str>,
    until: Usec,
    flags: AskPasswordFlags,
    flag_file: &str,
) -> Result<Passwords> {
    let con = args.device.as_deref().unwrap_or("/dev/console");
    let mut tty = None;
    if args.console {
        let flags = AcquireTerminalFlags::WAIT | AcquireTerminalFlags::WATCH_SIGTERM;
        let fd = acquire_terminal(con, flags, USEC_INFINITY)
            .map_err(|e| log_error_errno!(e, "Failed to acquire {con}"))?;
        let _ = terminal_reset_defensive_locked(fd.as_fd(), TerminalResetFlags::SWITCH_TO_TEXT);
        log_info!("Starting password query on {con}.");
        tty = Some(fd);
    }

    let req = AskPasswordRequest {
        tty_fd: tty.as_ref().map(|fd| fd.as_fd()),
        message,
        flag_file: Some(flag_file),
        until,
        ..Default::default()
    };
    let r = ask_password_tty(&req, flags);

    if tty.take().is_some() {
        let _ = release_terminal();
        if r.is_ok() {
            log_info!("Password query on {con} finished successfully.");
        }
    }
    r
}

#[derive(Default)]
struct Question {
    socket_name: Option<String>,
    not_after: u64,
    message: Option<String>,
    pid: libc::pid_t,
    accept_cached: bool,
    echo: bool,
    silent: bool,
}

config_items! {
    fn question_lookup(q: &mut Question) {
        "Ask.Socket": config_parse_string, ConfigParseStringFlags::SAFE.bits() => q.socket_name;
        "Ask.NotAfter": config_parse_uint64 => q.not_after;
        "Ask.Message": config_parse_string => q.message;
        "Ask.PID": config_parse_pid => q.pid;
        "Ask.AcceptCached": config_parse_bool => q.accept_cached;
        "Ask.Echo": config_parse_bool => q.echo;
        "Ask.Silent": config_parse_bool => q.silent;
    }
}

fn process_one_password_file(args: &Args, filename: &str, f: File) -> Result {
    let mut q = Question::default();
    config_parse(
        None,
        filename,
        Some(f),
        Some(&["Ask"]),
        &config_item_perf_lookup(question_lookup),
        ConfigParseFlags::RELAXED | ConfigParseFlags::WARN,
        &mut q,
    )?;
    let Some(socket_name) = &q.socket_name else {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Invalid password file {filename}"
        ));
    };

    // Too late, or the one who asked is gone.
    if q.not_after > 0 && now(libc::CLOCK_MONOTONIC) > q.not_after {
        return Ok(());
    }
    if q.pid > 0 && pid_is_alive(q.pid) != Ok(true) {
        return Ok(());
    }

    let message = q.message.as_deref();
    let shown = message.unwrap_or("n/a");
    match args.action {
        Action::List => println!("'{shown}' (PID {})", q.pid),
        Action::Wall => {
            let msg = format!(
                "Password entry required for '{shown}' (PID {}).\r\n\
                 Please enter password with the systemd-tty-ask-password-agent tool.",
                q.pid
            );
            let _ = wall(&msg, None, None, Some(&mut wall_tty_match));
        }
        Action::Query | Action::Watch => {
            if access(socket_name.as_str(), AccessFlags::W_OK).is_err() {
                if args.action == Action::Query {
                    log_info!(
                        "Not querying '{shown}' (PID {}), lacking privileges.",
                        q.pid
                    );
                }
                return Ok(());
            }

            let mut flags = AskPasswordFlags::empty();
            flags.set(AskPasswordFlags::ACCEPT_CACHED, q.accept_cached);
            flags.set(AskPasswordFlags::CONSOLE_COLOR, args.console);
            flags.set(AskPasswordFlags::ECHO, q.echo);
            flags.set(AskPasswordFlags::SILENT, q.silent);

            // For debugging
            let r = if let Some(e) = secure_getenv("SYSTEMD_ASK_PASSWORD_AGENT_PASSWORD") {
                Ok(vec![e].into())
            } else if args.plymouth {
                let req = AskPasswordRequest {
                    message,
                    flag_file: Some(filename),
                    until: q.not_after,
                    ..Default::default()
                };
                ask_password_plymouth(&req, flags)
            } else {
                agent_ask_password_tty(args, message, q.not_after, flags, filename)
            };
            let passwords = match r {
                Ok(passwords) => passwords,
                // Somebody else answered, or nobody waits any more.
                Err(Errno::ETIME | Errno::ENOENT) => return Ok(()),
                Err(e) => return Err(log_error_errno!(e, "Failed to query password")),
            };
            send_passwords(socket_name, &passwords)
                .map_err(|e| log_error_errno!(e, "Failed to send"))?;
        }
    }
    Ok(())
}

fn process_password_files(args: &Args, path: &str) -> Result {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = match nix::dir::Dir::open(path, flags, Mode::empty()) {
        Ok(d) => d,
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to open '{path}'")),
    };
    let entries: Vec<_> = d
        .iter()
        .collect::<nix::Result<_>>()
        .map_err(|e| log_error_errno!(e, "Failed to read directory '{path}'"))?;

    let mut ret = Ok(());
    for de in entries {
        let name = de.file_name().to_string_lossy();
        if !matches!(de.file_type(), Some(Type::File) | None) || !name.starts_with("ask.") {
            continue;
        }
        let p = path_join(&[path, &name]);
        match openat(
            &d,
            &*name,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(fd) => ret = ret.and(process_one_password_file(args, &p, File::from(fd))),
            Err(e) => {
                log_warning_errno!(e, "Failed to open '{p}', ignoring");
            }
        }
    }
    ret
}

fn process_and_watch_password_files(args: &Args, watch: bool) -> Result {
    let _tty_block_fd = wall_tty_block();

    let _ = mkdir_p_label(DIRECTORY, 0o755);
    let user_directory = acquire_user_ask_password_directory()
        .map_err(|e| log_error_errno!(e, "Failed to determine per-user password directory"))?;
    if let Some(d) = &user_directory {
        let _ = mkdir_p_label(d, 0o755);
    }

    sigprocmask(libc::SIG_SETMASK, Some(&sigset_new(&[libc::SIGTERM])?))?;

    let mut fds = None;
    if watch {
        let signal_fd = signalfd_new(&[libc::SIGTERM], libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)
            .map_err(|e| log_error_errno!(e, "Failed to allocate signal file descriptor"))?;
        let notify = inotify_init1(libc::IN_CLOEXEC)
            .map_err(|e| log_error_errno!(e, "Failed to allocate directory watch"))?;
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_ONLYDIR;
        inotify_add_watch_and_warn(notify.as_fd(), DIRECTORY, mask)?;
        if let Some(d) = &user_directory {
            inotify_add_watch_and_warn(notify.as_fd(), d, mask)?;
        }
        fds = Some((signal_fd, notify));
    }

    let _notify = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);

    loop {
        let mut timeout = USEC_INFINITY;
        let mut r = process_password_files(args, DIRECTORY);
        if let Some(d) = &user_directory {
            r = r.and(process_password_files(args, d));
        }
        match r {
            // A question was skipped, about which there will be no event.
            Err(Errno::ECANCELED) => timeout = 0,
            Err(e) => {
                log_warning_errno!(e, "Failed to process password, ignoring");
            }
            Ok(()) => {}
        }

        let Some((signal_fd, notify)) = &fds else {
            return Ok(());
        };
        let mut pollfd = [signal_fd.as_raw_fd(), notify.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        match ppoll_usec(&mut pollfd, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e),
        }
        if pollfd[1].revents != 0 {
            let _ = flush_fd(notify.as_fd());
        }
        if pollfd[0].revents != 0 {
            return Ok(());
        }
    }
}

extern "C" fn nop_signal_handler(_: libc::c_int) {}

fn ask_on_this_console(tty: &str, argv: &[OsString]) -> Result<libc::pid_t> {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, sigaction};

    let nop = SigAction::new(
        SigHandler::Handler(nop_signal_handler),
        SaFlags::SA_NOCLDSTOP,
        SigSet::empty(),
    );
    let default = SigAction::new(SigHandler::SigDfl, SaFlags::SA_RESTART, SigSet::empty());
    // SAFETY: the handler does nothing, so it cannot do anything a handler must not do.
    unsafe { sigaction(Signal::SIGCHLD, &nop) }?;
    // SAFETY: this only restores the default action.
    unsafe { sigaction(Signal::SIGHUP, &default) }?;
    let mask: SigSet = [Signal::SIGHUP, Signal::SIGCHLD].into_iter().collect();
    nix::sys::signal::sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&mask), None)?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::KEEP_NOTIFY_SOCKET | ForkFlags::LOG;
    match pidref_safe_fork("(sd-passwd)", flags)? {
        ForkResult::Parent(child) => Ok(child.pid),
        ForkResult::Child(_) => {
            let args: Vec<CString> = argv
                .iter()
                .map(|a| {
                    if a == "--console" {
                        OsString::from(format!("--console={tty}"))
                    } else {
                        a.clone()
                    }
                })
                .filter_map(|a| CString::new(a.as_bytes().to_vec()).ok())
                .collect();
            let path = CString::new(BINARY_PATH).unwrap_or_default();
            // SAFETY: the call takes numbers only.
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGHUP, 0, 0, 0) };
            let _ = nix::unistd::execv(&path, &args);
            // SAFETY: ends the process at once, since the exit handlers are the parent's.
            unsafe { libc::_exit(1) }
        }
    }
}

/// Waits for any child, returns its PID, and how it ended as `si_code` and `si_status`. None if
/// there is nothing to wait for with `WNOHANG`.
fn wait_any(options: WaitPidFlag) -> Result<Option<(libc::pid_t, i32, i32)>> {
    Ok(match waitid(Id::All, WaitPidFlag::WEXITED | options)? {
        WaitStatus::Exited(pid, status) => Some((pid.as_raw(), libc::CLD_EXITED, status)),
        WaitStatus::Signaled(pid, signal, dumped) => {
            let code = if dumped {
                libc::CLD_DUMPED
            } else {
                libc::CLD_KILLED
            };
            Some((pid.as_raw(), code, signal as i32))
        }
        _ => None,
    })
}

/// The others are not needed any more. Those that do not go in time are killed.
fn terminate_agents(mut pids: Vec<libc::pid_t>) -> Result {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    for pid in &pids {
        let _ = kill(Pid::from_raw(*pid), Signal::SIGTERM);
    }
    let set = sigset_new(&[libc::SIGCHLD])?;
    while !pids.is_empty() {
        match wait_any(WaitPidFlag::WNOHANG) {
            Err(Errno::EINTR) => continue,
            Ok(Some((pid, ..))) => {
                pids.retain(|p| *p != pid);
                continue;
            }
            _ => {}
        }
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 50_000_000,
        };
        // SAFETY: both structures outlive the call.
        let r = Errno::result(unsafe {
            libc::sigtimedwait(&raw const set, std::ptr::null_mut(), &raw const timeout)
        });
        if let Err(e) = r {
            if e != Errno::EAGAIN {
                log_error_errno!(e, "sigtimedwait() failed");
            }
            break;
        }
    }
    for pid in pids {
        log_warning!("Failed to terminate child {pid}, killing it");
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
    Ok(())
}

/// With more than one console an agent asks on each, since each needs a session and a controlling
/// terminal of its own. The first one that gets an answer ends all. None if that was it, or the only
/// console there is.
fn ask_on_consoles(argv: &[OsString]) -> Result<Option<String>> {
    let (consoles, _) = get_kernel_consoles()
        .map_err(|e| log_error_errno!(e, "Failed to determine devices of /dev/console"))?;
    if consoles.len() <= 1 {
        return Ok(Some(
            consoles
                .into_iter()
                .next()
                .unwrap_or_else(|| "/dev/console".into()),
        ));
    }

    // Any of them may tell when it is ready. That it is stopping is just as true for us then.
    sd_notify("NOTIFYACCESS=all");

    let mut pids = consoles
        .iter()
        .map(|tty| ask_on_this_console(tty, argv))
        .collect::<Result<Vec<_>>>()?;
    let (pid, code, status) = loop {
        match wait_any(WaitPidFlag::empty()) {
            Ok(Some(child)) => break child,
            Ok(None) | Err(Errno::EINTR) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to wait for console ask-password agent"
                ));
            }
        }
    };
    if !is_clean_exit(code, status, ExitClean::Daemon, None) {
        log_error!("Password agent failed with: {status}");
    }
    pids.retain(|p| *p != pid);
    terminate_agents(pids)?;
    Ok(None)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let Some(mut args) = parse_argv(argv.clone())? else {
        return Ok(0);
    };
    if args.console && args.device.is_none() {
        args.device = ask_on_consoles(&argv)?;
        if args.device.is_none() {
            return Ok(0);
        }
    }
    if args.device.is_some() {
        // To get a controlling terminal, we have to be the leader of a session without one.
        terminal_detach_session();
    }

    let watch = !matches!(args.action, Action::Query | Action::List);
    process_and_watch_password_files(&args, watch).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
