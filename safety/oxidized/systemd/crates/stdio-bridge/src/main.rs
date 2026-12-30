//! systemd-stdio-bridge: `src/stdio-bridge/stdio-bridge.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::process::ExitCode;

use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::io_util::ppoll_usec;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, program_name};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::{sd_is_socket, sd_listen_fds};
use sd_basic::time::now;
use sd_basic::{Errno, Result, log_full_errno};
use sd_bus::bus_util::{BusTransport, bus_log_connect_full};
use sd_bus::{Bus, Processed};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_shared::log_full_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, MACHINE, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const SD_LISTEN_FDS_START: RawFd = 3;

struct Args {
    /// The machine, if that is the transport.
    bus_path: Option<String>,
    transport: BusTransport,
    runtime_scope: RuntimeScope,
    quiet: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-stdio-bridge"],
    abstract_: "Forward messages between a pipe or socket and a D-Bus bus.",
    man_pages: &["systemd-stdio-bridge(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("user", "", "Connect to user bus"),
    option_long("system", "", "Connect to system bus"),
    option(
        "p",
        "bus-path",
        "PATH",
        "Path to the bus address (default: unix:path=/run/dbus/system_bus_socket)",
    ),
    MACHINE,
    option("q", "quiet", "", "Fail silently instead of logging errors"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        bus_path: None,
        transport: BusTransport::Local,
        runtime_scope: RuntimeScope::System,
        quiet: false,
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "user" => args.runtime_scope = RuntimeScope::User,
            "system" => args.runtime_scope = RuntimeScope::System,
            "bus-path" => args.bus_path = Some(opts.arg().into()),
            "machine" => {
                args.bus_path = Some(parse_machine_argument(opts.arg())?);
                args.transport = BusTransport::Machine;
            }
            "quiet" => args.quiet = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    if !opts.args().is_empty() {
        return Err(log_full_synthetic!(
            if args.quiet { LOG_DEBUG } else { LOG_ERR },
            Errno::EINVAL,
            "{} takes no arguments.",
            program_name()
        ));
    }
    Ok(Some(args))
}

fn bus_set_address(bus: &Bus, args: &Args) -> Result {
    match (&args.bus_path, args.runtime_scope) {
        (Some(machine), scope) if args.transport == BusTransport::Machine => {
            bus.set_address_machine(scope, machine)
        }
        (Some(path), _) => bus.set_address(path.clone()),
        (None, RuntimeScope::User) => bus.set_address_user(),
        (None, _) => {
            bus.set_address_system();
            Ok(())
        }
    }
}

/// Flushes and closes the connection when it goes out of scope, `sd_bus_flush_close_unref()`.
struct Connection(Bus);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.flush_close();
    }
}

fn is_unix(fd: RawFd) -> bool {
    // SAFETY: a descriptor that is not open is an error of the call, and nobody closes it meanwhile.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    sd_is_socket(fd, libc::AF_UNIX, 0, None).unwrap_or(false)
}

