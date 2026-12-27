//! The server side of `sd-varlink.c`: listening, accepting, limits, and running methods.

use crate::MethodFlags;
use crate::idl::{self, Interface, SymbolType};
use crate::interfaces::varlink_io_systemd::VL_INTERFACE_IO_SYSTEMD;
use crate::interfaces::varlink_org_varlink_service::VL_INTERFACE_ORG_VARLINK_SERVICE;
use crate::json::{self, Builder, DispatchField, DispatchFlags, Value};
use crate::sd_varlink::{
    Connection, ERROR_EXPECTED_MORE, ERROR_EXPECTED_UPGRADE, ERROR_INTERFACE_NOT_FOUND,
    ERROR_INVALID_PARAMETER, ERROR_METHOD_NOT_FOUND, ERROR_SYSTEM, Sentinel, State, Symbols,
    error_errno_parameters, parse_call, peer_gid, peer_pid, peer_uid, varlink_log,
    varlink_log_errno,
};
use crate::socket_util::{
    UCred, borrow, getpeercred, mark_varlink_entrypoint, mark_varlink_socket, set_passrights,
    socket_is_listening,
};
use nix::poll::{PollFd, PollFlags, ppoll};
use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, accept4, socket};
use nix::sys::stat::{Mode, umask};
use nix::sys::time::TimeSpec;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_accept_again;
use sd_basic::fd_util::{fd_cloexec, fd_dup, fd_move_above_stdio, fd_nonblock};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::path_equal;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds_with_names};
use sd_basic::socket_address::{bind, sockaddr_un_set_path};
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::user_util::uid_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field};
use std::cell::{Cell, RefCell, RefMut};
use std::collections::{BTreeMap, HashMap};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;

const DEFAULT_CONNECTIONS_MAX: u32 = 4096;
const DEFAULT_CONNECTIONS_PER_UID_MAX: u32 = 128;

/// How many steps are taken for a connection before others get their turn, so that a client that
/// never stops sending cannot keep everybody else waiting.
const PROCESS_MAX: u32 = 64;

/// OR this into the mode for [`Server::listen_address`] to have the leading directories created.
pub const SERVER_MODE_MKDIR_0755: u32 = 1 << 30;
/// As the mode for [`Server::listen_address`]: whatever fits the flags of the server.
pub const MODE_INVALID: u32 = u32::MAX;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ServerFlags: u32 {
        const ROOT_ONLY = 1 << 0;
        /// Only for our own user. Together with `ROOT_ONLY`: for either of the two.
        const MYSELF_ONLY = 1 << 1;
        /// Count connections per user, and limit them.
        const ACCOUNT_UID = 1 << 2;
        /// Without effect: methods always get the application state, and there is a user data
        /// type of its own for connections.
        const INHERIT_USERDATA = 1 << 3;
        /// Keep parameters of calls out of the log, and wipe them from the buffers.
        const INPUT_SENSITIVE = 1 << 4;
        const ALLOW_FD_PASSING_INPUT = 1 << 5;
        const ALLOW_FD_PASSING_OUTPUT = 1 << 6;
        /// Let the kernel refuse descriptors unless `ALLOW_FD_PASSING_INPUT` is set.
        const FD_PASSING_INPUT_STRICT = 1 << 7;
        /// End [`Server::loop_auto`] on SIGINT.
        const HANDLE_SIGINT = 1 << 8;
        /// End [`Server::loop_auto`] on SIGTERM.
        const HANDLE_SIGTERM = 1 << 9;
        /// Some methods upgrade the connection to another protocol.
        const UPGRADABLE = 1 << 10;
    }

    /// Which kind of socket [`invocation`] accepts.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct InvocationFlags: u32 {
        const ALLOW_LISTEN = 1 << 0;
        const ALLOW_ACCEPT = 1 << 1;
    }
}

/// What server and connections share, without the types of the application.
struct ServerShared {
    flags: ServerFlags,
    description: RefCell<String>,
    symbols: RefCell<Rc<Symbols>>,
    by_uid: RefCell<HashMap<libc::uid_t, u32>>,
    n_connections: Cell<u32>,
    connections_max: Cell<u32>,
    connections_per_uid_max: Cell<u32>,
    /// Connections that were closed, and which the server has yet to forget about.
    closed: RefCell<Vec<LinkId>>,
}

macro_rules! server_log {
    ($s:expr, $($arg:tt)+) => {
        log_debug!("{}: {}", $s.description.borrow(), format_args!($($arg)+))
    };
}
macro_rules! server_log_errno {
    ($s:expr, $e:expr, $($arg:tt)+) => {
        log_debug_errno!($e, "{}: {}", $s.description.borrow(), format_args!($($arg)+))
    };
}

impl ServerShared {
    /// Whether to let somebody in, `EPERM` if not.
    fn validate_connection(&self, ucred: UCred) -> Result {
        let root_only = self.flags.contains(ServerFlags::ROOT_ONLY);
        let myself_only = self.flags.contains(ServerFlags::MYSELF_ONLY);
        let allowed = (!root_only && !myself_only)
            || (root_only && ucred.uid == 0)
            || (myself_only && ucred.uid == nix::unistd::getuid().as_raw());
        if !allowed {
            server_log!(self, "Unprivileged client attempted connection, refusing.");
            return Err(Errno::EPERM);
        }

        let max = self.connections_max.get();
        if self.n_connections.get() >= max {
            server_log!(self, "Connection limit of {max} reached, refusing.");
            return Err(Errno::EPERM);
        }

        if self.flags.contains(ServerFlags::ACCOUNT_UID) {
            if !uid_is_valid(ucred.uid) {
                server_log!(
                    self,
                    "Client with invalid UID attempted connection, refusing."
                );
                return Err(Errno::EPERM);
            }
            let c = self.by_uid.borrow().get(&ucred.uid).copied().unwrap_or(0);
            let max = self.connections_per_uid_max.get();
            if c >= max {
                server_log!(
                    self,
                    "Per-UID connection limit of {max} for '{}' reached, refusing.",
                    ucred.uid
                );
                return Err(Errno::EPERM);
            }
        }
        Ok(())
    }

    /// Counts a connection, and returns the user it is counted for.
    fn count_connection(&self, ucred: UCred) -> Option<libc::uid_t> {
        self.n_connections.set(self.n_connections.get() + 1);
        if !self.flags.contains(ServerFlags::ACCOUNT_UID) {
            return None;
        }
        let mut by_uid = self.by_uid.borrow_mut();
        let c = by_uid.entry(ucred.uid).or_default();
        server_log!(
            self,
            "Connections of user {}: {c} (of {} max)",
            ucred.uid,
            self.connections_per_uid_max.get()
        );
        *c += 1;
        Some(ucred.uid)
    }

    fn uncount_connection(&self, uid: Option<libc::uid_t>) {
        self.n_connections.set(self.n_connections.get() - 1);
        if let Some(uid) = uid {
            let mut by_uid = self.by_uid.borrow_mut();
            if let Some(c) = by_uid.get_mut(&uid) {
                *c -= 1;
                if *c == 0 {
                    by_uid.remove(&uid);
                }
            }
        }
    }
}

/// Names a connection for as long as the server exists. Never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LinkId(u64);

