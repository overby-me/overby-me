//! systemd-socket-proxyd: `src/socket-proxy/socket-proxyd.c`

sd_basic::link_shared_library!();

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::sys::socket::{SockFlag, accept4};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::errno::errno_is_accept_again;
use sd_basic::fd_util::fd_nonblock;
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::io_util::loop_write_full;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::parse_util::safe_atou;
use sd_basic::rlimit_util::rlimit_nofile_bump;
use sd_basic::sd_daemon::{sd_is_socket, sd_listen_fds};
use sd_basic::socket_util::{
    Sockaddr, connect, getpeername, getpeername_pretty, getsockname, getsockopt_int,
    sockaddr_in_addr, sockaddr_port, sockaddr_un_set_path, socket,
};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_sec};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_warning,
    log_warning_errno,
};
use sd_daemon_shared::sd_resolve::{ResolveHints, ResolveReply, gai_strerror, resolve_getaddrinfo};
use sd_event::{Enabled, EventLoop, HasEventLoop, SourceId};
use sd_shared::event_util::{HasExit, event_exit, event_loop, event_set_watchdog};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::socket_forward::SocketForward;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const SD_LISTEN_FDS_START: RawFd = 3;

const PROXY_V1_TIMEOUT: Usec = 10 * USEC_PER_SEC;

struct Args {
    connections_max: u32,
    remote_host: String,
    exit_idle_time: Usec,
    /// The only version there is, `--proxy-protocol=v1`.
    proxy_protocol_v1: bool,
}

struct Connection {
    server_fd: Option<OwnedFd>,
    client_fd: Option<OwnedFd>,
    connect_event_source: Option<SourceId>,
    forward: Option<SocketForward<Context>>,
    resolve_query: Option<SourceId>,
}

struct Context {
    args: Args,
    event: EventLoop<Context>,
    exit_code: Option<i32>,
    idle_time: Option<SourceId>,
    connections: BTreeMap<u64, Connection>,
    next_connection: u64,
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
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-socket-proxyd"],
    abstract_: "Bidirectionally proxy local sockets to another (possibly remote) socket.",
    argspec: &["HOST:PORT", "SOCKET"],
    footer: "See systemd.time(7) for the --exit-idle-time= time span format.",
    man_pages: &["systemd-socket-proxyd(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "c",
        "connections-max",
        "NUMBER",
        "Set the maximum number of connections to be accepted",
    ),
    option_long(
        "exit-idle-time",
        "TIME",
        "Exit when without a connection for this duration",
    ),
    option_long("proxy-protocol", "v1", "Enable PROXY protocol: v1"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn send_proxy_protocol_v1_header(server_fd: BorrowedFd<'_>) -> Option<String> {
    match sd_is_socket(server_fd, libc::AF_UNSPEC, libc::SOCK_STREAM, Some(false)) {
        Ok(true) => {}
        Ok(false) => {
            log_warning!(
                "Only TCP is supported by the PROXY protocol, reporting fallback proxy data 'UNKNOWN'."
            );
            return None;
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to issue SO_TYPE, reporting fallback proxy data 'UNKNOWN'"
            );
            return None;
        }
    }

    let local_sa = getsockname(server_fd)
        .inspect_err(|e| {
            log_warning_errno!(
                *e,
                "Failed to get local address (getsockname), reporting fallback proxy data 'UNKNOWN'"
            );
        })
        .ok()?;
    let remote_sa = getpeername(server_fd)
        .inspect_err(|e| {
            log_warning_errno!(
                *e,
                "Failed to get remote address (getpeername), reporting fallback proxy data 'UNKNOWN'"
            );
        })
        .ok()?;

    let proto = match remote_sa {
        Sockaddr::Inet(_) => "TCP4",
        Sockaddr::Inet6(_) => "TCP6",
        _ => {
            log_warning!(
                "Only TCP over IPv4 and IPv6 are supported, reporting fallback proxy data 'UNKNOWN'."
            );
            return None;
        }
    };
    let address = |sa| sockaddr_in_addr(sa).map(in_addr_to_string);
    let port = |sa| sockaddr_port(sa).ok();
    Some(format!(
        "PROXY {proto} {} {} {} {}\r\n",
        address(&remote_sa)?,
        address(&local_sa)?,
        port(&remote_sa)?,
        port(&local_sa)?
    ))
}

/// Tells the server who the client is. Whether that is known or not, the server can decide what to do about it.
fn send_proxy_protocol_v1(c: &Connection) -> Result {
    let (Some(server_fd), Some(client_fd)) = (&c.server_fd, &c.client_fd) else {
        return Err(Errno::EBADF);
    };
    let header = send_proxy_protocol_v1_header(server_fd.as_fd());
    loop_write_full(
        client_fd.as_fd(),
        header.as_deref().unwrap_or("PROXY UNKNOWN\r\n").as_bytes(),
        PROXY_V1_TIMEOUT,
    )
    .map_err(|e| log_error_errno!(e, "Failed to write to backend host"))
}

fn idle_time_cb(m: &mut Context) {
    if m.connections.is_empty() {
        event_exit(m, 0);
    } else {
        log_warning!("Idle timer fired even though there are connections, ignoring");
    }
}

impl Context {
    fn new(args: Args) -> Result<Self> {
        Ok(Self {
            args,
            event: EventLoop::new()?,
            exit_code: None,
            idle_time: None,
            connections: BTreeMap::new(),
            next_connection: 0,
        })
    }