/// # Safety
/// Nobody else owns the descriptor, such as one that a system call just returned.
unsafe fn own(fd: RawFd) -> OwnedFd {
    // SAFETY: passed on to the caller.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Our side of the connection that the messages come from, which plays the role of the bus.
fn start_server(from: &Bus, in_fd: RawFd, out_fd: RawFd, priority: i32) -> Result<Connection> {
    let server_id = from
        .bus_id()
        .map_err(|e| log_full_errno!(priority, e, "Failed to get server ID"))?;

    let bus = Connection(Bus::new());
    let b = &bus.0;
    // SAFETY: the standard streams or a socket that was passed to us, which nothing else here uses.
    let input = unsafe { own(in_fd) };
    let r = if in_fd == out_fd {
        b.set_fd(input)
    } else {
        // SAFETY: as above.
        b.set_fds(input, unsafe { own(out_fd) })
    };
    r.map_err(|e| log_full_errno!(priority, e, "Failed to set fds"))?;
    b.set_server(server_id)
        .map_err(|e| log_full_errno!(priority, e, "Failed to set server mode"))?;
    b.negotiate_fds(is_unix(in_fd) && is_unix(out_fd))
        .map_err(|e| log_full_errno!(priority, e, "Failed to set FD negotiation"))?;
    b.set_anonymous(true)
        .map_err(|e| log_full_errno!(priority, e, "Failed to set anonymous authentication"))?;
    b.start()
        .map_err(|e| log_full_errno!(priority, e, "Failed to start bus forwarding server"))?;
    Ok(bus)
}

enum Forwarded {
    Idle,
    Progress,
    Disconnected,
}

/// Does one thing for `from`. If that is to receive a message, it goes on to the other connection as it is, unless it
/// is one of those that every connection answers itself.
fn process(from: &Bus, to: &Bus, priority: i32, name: &str) -> Result<Forwarded> {
    let r = from.process().and_then(|p| match p {
        Processed::Message(m) if from.process_builtin(&m)? => Ok(Processed::Progress),
        p => Ok(p),
    });
    match r {
        Ok(Processed::Message(m)) => {
            if m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Disconnected")) {
                return Ok(Forwarded::Disconnected);
            }
            to.send(m)
                .map_err(|e| log_full_errno!(priority, e, "Failed to send message"))?;
            Ok(Forwarded::Progress)
        }
        Ok(Processed::Progress) => Ok(Forwarded::Progress),
        Ok(Processed::Idle) => Ok(Forwarded::Idle),
        // A connection that ends is what we are waiting for.
        Err(e) if errno_is_disconnect(e) => Ok(Forwarded::Disconnected),
        Err(e) => Err(log_full_errno!(priority, e, "Failed to process {name}")),
    }
}

fn wait(a: &Bus, b: &Bus, in_fd: RawFd, out_fd: RawFd, priority: i32) -> Result {
    let fd = a
        .fd()
        .map_err(|e| log_full_errno!(priority, e, "Failed to get fd"))?;
    let events = |bus: &Bus| {
        bus.events()
            .map_err(|e| log_full_errno!(priority, e, "Failed to get events mask"))
    };
    let timeout = |bus: &Bus| {
        bus.timeout()
            .map_err(|e| log_full_errno!(priority, e, "Failed to get timeout"))
    };
    let events_a = events(a)?;
    let timeout_a = timeout(a)?;
    let events_b = events(b)?;
    let timeout_b = timeout(b)?;
    let t = timeout_a
        .min(timeout_b)
        .saturating_sub(now(libc::CLOCK_MONOTONIC));

    let pollfd = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let mut p = [
        pollfd(fd, events_a),
        pollfd(in_fd, events_b & libc::POLLIN),
        pollfd(out_fd, events_b & libc::POLLOUT),
    ];
    match ppoll_usec(&mut p, t) {
        Err(e) if !errno_is_transient(e) => Err(log_full_errno!(priority, e, "ppoll() failed")),
        _ => Ok(()),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    let priority = if args.quiet { LOG_DEBUG } else { LOG_ERR };

    let (in_fd, out_fd) = match sd_listen_fds(false) {
        Ok(0) => (libc::STDIN_FILENO, libc::STDOUT_FILENO),
        Ok(1) => (SD_LISTEN_FDS_START, SD_LISTEN_FDS_START),
        _ => {
            return Err(log_full_synthetic!(
                priority,
                Errno::EINVAL,
                "More than one file descriptor was passed."
            ));
        }
    };

    let bus = Connection(Bus::new());
    let a = &bus.0;
    bus_set_address(a, &args)
        .map_err(|e| log_full_errno!(priority, e, "Failed to set address to connect to"))?;
    a.negotiate_fds(is_unix(in_fd) && is_unix(out_fd))
        .map_err(|e| log_full_errno!(priority, e, "Failed to set FD negotiation"))?;
    a.start()
        .map_err(|e| bus_log_connect_full(priority, e, args.transport, args.runtime_scope))?;

    let server = start_server(a, in_fd, out_fd, priority)?;
    let b = &server.0;

    loop {
        match process(a, b, priority, "bus a")? {
            Forwarded::Disconnected => return Ok(0),
            Forwarded::Progress => continue,
            Forwarded::Idle => {}
        }
        match process(b, a, priority, "bus")? {
            Forwarded::Disconnected => return Ok(0),
            Forwarded::Progress => continue,
            Forwarded::Idle => {}
        }
        wait(a, b, in_fd, out_fd, priority)?;
    }
}

fn main() -> ExitCode {
    main_function(run)
}