struct LinkData<U> {
    id: LinkId,
    connection: RefCell<Connection>,
    server: Rc<ServerShared>,
    /// What to undo when the connection is closed: `Some` until then.
    counted_uid: Cell<Option<Option<libc::uid_t>>>,
    deferred: Cell<bool>,
    more_to_do: Cell<bool>,
    userdata: RefCell<U>,
}

/// A connection to a client. Clones are handles to the same connection.
///
/// A method replies with [`reply`](Self::reply) or [`error`](Self::error), after any number of
/// [`notify`](Self::notify) if the client wants several replies. Or later: it then keeps a clone
/// of the link, or the ID that [`defer`](Self::defer) returns. A method that does neither is a
/// bug, and closes the connection.
pub struct Link<U>(Rc<LinkData<U>>);

impl<U> Clone for Link<U> {
    fn clone(&self) -> Self {
        Link(self.0.clone())
    }
}

/// Handles to the same connection are equal.
impl<U> PartialEq for Link<U> {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl<U> Eq for Link<U> {}

impl<U> Link<U> {
    /// Whether both are the same connection, even if they come from different servers.
    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn id(&self) -> LinkId {
        self.0.id
    }

    fn connection(&self) -> RefMut<'_, Connection> {
        self.0.connection.borrow_mut()
    }

    /// Whatever the application keeps about this connection. Do not hold on to it across calls
    /// to the server.
    pub fn userdata(&self) -> RefMut<'_, U> {
        self.0.userdata.borrow_mut()
    }

    /// The (final) reply. Null parameters are the same as an empty object.
    pub fn reply(&self, parameters: impl Into<Value>) -> Result {
        self.connection().reply(parameters.into())
    }

    /// One of several replies, with more to come. If the client did not ask for more than one it
    /// gets an `ExpectedMore` error, and this fails.
    pub fn notify(&self, parameters: impl Into<Value>) -> Result {
        self.connection().notify(parameters.into())
    }

    /// Replies with an error. This always fails: with the errno that is closest to the error if
    /// it was sent. A method can end with `return link.error(...)`.
    pub fn error(&self, error_id: &str, parameters: impl Into<Value>) -> Result {
        self.connection().error(error_id, parameters.into())
    }

    /// The error for a parameter that makes no sense. Always fails, like [`error`](Self::error).
    pub fn error_invalid_parameter_name(&self, name: &str) -> Result {
        self.error(
            ERROR_INVALID_PARAMETER,
            Builder::new().string("parameter", name),
        )
    }

    /// The same for the first of `parameters`, for methods that take none.
    pub fn error_invalid_parameter(&self, parameters: &Value) -> Result {
        let parameter = match parameters {
            Value::String(_) => parameters.clone(),
            Value::Object(m) => m
                .keys()
                .next()
                .map(|k| Value::from(k.as_str()))
                .ok_or(Errno::EINVAL)?,
            _ => return Err(Errno::EINVAL),
        };
        self.error(
            ERROR_INVALID_PARAMETER,
            Builder::new().pair("parameter", parameter),
        )
    }

    /// Replies with a system error. A method that returns an errno without having replied has the
    /// same effect. Always fails, like [`error`](Self::error).
    pub fn error_errno(&self, error: Errno) -> Result {
        self.error(ERROR_SYSTEM, error_errno_parameters(error))
    }

    /// Takes the parameters of a call apart. If that fails the client was told which field is at
    /// fault, so that all a method has to do is to return the error.
    pub fn dispatch<T: ?Sized>(
        &self,
        parameters: &Value,
        table: &[DispatchField<T>],
        target: &mut T,
    ) -> Result {
        match json::dispatch(parameters, table, DispatchFlags::empty(), target) {
            Ok(_) => Ok(()),
            Err(e) => match &e.bad_field {
                Some(name) => self.error_invalid_parameter_name(name),
                None => Err(e.errno),
            },
        }
    }

    /// [`dispatch`](Self::dispatch) for methods without parameters.
    pub fn dispatch_empty(&self, parameters: &Value) -> Result {
        self.dispatch::<()>(parameters, &[], &mut ())
    }

    /// Announces that the reply comes later, and returns what to find the connection by then,
    /// with [`Server::link`]. Not needed if the method keeps a clone of the link instead.
    pub fn defer(&self) -> LinkId {
        self.0.deferred.set(true);
        self.0.id
    }

    /// Has the method called once more for the same message, which it did not reply to. For
    /// methods that first had to wait for something, such as polkit.
    pub fn dispatch_again(&self) -> Result {
        let mut v = self.connection();
        v.check_connected()?;
        if !v.state().is_pending() {
            return Err(varlink_log_errno!(
                v,
                Errno::EBUSY,
                "Connection has no pending method"
            ));
        }
        v.set_state(State::IdleServer);
        Ok(())
    }

    /// The method that is being processed or waits for a reply.
    pub fn current_method(&self) -> Result<String> {
        self.connection()
            .current
            .as_ref()
            .and_then(|m| m.object.get("method"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(Errno::ENODATA)
    }

    pub fn current_parameters(&self) -> Result<Rc<Value>> {
        self.connection()
            .current_parameters
            .clone()
            .ok_or(Errno::ENODATA)
    }

    /// Sets the error to reply with in case the method returns without a reply, or an empty
    /// reply for `None`.
    ///
    /// Also holds back each reply until the next one, so that a method can send any number of
    /// them with [`reply`](Self::reply) and does not need to know which one is the last.
    pub fn set_sentinel(&self, error_id: Option<&str>) -> Result {
        self.connection()
            .set_sentinel(error_id.map_or(Sentinel::Empty, |e| Sentinel::Error(e.to_owned())))
    }

    /// Replies, blocks until that is written, and hands out the descriptors to read from and
    /// write to for the protocol that follows. This closes the connection.
    ///
    /// Not for servers with other clients to look after, because a client that does not read can
    /// keep this waiting: see [`respond_and_upgrade`](Self::respond_and_upgrade).
    pub fn reply_and_upgrade(&self, parameters: impl Into<Value>) -> Result<(OwnedFd, OwnedFd)> {
        let r = {
            let mut v = self.connection();
            v.respond_and_upgrade(parameters.into())?;
            v.flush()
                .inspect_err(|e| {
                    varlink_log_errno!(v, *e, "Failed to flush reply before protocol upgrade");
                })
                .and_then(|_| v.take_upgrade_fds())
        };
        self.close();
        r
    }

    /// Replies, and hands the descriptors to the function set with [`Server::bind_upgrade`] once
    /// that is written.
    pub fn respond_and_upgrade(&self, parameters: impl Into<Value>) -> Result {
        self.connection().respond_and_upgrade(parameters.into())
    }

    /// Attaches a descriptor to the next message, and returns its index there. Dropped if that
    /// is an error.
    pub fn push_fd(&self, fd: OwnedFd) -> Result<usize> {
        self.connection().push_fd(fd)
    }

    pub fn push_dup_fd(&self, fd: BorrowedFd<'_>) -> Result<usize> {
        self.push_fd(fd_dup(fd)?)
    }

    pub fn reset_fds(&self) {
        self.connection().reset_fds();
    }

    /// How many descriptors came with the current message.
    pub fn n_fds(&self) -> Result<usize> {
        self.connection().n_fds()
    }

    /// A descriptor that came with the current message. Closed once that is replied to.
    pub fn peek_fd(&self, i: usize) -> Result<RawFd> {
        self.connection().peek_fd(i)
    }

    pub fn peek_dup_fd(&self, i: usize) -> Result<OwnedFd> {
        fd_dup(borrow(self.peek_fd(i)?))
    }

    pub fn take_fd(&self, i: usize) -> Result<OwnedFd> {
        self.connection().take_fd(i)
    }

    pub fn set_allow_fd_passing_input(&self, b: bool) -> Result {
        // Unless the server is strict about it, the listening socket was set up for this.
        let with_sockopt = self
            .0
            .server
            .flags
            .contains(ServerFlags::FD_PASSING_INPUT_STRICT);
        self.connection()
            .stream
            .set_allow_fd_passing_input(b, with_sockopt)
    }

    pub fn set_allow_fd_passing_output(&self, b: bool) -> Result {
        self.connection().stream.set_allow_fd_passing_output(b)
    }

    /// Keeps parameters of calls out of the log, and wipes them from the buffers.
    pub fn set_input_sensitive(&self) {
        self.connection().stream.input_sensitive = true;
    }

    /// Does the same for the parameters of the next reply, and only that.
    pub fn set_output_sensitive(&self) {
        self.connection().set_output_sensitive();
    }

    pub fn peer_uid(&self) -> Result<libc::uid_t> {
        peer_uid(&mut self.connection())
    }

    pub fn peer_gid(&self) -> Result<libc::gid_t> {
        peer_gid(&mut self.connection())
    }

    pub fn peer_pid(&self) -> Result<libc::pid_t> {
        peer_pid(&mut self.connection())
    }

    /// The process that connected. Unlike a PID this cannot come to mean another one.
    pub fn peer_pidfd(&self) -> Result<OwnedFd> {
        let fd = self.connection().stream.peer_pidfd()?;
        fd_dup(borrow(fd))
    }

    pub fn description(&self) -> String {
        self.connection().stream.description().to_owned()
    }

    pub fn set_description(&self, description: impl Into<String>) {
        self.connection().stream.set_description(description.into());
    }

    pub fn is_connected(&self) -> bool {
        self.connection().state() != State::Disconnected
    }

    /// Whether no method is being processed or waiting for a reply.
    pub fn is_idle(&self) -> bool {
        matches!(
            self.connection().state(),
            State::IdleServer | State::Disconnected
        )
    }

    /// Blocks until all output is written.
    pub fn flush(&self) -> Result {
        self.connection().flush().map(|_| ())
    }

    /// Closes the connection. The disconnect function of the server runs the next time the
    /// server has something to do.
    pub fn close(&self) {
        self.connection().close();
        self.release();
    }

    /// What there is to do for the server after the connection was closed. Harmless otherwise.
    fn release(&self) {
        if self.is_connected() {
            return;
        }
        if let Some(uid) = self.0.counted_uid.take() {
            self.0.server.uncount_connection(uid);
            self.0.server.closed.borrow_mut().push(self.0.id);
        }
    }

    /// The descriptors to poll for reading and writing, usually the same one.
    pub fn fds(&self) -> Result<(RawFd, RawFd)> {
        let v = self.connection();
        v.check_connected()?;
        v.stream
            .input_fd()
            .zip(v.stream.output_fd())
            .ok_or(Errno::EBADF)
    }

    /// The `poll()` events to wait for. That may be none, in which case only `POLLHUP` is of
    /// interest.
    pub fn events(&self) -> i16 {
        let v = self.connection();
        if v.state() == State::Disconnected {
            return 0;
        }
        v.stream.events(v.phase()).bits()
    }

    /// Whether to call [`Server::process`] without waiting for an event.
    pub fn ready(&self) -> bool {
        self.0.more_to_do.get() || self.connection().ready()
    }
}

/// A method, or anything else the server calls with the state `M` of the application.
///
/// `parameters` is always an object. An error returned without having replied is sent as a system
/// error.
pub type MethodFn<M, U> =
    fn(m: &mut M, link: &Link<U>, parameters: &Value, flags: MethodFlags) -> Result;

type Method<M, U> = Rc<dyn Fn(&mut M, &Link<U>, &Value, MethodFlags) -> Result>;
type Connect<M, U> = Rc<dyn Fn(&mut M, &Link<U>) -> Result>;
type Disconnect<M, U> = Rc<dyn Fn(&mut M, &Link<U>)>;
type Upgrade<M, U> = Rc<dyn Fn(&mut M, &Link<U>, OwnedFd, OwnedFd) -> Result>;

struct ServerSocket {
    fd: OwnedFd,
    /// `None` if the socket was passed in.
    address: Option<String>,
}

#[derive(Default)]
struct ServerInfo {
    vendor: String,
    product: String,
    version: String,
    url: String,
}

struct ServerData<M, U> {
    shared: Rc<ServerShared>,
    info: RefCell<ServerInfo>,
    interfaces: RefCell<BTreeMap<&'static str, &'static Interface>>,
    methods: RefCell<HashMap<String, Method<M, U>>>,
    connect: RefCell<Option<Connect<M, U>>>,
    disconnect: RefCell<Option<Disconnect<M, U>>>,
    upgrade: RefCell<Option<Upgrade<M, U>>>,
    /// Newest first.
    sockets: RefCell<Vec<ServerSocket>>,
    links: RefCell<BTreeMap<LinkId, Link<U>>>,
    next_id: Cell<u64>,
    exit: Cell<bool>,
    exit_on_idle: Cell<bool>,
}

/// Where a descriptor to poll belongs, and what to call when it is ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// [`Server::accept`]
    Listen,
    /// [`Server::process`]
    Link(LinkId),
}

