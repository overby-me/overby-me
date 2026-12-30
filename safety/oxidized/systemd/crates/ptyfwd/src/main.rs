//! systemd-pty-forward: `src/ptyfwd/ptyfwd-tool.c`

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::OFlag;
use nix::unistd::execvp;
use sd_basic::log::LOG_DEBUG;
use sd_basic::pidref::{PidRef, pidref_kill, pidref_wait_for_terminate};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::terminal_util::{openpt_allocate, pty_open_peer, terminal_new_session};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_full_errno_field, log_info};
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_event::{EventLoop, HasEventLoop, PRIORITY_IMPORTANT};
use sd_shared::event_util::{HasExit, event_exit, event_forward_signals, event_loop};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, OptionParserMode, VERSION, option, option_long};
use sd_shared::parse_argument::parse_background_argument;
use sd_shared::ptyfwd::{
    HasPtyForward, PTY_FORWARD_SIGNALS, PtyForward, PtyForwardFlags, pty_forward_free,
    pty_forward_new, pty_forward_on_exit, shall_set_terminal_title,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-pty-forward"],
        abstract_: "Run command with a custom terminal background color or title.",
        argspec: &["COMMAND…"],
        man_pages: &["systemd-pty-forward(1)"],
        ..CommandDescription::EMPTY
    })],
    options: &[
        HELP,
        VERSION,
        option(
            "q",
            "quiet",
            "",
            "Suppress information messages during runtime",
        ),
        option_long("read-only", "", "Do not accept any user input on stdin"),
        option_long("background", "COLOR", "Set ANSI color for background"),
        option_long("title", "TITLE", "Set terminal title"),
        INTROSPECT_CLI,
    ],
};

#[derive(Default)]
struct Args {
    quiet: bool,
    read_only: bool,
    background: String,
    title: String,
    command: Vec<OsString>,
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        match c {
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "quiet" => args.quiet = true,
            "read-only" => args.read_only = true,
            "background" => args.background = parse_background_argument(opts.arg())?,
            "title" => args.title = opts.arg().to_owned(),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => return CLI.command_print_help(None).map(|_| None),
        }
    }
    args.command = opts.args_os().to_vec();
    if args.command.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected command line, refusing."
        ));
    }
    Ok(Some(args))
}

struct Context {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    forward: Option<PtyForward>,
}

impl HasEventLoop for Context {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Context {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }

    fn on_exit(&mut self) {
        pty_forward_on_exit(self);
    }
}

impl HasPtyForward for Context {
    fn pty_forward(&mut self) -> &mut Option<PtyForward> {
        &mut self.forward
    }

    fn pty_forward_hangup(&mut self, r: Result) -> Result {
        match r {
            Ok(()) => Ok(()),
            Err(e @ Errno::ECANCELED) => {
                log_full_errno_field!(LOG_DEBUG, e, "PTY forwarder disconnected.");
                event_exit(self, libc::EXIT_SUCCESS);
                Ok(())
            }
            Err(e) => {
                event_exit(self, libc::EXIT_FAILURE);
                Err(log_error_errno!(e, "Error on PTY forwarding logic"))
            }
        }
    }
}

/// The child does not outlive this.
struct OwnedChild {
    pidref: PidRef,
    waited: Rc<std::cell::Cell<bool>>,
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.waited.get() {
            return;
        }
        if let Err(e) = pidref_kill(&self.pidref, libc::SIGKILL)
            && e != Errno::ESRCH
        {
            log_debug_errno!(e, "Failed to kill process {}, ignoring", self.pidref.pid);
        }
        let _ = pidref_wait_for_terminate(&self.pidref);
    }
}

/// Runs in the child, with the pty as its standard streams.
fn exec_command(command: &[OsString]) -> Errno {
    if let Err(e) = terminal_new_session() {
        return log_error_errno!(e, "Failed to create new session");
    }
    let argv: std::result::Result<Vec<CString>, _> =
        command.iter().map(|a| CString::new(a.as_bytes())).collect();
    let Ok(argv) = argv else {
        return Errno::EINVAL;
    };
    let Err(e) = execvp(&argv[0], &argv);
    log_error_errno!(e, "Failed to execute {}", command[0].display())
}

/// The descriptor of the pty is closed in the parent, for the end of the child to be noticed.
fn fork_command(command: &[OsString], peer: OwnedFd) -> Result<PidRef> {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::REARRANGE_STDIO;
    let fd = peer.as_raw_fd();
    match pidref_safe_fork_full("(sd-ptyfwd)", Some([fd; 3]), &mut [], flags)
        .map_err(|e| log_error_errno!(e, "Failed to fork child"))?
    {
        ForkResult::Child(_) => {
            exec_command(command);
            // SAFETY: the exit handlers are the parent's.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
        ForkResult::Parent(pidref) => {
            drop(peer);
            Ok(pidref)
        }
    }
}

/// Starts the command and returns its exit status, or 0 if the user ended the forwarding.
fn forward_command(c: &mut Context, command: &[OsString], peer: OwnedFd) -> Result<i32> {
    let child = OwnedChild {
        pidref: fork_command(command, peer)?,
        waited: Rc::default(),
    };
    let waited = Rc::clone(&child.waited);
    let on_exit = move |c: &mut Context, _: &PidRef, status: ChildStatus| {
        waited.set(true);
        // As shells do it for signals.
        let offset = if status.code == libc::CLD_EXITED {
            0
        } else {
            128
        };
        event_exit(c, status.status + offset);
    };
    let source = add_child(c, child.pidref.clone(), Rc::new(on_exit))
        .map_err(|e| log_error_errno!(e, "Failed to add child event source"))?;
    // Before the signals, which are not to be sent to a child that is gone.
    c.event
        .set_priority(source, PRIORITY_IMPORTANT)
        .map_err(|e| log_error_errno!(e, "Failed to set child event source priority"))?;
    event_forward_signals(&mut c.event, &child.pidref, &PTY_FORWARD_SIGNALS)
        .map_err(|e| log_error_errno!(e, "Failed to set up signal forwarding"))?;
    event_loop(c)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let event = EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get event loop"))?;
    let mut c = Context {
        event,
        exit_code: None,
        forward: None,
    };

    let noctty = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let (pty, _) = openpt_allocate(noctty | OFlag::O_NONBLOCK)
        .map_err(|e| log_error_errno!(e, "Failed to acquire pseudo tty"))?;
    let peer = pty_open_peer(pty.as_fd(), noctty)
        .map_err(|e| log_error_errno!(e, "Failed to open pty peer"))?;

    if !args.quiet {
        log_info!("Press ^] three times within 1s to disconnect TTY.");
    }

    let flags = if args.read_only {
        PtyForwardFlags::READ_ONLY
    } else {
        PtyForwardFlags::empty()
    };
    // SAFETY: `forward` is dropped below, before the master.
    unsafe { pty_forward_new(&mut c, pty.as_raw_fd(), flags) }
        .map_err(|e| log_error_errno!(e, "Failed to create PTY forwarder"))?;
    if let Some(forward) = &mut c.forward {
        if !args.background.is_empty() {
            forward.set_background_color(Some(&args.background));
        }
        if shall_set_terminal_title() && !args.title.is_empty() {
            forward
                .set_title(Some(&args.title))
                .map_err(|e| log_error_errno!(e, "Failed to set title"))?;
        }
    }

    let r = forward_command(&mut c, &args.command, peer);
    pty_forward_free(&mut c);
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