    fn reset_timer(&mut self) {
        if self.args.exit_idle_time == USEC_INFINITY || !self.connections.is_empty() {
            return;
        }
        let r = match self.idle_time {
            Some(id) => self
                .event
                .set_time_relative(id, self.args.exit_idle_time)
                .and_then(|()| self.event.set_enabled(id, Enabled::OneShot)),
            None => self
                .event
                .add_time_relative(
                    libc::CLOCK_MONOTONIC,
                    self.args.exit_idle_time,
                    0,
                    Rc::new(|m, _, _| {
                        idle_time_cb(m);
                        Ok(())
                    }),
                )
                .map(|id| {
                    self.event.set_description(id, "idle-timer");
                    self.idle_time = Some(id);
                }),
        };
        if let Err(e) = r {
            log_warning_errno!(e, "Failed to reset idle timer, ignoring");
        }
    }

    fn connection_free(&mut self, id: u64) {
        let Some(mut c) = self.connections.remove(&id) else {
            return;
        };
        self.event.drop_source(&mut c.connect_event_source);
        if let Some(forward) = c.forward.take() {
            forward.free(&mut self.event);
        }
        self.event.drop_source(&mut c.resolve_query);
    }

    fn connection_release(&mut self, id: u64) {
        self.connection_free(id);
        self.reset_timer();
    }

    fn connection_complete(&mut self, id: u64) -> Result {
        let c = self.connections.get_mut(&id).ok_or(Errno::ENOENT)?;
        if self.args.proxy_protocol_v1 {
            send_proxy_protocol_v1(c)?;
        }

        let (Some(server_fd), Some(client_fd)) = (c.server_fd.take(), c.client_fd.take()) else {
            return Err(Errno::EBADF);
        };
        let done = Rc::new(move |m: &mut Self, error: Result| {
            if let Err(e) = error {
                log_error_errno!(e, "Forwarding failed");
            }
            m.connection_release(id);
        });
        let forward = SocketForward::new(&mut self.event, server_fd, client_fd, done)
            .map_err(|e| log_error_errno!(e, "Failed to set up forwarding"))?;
        c.forward = Some(forward);
        Ok(())
    }

    fn connect_cb(&mut self, id: u64) -> Result {
        let c = self.connections.get_mut(&id).ok_or(Errno::ENOENT)?;
        let fd = c.client_fd.as_ref().ok_or(Errno::EBADF)?;
        let error = getsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_ERROR)
            .map_err(|e| log_error_errno!(e, "Failed to issue SO_ERROR"))?;
        if error != 0 {
            return Err(log_error_errno!(
                Errno::from_raw(error),
                "Failed to connect to remote host"
            ));
        }
        self.event.drop_source(&mut c.connect_event_source);
        self.connection_complete(id)
    }