#[derive(Clone, Copy, Debug)]
pub struct PollItem {
    pub source: Source,
    pub fd: RawFd,
    pub events: i16,
}

/// A Varlink server for an application with the state `M`, which all methods get as `&mut M`.
/// `U` is what the application keeps for each connection.
///
/// The server is a handle, and clones are handles to the same one. That is for applications that
/// have the server in their state: call it through a clone, `m.server.clone().process(m, ...)`.
///
/// It neither blocks nor has an event loop of its own, apart from [`run`](Self::run) for programs
/// that do nothing else. An event loop polls the descriptors of [`poll_items`](Self::poll_items),
/// then calls [`accept`](Self::accept) or [`process`](Self::process) for those that are ready.
/// Connections for which [`Link::ready`] says so need the latter without an event.
pub struct Server<M, U = ()>(Rc<ServerData<M, U>>);

impl<M, U> Clone for Server<M, U> {
    fn clone(&self) -> Self {
        Server(self.0.clone())
    }
}

/// Three quarters of the descriptors we may have, so that others are left for everything else.
fn default_connections_max() -> u32 {
    // SAFETY: getdtablesize() has no preconditions.
    let dts = unsafe { libc::getdtablesize() };
    DEFAULT_CONNECTIONS_MAX.min(dts.unsigned_abs() / 4 * 3)
}

fn default_connections_per_uid_max() -> u32 {
    let m = default_connections_max();
    if DEFAULT_CONNECTIONS_PER_UID_MAX > m {
        m / 4 * 3
    } else {
        DEFAULT_CONNECTIONS_PER_UID_MAX
    }
}

fn symbol_in_interface(method: &str, interface: &str) -> bool {
    method.rsplit_once('.').is_some_and(|(i, _)| i == interface)
}

impl<M: 'static, U: Default + 'static> Server<M, U> {
    /// A server with nothing but the `org.varlink.service` interface, which it implements
    /// itself, and the errors of `io.systemd`.
    pub fn new(flags: ServerFlags) -> Self {
        let server = Server(Rc::new(ServerData {
            shared: Rc::new(ServerShared {
                flags,
                description: RefCell::new("varlink".into()),
                symbols: RefCell::default(),
                by_uid: RefCell::default(),
                n_connections: Cell::new(0),
                connections_max: Cell::new(default_connections_max()),
                connections_per_uid_max: Cell::new(default_connections_per_uid_max()),
                closed: RefCell::default(),
            }),
            info: RefCell::default(),
            interfaces: RefCell::default(),
            methods: RefCell::default(),
            connect: RefCell::default(),
            disconnect: RefCell::default(),
            upgrade: RefCell::default(),
            sockets: RefCell::default(),
            links: RefCell::default(),
            next_id: Cell::new(0),
            exit: Cell::new(false),
            exit_on_idle: Cell::new(false),
        }));
        server.insert_interface(&VL_INTERFACE_IO_SYSTEMD);
        server.insert_interface(&VL_INTERFACE_ORG_VARLINK_SERVICE);
        server
    }

    fn shared(&self) -> &ServerShared {
        &self.0.shared
    }

    pub fn flags(&self) -> ServerFlags {
        self.shared().flags
    }

    /// What GetInfo returns.
    pub fn set_info(&self, vendor: &str, product: &str, version: &str, url: &str) {
        *self.0.info.borrow_mut() = ServerInfo {
            vendor: vendor.into(),
            product: product.into(),
            version: version.into(),
            url: url.into(),
        };
    }

    /// What log messages call this server.
    pub fn set_description(&self, description: impl Into<String>) {
        *self.shared().description.borrow_mut() = description.into();
    }

    /// Limits the number of connections. Must not be 0.
    pub fn set_connections_max(&self, m: u32) -> Result {
        if m == 0 {
            return Err(Errno::EINVAL);
        }
        self.shared().connections_max.set(m);
        Ok(())
    }

    /// Limits the number of connections of a user, if `ACCOUNT_UID` is set. Must not be 0.
    pub fn set_connections_per_uid_max(&self, m: u32) -> Result {
        if m == 0 {
            return Err(Errno::EINVAL);
        }
        self.shared().connections_per_uid_max.set(m);
        Ok(())
    }

    pub fn connections_max(&self) -> u32 {
        self.shared().connections_max.get()
    }

    pub fn connections_per_uid_max(&self) -> u32 {
        self.shared().connections_per_uid_max.get()
    }

    pub fn current_connections(&self) -> u32 {
        self.shared().n_connections.get()
    }

    /// Sets the function that implements a method, by its full name. `EEXIST` if there is one
    /// already.
    pub fn bind_method(
        &self,
        method: &str,
        f: impl Fn(&mut M, &Link<U>, &Value, MethodFlags) -> Result + 'static,
    ) -> Result {
        if symbol_in_interface(method, "org.varlink.service")
            || symbol_in_interface(method, "io.systemd")
        {
            return Err(server_log_errno!(
                self.shared(),
                Errno::EEXIST,
                "Cannot bind server to '{method}'"
            ));
        }
        let mut methods = self.0.methods.borrow_mut();
        if methods.contains_key(method) {
            return Err(server_log_errno!(
                self.shared(),
                Errno::EEXIST,
                "Failed to register callback for '{method}'"
            ));
        }
        methods.insert(method.to_owned(), Rc::new(f));
        Ok(())
    }

    /// [`bind_method`](Self::bind_method) for a table of them.
    pub fn bind_method_many(&self, methods: &[(&str, MethodFn<M, U>)]) -> Result {
        methods
            .iter()
            .try_for_each(|(name, f)| self.bind_method(name, *f))
    }

    /// Sets a function to call for each new connection. If it fails the connection is closed.
    pub fn bind_connect(&self, f: impl Fn(&mut M, &Link<U>) -> Result + 'static) {
        *self.0.connect.borrow_mut() = Some(Rc::new(f));
    }

    /// Sets a function to call after a connection was closed, by whichever side. It is where to
    /// forget about whatever refers to it.
    pub fn bind_disconnect(&self, f: impl Fn(&mut M, &Link<U>) + 'static) {
        *self.0.disconnect.borrow_mut() = Some(Rc::new(f));
    }

    /// Sets the function that gets the descriptors to read from and write to after
    /// [`Link::respond_and_upgrade`].
    pub fn bind_upgrade(&self, f: impl Fn(&mut M, &Link<U>, OwnedFd, OwnedFd) -> Result + 'static) {
        *self.0.upgrade.borrow_mut() = Some(Rc::new(f));
    }

    fn insert_interface(&self, interface: &'static Interface) {
        self.0
            .interfaces
            .borrow_mut()
            .insert(interface.name, interface);
        let mut symbols = self.shared().symbols.borrow_mut();
        let symbols = Rc::make_mut(&mut *symbols);
        for symbol in interface.symbols {
            if let (Some(name), SymbolType::Method | SymbolType::Error) =
                (symbol.name, symbol.symbol_type)
            {
                symbols.insert(format!("{}.{name}", interface.name), (interface, symbol));
            }
        }
    }

    /// Adds a definition, which clients can then ask for, and which calls and replies are
    /// checked against.
    pub fn add_interface(&self, interface: &'static Interface) -> Result {
        if self.0.interfaces.borrow().contains_key(interface.name) {
            return Err(server_log_errno!(
                self.shared(),
                Errno::EEXIST,
                "Duplicate registration of interface '{}'",
                interface.name
            ));
        }
        self.insert_interface(interface);
        Ok(())
    }

    pub fn add_interface_many(&self, interfaces: &[&'static Interface]) -> Result {
        interfaces.iter().try_for_each(|i| self.add_interface(i))
    }

    fn add_socket(&self, fd: OwnedFd, address: Option<String>) {
        self.0
            .sockets
            .borrow_mut()
            .insert(0, ServerSocket { fd, address });
    }

    fn set_strict_passrights(&self, fd: RawFd) {
        if self.flags().contains(ServerFlags::FD_PASSING_INPUT_STRICT) {
            let allow = self.flags().contains(ServerFlags::ALLOW_FD_PASSING_INPUT);
            let _ = set_passrights(fd, allow);
        }
    }

    /// Accepts connections on a socket that is bound and listening already.
    pub fn listen_fd(&self, fd: OwnedFd) -> Result {
        let raw = fd.as_raw_fd();
        fd_nonblock(fd.as_fd(), true)?;
        fd_cloexec(fd.as_fd(), true)?;
        self.set_strict_passrights(raw);
        let _ = mark_varlink_socket(raw, "listen");
        self.add_socket(fd, None);
        Ok(())
    }

    /// Everybody may read, so that everybody can see from its attributes that the socket is one
    /// of Varlink's. It takes write access to connect.
    fn default_listen_mode(&self) -> u32 {
        if self
            .flags()
            .intersects(ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY)
        {
            0o644
        } else {
            0o666
        }
    }

    /// Accepts connections on a path, or on a name in the abstract namespace that starts with
    /// '@'. A socket that is there already is replaced. `mode` is the access mode of the socket,
    /// [`MODE_INVALID`] for the default, with [`SERVER_MODE_MKDIR_0755`] added optionally.
    pub fn listen_address(&self, address: &str, mode: u32) -> Result {
        let m = if mode == MODE_INVALID {
            self.default_listen_mode()
        } else {
            mode
        };
        if m & !(0o777 | SERVER_MODE_MKDIR_0755) != 0 {
            return Err(Errno::EINVAL);
        }
        let is_path = address.starts_with('/');
        if m & SERVER_MODE_MKDIR_0755 != 0
            && is_path
            && let Some(parent) = std::path::Path::new(address).parent()
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(parent)
                .map_err(|e| sd_basic::errno::errno_of(&e))?;
        }

        let sockaddr = sockaddr_un_set_path(address)?;
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )?;
        let fd = fd_move_above_stdio(fd);
        let _ = mark_varlink_socket(fd.as_raw_fd(), "listen");
        self.set_strict_passrights(fd.as_raw_fd());