    fn connection_start(&mut self, id: u64, sa: &Sockaddr) -> Result {
        let socket_type = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let fd = socket(sa.family(), socket_type, 0)
            .map_err(|e| log_error_errno!(e, "Failed to get remote socket"))?;
        let raw = fd.as_raw_fd();
        let r = connect(fd.as_fd(), sa);
        self.connections
            .get_mut(&id)
            .ok_or(Errno::ENOENT)?
            .client_fd = Some(fd);

        match r {
            Ok(()) => self.connection_complete(id),
            Err(Errno::EINPROGRESS) => {
                let connected = Rc::new(move |m: &mut Self, _, _| {
                    if m.connect_cb(id).is_err() {
                        m.connection_release(id);
                    }
                    // Errors concern this connection, the others go on.
                    Ok(())
                });
                let source = self
                    .event
                    .add_io(raw, libc::EPOLLOUT as u32, connected)
                    .map_err(|e| log_error_errno!(e, "Failed to add connection socket"))?;
                if let Some(c) = self.connections.get_mut(&id) {
                    c.connect_event_source = Some(source);
                }
                self.event
                    .set_enabled(source, Enabled::OneShot)
                    .map_err(|e| log_error_errno!(e, "Failed to enable oneshot event source"))
            }
            Err(e) => Err(log_error_errno!(e, "Failed to connect to remote host")),
        }
    }

    fn resolve_handler(&mut self, id: u64, reply: ResolveReply) -> Result {
        if let Some(c) = self.connections.get_mut(&id) {
            self.event.drop_source(&mut c.resolve_query);
        }
        let addresses = reply.map_err(|e| {
            log_error!("Failed to resolve host: {}", gai_strerror(e));
            Errno::EHOSTUNREACH
        })?;
        let first = addresses.first().ok_or(Errno::ENODATA)?;
        self.connection_start(id, first)
    }

    fn resolve_remote(&mut self, id: u64) -> Result {
        let host = self.args.remote_host.clone();
        if host.starts_with(['/', '@']) {
            let sa = sockaddr_un_set_path(&host).map_err(|e| {
                log_error_errno!(
                    e,
                    "Specified address doesn't fit in an AF_UNIX address, refusing"
                )
            })?;
            return self.connection_start(id, &sa);
        }

        let (node, service) = host.rsplit_once(':').unwrap_or((&host, "80"));
        log_debug!("Looking up address info for {node}:{service}");
        let hints = ResolveHints {
            family: libc::AF_UNSPEC,
            socktype: libc::SOCK_STREAM,
            ..ResolveHints::default()
        };
        let resolved = Rc::new(move |m: &mut Self, reply| {
            if m.resolve_handler(id, reply).is_err() {
                m.connection_release(id);
            }
        });
        let query = resolve_getaddrinfo(&mut self.event, node, service, hints, resolved)
            .map_err(|e| log_error_errno!(e, "Failed to resolve remote host"))?;
        if let Some(c) = self.connections.get_mut(&id) {
            c.resolve_query = Some(query);
        }
        Ok(())
    }

    fn add_connection(&mut self, fd: RawFd) -> Result {
        let nfd = match accept4(fd, SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC) {
            // SAFETY: it is new.
            Ok(nfd) => unsafe { own(nfd) },
            Err(e) => {
                if !errno_is_accept_again(e) {
                    log_warning_errno!(e, "Failed to accept() socket, ignoring");
                }
                return Err(e);
            }
        };

        if log_get_max_level() >= LOG_DEBUG {
            let peer = getpeername_pretty(nfd.as_fd(), true);
            log_debug!("New connection from {}", peer.as_deref().unwrap_or("n/a"));
        }

        if self.connections.len() >= self.args.connections_max as usize {
            log_warning!("Hit connection limit, refusing connection.");
            return Err(Errno::EBUSY);
        }

        if let Some(timer) = self.idle_time
            && let Err(e) = self.event.set_enabled(timer, Enabled::Off)
        {
            log_warning_errno!(e, "Unable to disable idle timer, continuing");
        }

        let id = self.next_connection;
        self.next_connection += 1;
        self.connections.insert(
            id,
            Connection {
                server_fd: Some(nfd),
                client_fd: None,
                connect_event_source: None,
                forward: None,
                resolve_query: None,
            },
        );
        self.resolve_remote(id)
            .inspect_err(|_| self.connection_free(id))
    }

    fn accept_cb(&mut self, source: SourceId, fd: RawFd) -> Result {
        if self.add_connection(fd).is_err() {
            self.reset_timer();
        }
        self.event
            .set_enabled(source, Enabled::OneShot)
            .map_err(|e| log_error_errno!(e, "Error while re-enabling listener with ONESHOT"))
    }

    fn add_listen_socket(&mut self, fd: RawFd) -> Result {
        // SAFETY: it was passed to us, and stays open until we exit.
        let socket = unsafe { borrow(fd) };
        match sd_is_socket(socket, 0, libc::SOCK_STREAM, Some(true)) {
            Ok(true) => {}
            Ok(false) => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Passed in socket is not a stream socket."
                ));
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to determine socket type")),
        }
        fd_nonblock(socket, true)
            .map_err(|e| log_error_errno!(e, "Failed to mark file descriptor non-blocking"))?;

        let accept = Rc::new(move |m: &mut Self, source, _| {
            m.accept_cb(source, fd)
                .inspect_err(|e| event_exit(m, -(*e as i32)))
        });
        let source = self
            .event
            .add_io(fd, libc::EPOLLIN as u32, accept)
            .map_err(|e| log_error_errno!(e, "Failed to add event source"))?;
        // Other processes may accept() from the same socket.
        self.event
            .set_enabled(source, Enabled::OneShot)
            .map_err(|e| log_error_errno!(e, "Failed to enable oneshot mode"))
    }
}

/// # Safety
/// Nobody else owns the descriptor, such as one that a system call just returned.
unsafe fn own(fd: RawFd) -> OwnedFd {
    use std::os::fd::FromRawFd;
    // SAFETY: passed on to the caller.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// # Safety
/// The descriptor stays open for as long as the result is used.
unsafe fn borrow<'a>(fd: RawFd) -> BorrowedFd<'a> {
    // SAFETY: passed on to the caller.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        connections_max: 256,
        remote_host: String::new(),
        exit_idle_time: USEC_INFINITY,
        proxy_protocol_v1: false,
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "connections-max" => {
                args.connections_max = safe_atou(opts.arg()).map_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --connections-max= argument: {}",
                        opts.arg()
                    )
                })?;
                if args.connections_max < 1 {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Connection limit is too low."
                    ));
                }
            }
            "exit-idle-time" => {
                args.exit_idle_time = parse_sec(opts.arg()).map_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --exit-idle-time= argument: {}",
                        opts.arg()
                    )
                })?;
            }
            "proxy-protocol" => {
                if opts.arg() != "v1" {
                    return Err(log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse --proxy-protocol= argument: {}",
                        opts.arg()
                    ));
                }
                args.proxy_protocol_v1 = true;
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    match opts.args().as_slice() {
        [] => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not enough parameters."
        )),
        [host] => {
            args.remote_host = host.clone();
            Ok(Some(args))
        }
        _ => Err(log_error_synthetic!(Errno::EINVAL, "Too many parameters.")),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    // Each connection holds several descriptors, two sockets, their duplicates and a pipe per direction, so the default
    // soft limit of 1024 would run out well before the default connection limit.
    let _ = rlimit_nofile_bump(None);

    let mut context =
        Context::new(args).map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    let _ = event_set_watchdog(&mut context.event);

    let n = sd_listen_fds(true).inspect_err(|error| {
        log_error_errno_field!(error, "Failed to receive sockets from parent.");
    })?;
    if n == 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Didn't get any sockets passed in."
        ));
    }
    for fd in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + n {
        context.add_listen_socket(fd)?;
    }

    let _notify_stop = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    let code = match event_loop(&mut context) {
        Ok(code) if code < 0 => Err(Errno::from_raw(-code)),
        r => r,
    };
    code.map_err(|e| log_error_errno!(e, "Failed to run event loop"))
        .map(|_| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