        if is_path {
            let _ = nix::unistd::unlink(address);
        }
        let old = umask(Mode::from_bits_truncate(!m & 0o777));
        let r = bind(fd.as_fd(), &sockaddr);
        umask(old);
        r?;
        if is_path {
            let _ = mark_varlink_entrypoint(address);
        }

        // SAFETY: listen() only takes integers. The kernel cuts the backlog to its limit.
        if unsafe { libc::listen(fd.as_raw_fd(), libc::c_int::MAX) } < 0 {
            return Err(Errno::last());
        }
        self.add_socket(fd, Some(address.to_owned()));
        Ok(())
    }

    /// Takes over the descriptors of that name from socket activation, be they listening or
    /// connected, and returns how many there were.
    pub fn listen_name(&self, name: &str) -> Result<usize> {
        let mut n = 0;
        for (i, _) in sd_listen_fds_with_names(false)?
            .iter()
            .enumerate()
            .filter(|(_, x)| *x == name)
        {
            let fd = SD_LISTEN_FDS_START + i as RawFd;
            let listening = socket_is_listening(fd)?;
            // SAFETY: the service manager passed this descriptor for us to have, and nobody else
            // in this process looks at those of this name.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if listening {
                self.listen_fd(fd)?;
            } else {
                self.add_connection(fd)?;
            }
            n += 1;
        }
        Ok(n)
    }

    /// Takes over what socket activation passed as "varlink", and listens on what
    /// `$SYSTEMD_VARLINK_LISTEN` says: an address, or "-" for a connection on standard input and
    /// output. Returns how many of all that there were.
    pub fn listen_auto(&self) -> Result<usize> {
        let n = self.listen_name("varlink")?;
        match secure_getenv("SYSTEMD_VARLINK_LISTEN").as_deref() {
            None => return Ok(n),
            Some("-") => {
                self.add_connection_stdio()?;
            }
            Some(address) => self.listen_address(address, MODE_INVALID)?,
        }
        Ok(n + 1)
    }

    /// Stops listening. Connections stay.
    pub fn shutdown(&self) {
        self.0.sockets.borrow_mut().clear();
    }

    /// Whether the server listens on an address. Upstream's always says no, because it compares
    /// with a function that does not know about AF_UNIX, and listens twice after a reload.
    pub fn contains_socket(&self, address: &str) -> bool {
        self.0.sockets.borrow().iter().any(|s| {
            s.address.as_deref().is_some_and(|a| {
                a == address
                    || (a.starts_with('/') && address.starts_with('/') && path_equal(a, address))
            })
        })
    }

    /// Serves a client that is connected already. `EPERM` if it is not allowed to be, or there
    /// are too many.
    pub fn add_connection(&self, fd: OwnedFd) -> Result<LinkId> {
        self.add_connection_full(fd, None, None)
    }

    /// The same for one descriptor to read from and one to write to. `ucred` is who the client
    /// is, which the kernel does not know for these.
    pub fn add_connection_pair(
        &self,
        input: OwnedFd,
        output: OwnedFd,
        ucred: Option<UCred>,
    ) -> Result<LinkId> {
        self.add_connection_full(input, Some(output), ucred)
    }

    fn add_connection_full(
        &self,
        input: OwnedFd,
        output: Option<OwnedFd>,
        override_ucred: Option<UCred>,
    ) -> Result<LinkId> {
        let shared = self.shared();
        let mut ucred = None;
        if self.flags().intersects(
            ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY | ServerFlags::ACCOUNT_UID,
        ) {
            let u = match override_ucred {
                Some(u) => u,
                None if output.is_some() => {
                    return Err(server_log_errno!(
                        shared,
                        Errno::EOPNOTSUPP,
                        "Cannot determine peer identity of connection with separate input/output, refusing"
                    ));
                }
                None => getpeercred(input.as_raw_fd()).inspect_err(|e| {
                    server_log_errno!(
                        shared,
                        *e,
                        "Failed to acquire peer credentials of incoming socket, refusing"
                    );
                })?,
            };
            shared.validate_connection(u)?;
            ucred = Some(u);
        }

        let mut v = Connection::new(State::IdleServer);
        v.symbols = shared.symbols.borrow().clone();
        if let Some(u) = ucred {
            v.stream.set_peer_ucred(u);
        }
        let raw_input = input.as_raw_fd();
        let raw_output = output.as_ref().map_or(raw_input, AsRawFd::as_raw_fd);
        fd_nonblock(borrow(raw_input), true)?;
        fd_nonblock(borrow(raw_output), true)?;
        match output {
            Some(output) => v.stream.attach_fd_pair(input, output)?,
            None => v.stream.attach_fd(input)?,
        }
        v.stream.bounded_reads = self.flags().contains(ServerFlags::UPGRADABLE);
        v.stream.input_sensitive = self.flags().contains(ServerFlags::INPUT_SENSITIVE);
        v.stream.set_description(format!(
            "{}-{raw_input}-{raw_output}",
            shared.description.borrow()
        ));
        let _ = mark_varlink_socket(raw_input, "server");

        let id = LinkId(self.0.next_id.get());
        self.0.next_id.set(id.0 + 1);
        let link = Link(Rc::new(LinkData {
            id,
            connection: RefCell::new(v),
            server: self.0.shared.clone(),
            counted_uid: Cell::new(Some(
                shared.count_connection(ucred.unwrap_or(UCred::INVALID)),
            )),
            deferred: Cell::new(false),
            more_to_do: Cell::new(false),
            userdata: RefCell::new(U::default()),
        }));
        let _ = link
            .set_allow_fd_passing_input(self.flags().contains(ServerFlags::ALLOW_FD_PASSING_INPUT));
        let _ = link.set_allow_fd_passing_output(
            self.flags().contains(ServerFlags::ALLOW_FD_PASSING_OUTPUT),
        );
        self.0.links.borrow_mut().insert(id, link);
        Ok(id)
    }

    /// Serves the client on standard input and output, which become `/dev/null`.
    pub fn add_connection_stdio(&self) -> Result<LinkId> {
        let input = fd_dup(borrow(libc::STDIN_FILENO))?;
        let output = fd_dup(borrow(libc::STDOUT_FILENO))?;
        let null = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")
            .map_err(|e| sd_basic::errno::errno_of(&e))?;
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
            // SAFETY: only replaces what the standard streams refer to.
            if unsafe { libc::dup2(null.as_raw_fd(), fd) } < 0 {
                return Err(Errno::last());
            }
        }

        // Whoever owns the pipes is who we talk to. There is no way to tell which process it is.
        let a = nix::sys::stat::fstat(&input)?;
        let b = nix::sys::stat::fstat(&output)?;
        let is_fifo = |st: &libc::stat| st.st_mode & libc::S_IFMT == libc::S_IFIFO;
        let ucred = (is_fifo(&a) && is_fifo(&b) && a.st_uid == b.st_uid && a.st_gid == b.st_gid)
            .then_some(UCred {
                pid: 0,
                uid: a.st_uid,
                gid: a.st_gid,
            });
        self.add_connection_pair(input, output, ucred)
    }

    /// The connection with that ID, unless it was closed.
    pub fn link(&self, id: LinkId) -> Option<Link<U>> {
        self.0
            .links
            .borrow()
            .get(&id)
            .filter(|l| l.is_connected())
            .cloned()
    }

    /// All connections, oldest first.
    pub fn links(&self) -> Vec<Link<U>> {
        self.0.links.borrow().values().cloned().collect()
    }

    /// The descriptors of the sockets to call [`accept`](Self::accept) for.
    pub fn listen_fds(&self) -> Vec<RawFd> {
        self.0
            .sockets
            .borrow()
            .iter()
            .map(|s| s.fd.as_raw_fd())
            .collect()
    }

    /// Accepts one connection from a socket that is ready. `None` if there is none after all, or
    /// if it was refused.
    pub fn accept(&self, m: &mut M, listen_fd: RawFd) -> Result<Option<LinkId>> {
        self.reap(m);
        server_log!(self.shared(), "New incoming connection.");
        let fd = match accept4(listen_fd, SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC) {
            // SAFETY: the descriptor is new.
            Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
            Err(e) if errno_is_accept_again(e) => return Ok(None),
            Err(e) => {
                return Err(server_log_errno!(
                    self.shared(),
                    e,
                    "Failed to accept incoming socket"
                ));
            }
        };
        let Ok(id) = self.add_connection(fd) else {
            return Ok(None);
        };

        let connect = self.0.connect.borrow().clone();
        if let Some(f) = connect
            && let Some(link) = self.link(id)
            && let Err(e) = f(m, &link)
        {
            varlink_log_errno!(
                link.connection(),
                e,
                "Connection callback returned error, disconnecting client"
            );
            link.close();
            self.reap(m);
            return Ok(None);
        }
        Ok(Some(id))
    }

    /// Runs the disconnect function for connections that were closed, and forgets them.
    fn reap(&self, m: &mut M) {
        loop {
            let Some(id) = self.shared().closed.borrow_mut().pop() else {
                return;
            };
            let Some(link) = self.0.links.borrow_mut().remove(&id) else {
                continue;
            };
            let disconnect = self.0.disconnect.borrow().clone();
            if let Some(f) = disconnect {
                f(m, &link);
            }
            if self.0.exit_on_idle.get() && self.current_connections() == 0 {
                server_log!(self.shared(), "Exit-on-idle triggered.");
                self.0.exit.set(true);
            }
        }
    }

    /// Reads, writes and runs methods for a connection, as far as that goes without blocking.
    /// `revents` is what `poll()` returned for it. Returns whether it is still there.
    pub fn process(&self, m: &mut M, id: LinkId, revents: i16) -> bool {
        self.reap(m);
        if let Some(link) = self.link(id) {
            link.connection()
                .stream
                .handle_revents(PollFlags::from_bits_truncate(revents));

            link.0.more_to_do.set(true);
            for _ in 0..PROCESS_MAX {
                match self.process_step(m, &link) {
                    Ok(true) => {}
                    Ok(false) => {
                        link.0.more_to_do.set(false);
                        break;
                    }
                    Err(_) => link.connection().failed(),
                }
                if !link.is_connected() {
                    link.0.more_to_do.set(false);
                    break;
                }
            }
            link.release();
            drop(link);
            self.reap(m);
        }
        self.0.links.borrow().contains_key(&id)
    }

    fn process_step(&self, m: &mut M, link: &Link<U>) -> Result<bool> {
        fn step(link: &Link<impl Sized>, what: &str, r: Result<bool>) -> Result<bool> {
            r.inspect_err(|e| {
                log_debug_errno!(*e, "{}: {what} failed", link.description());
            })
        }

        let r = link.connection().write();
        if step(link, "Write", r)? {
            return Ok(true);
        }
        let r = self.dispatch_upgrade(m, link);
        if step(link, "Upgrade dispatch", r)? {
            return Ok(true);
        }
        let r = self.dispatch_method(m, link);
        if step(link, "Method dispatch", r)? {
            return Ok(true);
        }
        let r = link.connection().parse_message();
        if step(link, "Message parsing", r)? {
            return Ok(true);
        }
        let r = link.connection().read();
        if step(link, "Read", r)? {
            return Ok(true);
        }
        if link.connection().test_disconnect() {
            return Ok(true);
        }
        if link.connection().state() == State::PendingDisconnect {
            link.close();
            return Ok(true);
        }
        Ok(false)
    }

    fn dispatch_upgrade(&self, m: &mut M, link: &Link<U>) -> Result<bool> {
        {
            let v = link.connection();
            if v.state() != State::Upgrading || v.stream.has_buffered_output()? {
                return Ok(false);
            }
        }
        let fds = link.connection().take_upgrade_fds();
        link.close();
        let (input, output) = fds?;
        let upgrade = self.0.upgrade.borrow().clone().ok_or(Errno::ENOPKG)?;
        upgrade(m, link, input, output)?;
        Ok(true)
    }

    /// Closes the connection of a client that does not follow the protocol, or that we failed.
    fn fail(link: &Link<U>) {
        link.connection().set_state(State::ProcessingFailure);
        link.close();
    }

    fn dispatch_method(&self, m: &mut M, link: &Link<U>) -> Result<bool> {
        let (method, parameters, flags) = {
            let mut v = link.connection();
            if v.state() != State::IdleServer {
                return Ok(false);
            }
            let Some(current) = v.current.as_mut() else {
                return Ok(false);
            };
            let Ok((method, parameters, flags)) = parse_call(current) else {
                drop(v);
                Self::fail(link);
                return Err(Errno::EINVAL);
            };
            // Set already if the message is dispatched again.
            let parameters = v
                .current_parameters
                .get_or_insert_with(|| Rc::new(parameters))
                .clone();

            v.set_state(if flags.contains(MethodFlags::MORE) {
                State::ProcessingMethodMore
            } else if flags.contains(MethodFlags::ONEWAY) {
                State::ProcessingMethodOneway
            } else if flags.contains(MethodFlags::UPGRADE) {
                State::ProcessingMethodUpgrade
            } else {
                State::ProcessingMethod
            });
            v.stream.bounded_reads = flags.contains(MethodFlags::UPGRADE)
                || self.flags().contains(ServerFlags::UPGRADABLE);
            (method, parameters, flags)
        };

        if let Err(e) = self.run_method(m, link, &method, &parameters, flags)
            && link.connection().state().wants_reply()
        {
            Self::fail(link);
            return Err(e);
        }

        let mut v = link.connection();
        match v.state() {
            State::ProcessedMethod | State::ProcessingMethodOneway => {
                v.clear_current();
                v.set_state(State::IdleServer);
            }
            State::ProcessingMethod => v.set_state(State::PendingMethod),
            State::ProcessingMethodMore => v.set_state(State::PendingMethodMore),
            State::ProcessingMethodUpgrade => v.set_state(State::PendingMethodUpgrade),
            State::ProcessedMethodUpgrade => {
                v.clear_current();
                v.set_state(State::Upgrading);
            }
            // The method closed the connection.
            _ => {}
        }
        Ok(true)
    }

    /// Replies to a call, by way of a method or with an error. An error returned here means that
    /// there is no reply unless the state says otherwise.
    fn run_method(
        &self,
        m: &mut M,
        link: &Link<U>,
        method: &str,
        parameters: &Value,
        flags: MethodFlags,
    ) -> Result {
        let bound = self.0.methods.borrow().get(method).cloned();
        let callback: Method<M, U> = match (bound, method) {
            (Some(f), _) => f,
            (None, "org.varlink.service.GetInfo") => {
                let server = self.clone();
                Rc::new(move |_, link, parameters, _| server.get_info(link, parameters))
            }
            (None, "org.varlink.service.GetInterfaceDescription") => {
                let server = self.clone();
                Rc::new(move |_, link, parameters, _| {
                    server.get_interface_description(link, parameters)
                })
            }
            _ if link.connection().state().wants_reply() => {
                return link.error(
                    ERROR_METHOD_NOT_FOUND,
                    Builder::new().string("method", method),
                );
            }
            _ => return Ok(()),
        };

        if !Self::validate_call(link, method, parameters, flags)? {
            return Ok(());
        }

        link.0.deferred.set(false);
        let r = callback(m, link, parameters, flags);
        drop(callback);

        if !link.connection().state().wants_reply() {
            return Ok(());
        }
        if let Err(e) = r {
            varlink_log_errno!(
                link.connection(),
                e,
                "Callback for '{method}' returned error"
            );
            return link.error_errno(e);
        }
        let mut v = link.connection();
        if v.sentinel.is_some() {
            return v.dispatch_sentinel().inspect_err(|e| {
                varlink_log_errno!(v, *e, "Failed to process sentinel for method '{method}'");
            });
        }
        // One reference is that of the server, and one is ours.
        if !link.0.deferred.get() && Rc::strong_count(&link.0) <= 2 {
            return Err(varlink_log_errno!(
                v,
                Errno::EPROTO,
                "Callback for method '{method}' returned without enqueuing a reply or stashing connection, failing"
            ));
        }
        Ok(())
    }

    /// Checks a call against its definition. `false` if that failed, and the client was told if
    /// it wants to know.
    fn validate_call(
        link: &Link<U>,
        method: &str,
        parameters: &Value,
        flags: MethodFlags,
    ) -> Result<bool> {
        // The error for the client, which always comes back as an errno.
        let refuse = |error_id: &str, p: Builder| -> Result<bool> {
            let r = link.error(error_id, p);
            if link.connection().state().wants_reply() {
                r?;
            }
            Ok(false)
        };

        let mut v = link.connection();
        v.current_method = v.symbols.get(method).copied();
        let Some((interface, symbol)) = v.current_method else {
            varlink_log!(
                v,
                "No interface description defined for method '{method}', not validating."
            );
            return Self::refuse_duplicate(link, v);
        };
        let r = idl::varlink_idl_validate_method_call(interface, symbol, parameters, flags);
        let Err(e) = r else {
            return Self::refuse_duplicate(link, v);
        };

        if e.errno == Errno::EBADE {
            let missing_upgrade = symbol.symbol_flags & idl::REQUIRES_UPGRADE != 0
                && !flags.contains(MethodFlags::UPGRADE);
            varlink_log_errno!(
                v,
                e.errno,
                "Method {method}() called without '{}' flag, but flag needs to be set",
                if missing_upgrade { "upgrade" } else { "more" }
            );
            if v.state() != State::ProcessingMethod {
                return Ok(false);
            }
            drop(v);
            return refuse(
                if missing_upgrade {
                    ERROR_EXPECTED_UPGRADE
                } else {
                    ERROR_EXPECTED_MORE
                },
                Builder::new(),
            );
        }

        let bad_field = e.bad_field.as_deref();
        varlink_log_errno!(
            v,
            e.errno,
            "Parameters for method {method}() didn't pass validation on field '{}'",
            bad_field.unwrap_or("n/a")
        );
        if !v.state().wants_reply() {
            return Ok(false);
        }
        drop(v);
        refuse(
            ERROR_INVALID_PARAMETER,
            Builder::new().string("parameter", bad_field),
        )
    }

    /// Refuses a call that has a parameter twice. Upstream leaves that to the dispatcher, but
    /// objects here do not have both of them.
    fn refuse_duplicate(link: &Link<U>, v: RefMut<'_, Connection>) -> Result<bool> {
        let duplicate = v
            .current
            .as_ref()
            .and_then(|m| m.duplicate.as_ref())
            .and_then(|d| d.last())
            .cloned();
        let Some(key) = duplicate else {
            return Ok(true);
        };
        varlink_log!(v, "Duplicate object field '{key}'.");
        if !v.state().wants_reply() {
            return Ok(false);
        }
        drop(v);
        let r = link.error_invalid_parameter_name(&key);
        if link.connection().state().wants_reply() {
            r?;
        }
        Ok(false)
    }

    fn get_info(&self, link: &Link<U>, parameters: &Value) -> Result {
        link.dispatch_empty(parameters)?;
        let info = self.0.info.borrow();
        link.reply(
            Builder::new()
                .string("vendor", info.vendor.as_str())
                .string("product", info.product.as_str())
                .string("version", info.version.as_str())
                .string("url", info.url.as_str())
                .strv("interfaces", self.0.interfaces.borrow().keys()),
        )
    }

    fn get_interface_description(&self, link: &Link<U>, parameters: &Value) -> Result {
        #[derive(Default)]
        struct Parameters {
            interface: Option<String>,
        }
        static TABLE: &[DispatchField<Parameters>] = crate::dispatch_table! { Parameters;
            "interface", json::VariantType::String, json::dispatch_string, interface, json::MANDATORY;
        };
        let mut p = Parameters::default();
        link.dispatch(parameters, TABLE, &mut p)?;
        let name = p.interface.unwrap_or_default();

        let interface = self.0.interfaces.borrow().get(name.as_str()).copied();
        match interface {
            Some(i) => link.reply(Builder::new().string("description", idl::format(i).as_str())),
            None => link.error(
                ERROR_INTERFACE_NOT_FOUND,
                Builder::new().string("interface", name.as_str()),
            ),
        }
    }

    /// What to poll: the listening sockets and all connections, the latter even if there are no
    /// events to wait for at the moment.
    pub fn poll_items(&self) -> Vec<PollItem> {
        let mut items: Vec<PollItem> = self
            .listen_fds()
            .into_iter()
            .map(|fd| PollItem {
                source: Source::Listen,
                fd,
                events: libc::POLLIN,
            })
            .collect();
        for (id, link) in &*self.0.links.borrow() {
            let Ok((input, output)) = link.fds() else {
                continue;
            };
            let source = Source::Link(*id);
            let events = link.events();
            if input == output {
                items.push(PollItem {
                    source,
                    fd: input,
                    events,
                });
            } else {
                items.push(PollItem {
                    source,
                    fd: input,
                    events: events & libc::POLLIN,
                });
                items.push(PollItem {
                    source,
                    fd: output,
                    events: events & libc::POLLOUT,
                });
            }
        }
        items
    }

    /// Connections to [`process`](Self::process) without waiting for an event.
    pub fn ready_links(&self) -> Vec<LinkId> {
        self.0
            .links
            .borrow()
            .iter()
            .filter(|(_, l)| l.ready())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Whether there is anything to do right away: connections that are ready, or ones that were
    /// closed and whose disconnect function has not run yet.
    pub fn ready(&self) -> bool {
        !self.shared().closed.borrow().is_empty() || !self.ready_links().is_empty()
    }

    /// Waits for something to happen, at most `timeout` microseconds, and deals with it. `false`
    /// if the timeout elapsed.
    pub fn run_once(&self, m: &mut M, timeout: Usec) -> Result<bool> {
        self.reap(m);
        let ready = self.ready_links();
        if !ready.is_empty() {
            for id in ready {
                self.process(m, id, 0);
            }
            return Ok(true);
        }

        let items = self.poll_items();
        let mut fds: Vec<PollFd<'_>> = items
            .iter()
            .map(|i| PollFd::new(borrow(i.fd), PollFlags::from_bits_truncate(i.events)))
            .collect();
        let timeout = (timeout != USEC_INFINITY).then(|| {
            TimeSpec::new(
                (timeout / 1_000_000) as i64,
                (timeout % 1_000_000 * 1000) as i64,
            )
        });
        match ppoll(&mut fds, timeout, None) {
            Ok(0) => return Ok(false),
            Ok(_) => {}
            Err(Errno::EINTR) => return Ok(true),
            Err(e) => return Err(e),
        }
        for (item, fd) in items.iter().zip(&fds) {
            let revents = fd.revents().unwrap_or(PollFlags::empty());
            if revents.is_empty() {
                continue;
            }
            match item.source {
                Source::Listen => {
                    self.accept(m, item.fd)?;
                }
                Source::Link(id) => {
                    self.process(m, id, revents.bits());
                }
            }
        }
        Ok(true)
    }

    /// Makes [`run`](Self::run) return.
    pub fn exit(&self) {
        self.0.exit.set(true);
    }

    /// Whether to [`exit`](Self::exit) once the last connection is closed.
    pub fn set_exit_on_idle(&self, b: bool) {
        self.0.exit_on_idle.set(b);
    }

    /// Serves until [`exit`](Self::exit) is called, then closes all connections after having
    /// written what they have left. For programs that do nothing else.
    pub fn run(&self, m: &mut M) -> Result {
        while !self.0.exit.get() {
            self.run_once(m, USEC_INFINITY)?;
        }
        self.0.exit.set(false);
        for link in self.links() {
            let _ = link.flush();
            link.close();
        }
        self.reap(m);
        Ok(())
    }

    /// Serves whoever [`listen_auto`](Self::listen_auto) finds, until the last connection is
    /// closed. For programs that were started to do this.
    pub fn loop_auto(&self, m: &mut M) -> Result {
        let mut signals = SigSet::empty();
        if self.flags().contains(ServerFlags::HANDLE_SIGINT) {
            signals.add(Signal::SIGINT);
        }
        if self.flags().contains(ServerFlags::HANDLE_SIGTERM) {
            signals.add(Signal::SIGTERM);
        }
        self.set_exit_on_idle(true);
        self.listen_auto()?;
        if signals == SigSet::empty() {
            return self.run(m);
        }

        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&signals), None)?;
        let signal_fd =
            SignalFd::with_flags(&signals, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
        while !self.0.exit.get() {
            // One descriptor more than run_once() knows about, so wait here.
            if !self.ready() {
                let items = self.poll_items();
                let mut fds: Vec<PollFd<'_>> = items
                    .iter()
                    .map(|i| PollFd::new(borrow(i.fd), PollFlags::from_bits_truncate(i.events)))
                    .collect();
                fds.push(PollFd::new(
                    borrow(signal_fd.as_raw_fd()),
                    PollFlags::POLLIN,
                ));
                match ppoll(&mut fds, None, None) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(e) => return Err(e),
                }
                if fds
                    .last()
                    .and_then(PollFd::revents)
                    .is_some_and(|r| r.contains(PollFlags::POLLIN))
                {
                    self.exit();
                }
            }
            self.run_once(m, 0)?;
        }
        self.run(m)
    }

    /// The listening sockets as lines for the state of a service manager that is about to
    /// execute itself again. `dup` puts a copy of a descriptor where it survives that, and
    /// returns its number.
    pub fn serialize(
        &self,
        name: Option<&str>,
        mut dup: impl FnMut(BorrowedFd<'_>) -> Result<RawFd>,
    ) -> Result<String> {
        let prefix = match name {
            Some(name) => format!("varlink-server-{name}"),
            None => "varlink-server".to_owned(),
        };
        let mut out = String::new();
        for s in &*self.0.sockets.borrow() {
            let Some(address) = &s.address else {
                return Err(Errno::EINVAL);
            };
            let copy = dup(borrow(s.fd.as_raw_fd()))?;
            out.push_str(&format!(
                "{prefix}-socket-address={address} varlink-server-socket-fd={copy}\n"
            ));
        }
        Ok(out)
    }

    /// Takes over a socket from one such line, without the prefix up to "socket-address=".
    /// `take` finds the descriptor for its number.
    pub fn deserialize_one(
        &self,
        value: &str,
        take: impl FnOnce(&str) -> Result<OwnedFd>,
    ) -> Result {
        let Some(v) = value.strip_prefix("socket-address=") else {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Invalid varlink server serialization entry: {value}"
            ));
        };
        let (address, rest) = v.split_once(' ').unwrap_or((v, ""));
        if address.is_empty() {
            return Err(server_log_errno!(
                self.shared(),
                Errno::ENODATA,
                "Failed to extract socket address from varlink serialization: {value}"
            ));
        }
        let Some(fd) = rest.strip_prefix("varlink-server-socket-fd=") else {
            return Err(server_log_errno!(
                self.shared(),
                Errno::EBADF,
                "Got varlink serialization without socket fd, refusing"
            ));
        };
        let fd = take(fd).inspect_err(|e| {
            server_log_errno!(self.shared(), *e, "Failed to deserialize varlink socket fd");
        })?;
        self.add_socket(fd, Some(address.to_owned()));
        Ok(())
    }
}

/// Whether the program was started to serve Varlink on a descriptor from socket activation, or
/// by way of `$SYSTEMD_VARLINK_LISTEN`. `EISCONN` for a kind of socket `flags` do not allow.
pub fn invocation(flags: InvocationFlags) -> Result<bool> {
    if secure_getenv("SYSTEMD_VARLINK_LISTEN").is_some() {
        return Ok(true);
    }
    let names = sd_listen_fds_with_names(false)?;
    if names.len() > 1 {
        return Err(Errno::ETOOMANYREFS);
    }
    if names != ["varlink"] {
        return Ok(false);
    }
    if flags.is_all() {
        return Ok(true);
    }
    let kind = if socket_is_listening(SD_LISTEN_FDS_START)? {
        InvocationFlags::ALLOW_LISTEN
    } else {
        InvocationFlags::ALLOW_ACCEPT
    };
    if !flags.contains(kind) {
        return Err(Errno::EISCONN);
    }
    Ok(true)
}
