//! The connection (sd-bus.c): opening, sending, calling and processing.
//!
//! Nothing here blocks except `call()`, `wait()`, `flush()` and what is built on them. An event loop
//! polls `fd()` for `events()` until `timeout()`, asking for all three again after every call into
//! the connection, and then calls `process()` until it reports to be idle.

use crate::bus_internal::*;
use crate::bus_message::{Message, MessageContext, MessageType};
use crate::bus_protocol::*;
use crate::bus_type::*;
use crate::error::{BusResult, Error};
use crate::names;
use crate::sys::{self, SockAddr};
use indexmap::IndexMap;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::fd_util::fd_get_path;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::unhexchar;
use sd_basic::hostname_util::{
    ValidHostnameFlags, hostname_is_valid, machine_spec_valid, split_user_at_host,
};
use sd_basic::id128::Id128;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now, parse_sec, usec_add};
use sd_basic::user_util::getusername_malloc;
use sd_basic::{Errno, Result, log_debug};
use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::process::Child;
use std::rc::{Rc, Weak};

pub const DEFAULT_SYSTEM_BUS_ADDRESS: &str = "unix:path=/run/dbus/system_bus_socket";

/// As in the reference implementation.
pub const BUS_DEFAULT_TIMEOUT: Usec = 25 * USEC_PER_SEC;

const COOKIE_CYCLED: u64 = 1 << 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BusState {
    Unset,
    /// Waiting for the socket to appear.
    WatchBind,
    /// The kernel's connect() is not finished.
    Opening,
    Authenticating,
    /// Waiting for the reply to Hello().
    Hello,
    Running,
    /// Telling everybody who still waits for something that the connection is gone.
    Closing,
    Closed,
}

impl BusState {
    fn is_open(self) -> bool {
        self > Self::Unset && self < Self::Closing
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Unset => "UNSET",
            Self::WatchBind => "WATCH_BIND",
            Self::Opening => "OPENING",
            Self::Authenticating => "AUTHENTICATING",
            Self::Hello => "HELLO",
            Self::Running => "RUNNING",
            Self::Closing => "CLOSING",
            Self::Closed => "CLOSED",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BusAuth {
    External,
    Anonymous,
}

/// What the kernel says about the other end of the socket, as of when it connected.
#[derive(Debug, Default)]
pub struct PeerCreds {
    pub ucred: Option<libc::ucred>,
    pub label: Option<String>,
    pub groups: Option<Vec<libc::gid_t>>,
    pub pidfd: Option<OwnedFd>,
    /// The address the peer bound its socket to, sd-bus puts its name and description there.
    pub sockaddr: Vec<u8>,
}

/// What one round of `process()` came up with.
#[derive(Debug)]
pub enum Processed {
    /// Nothing, wait for events before trying again.
    Idle,
    /// Something, but nothing the caller has to know.
    Progress,
    /// A message for the caller to dispatch: a call, a signal, or a reply. Replies carry the cookie
    /// `send_with_reply()` returned, whether they came from the peer, from a timeout or from the
    /// connection breaking down.
    Message(Message),
}

pub(crate) struct Inner {
    pub weak: WeakBus,

    pub state: BusState,
    pub input_fd: Option<Rc<OwnedFd>>,
    pub output_fd: Option<Rc<OwnedFd>>,
    pub inotify_fd: Option<OwnedFd>,
    pub inotify_watches: Vec<libc::c_int>,
    exit_errno: Option<Errno>,

    pub can_fds: bool,
    pub accept_fd: bool,
    pub bus_client: bool,
    pub is_server: bool,
    pub anonymous_auth: bool,
    pub prefer_readv: bool,
    pub prefer_writev: bool,
    pub trusted: bool,
    pub is_local: bool,
    pub watch_bind: bool,
    pub is_monitor: bool,
    pub attach_timestamp: bool,
    pub connected_signal: bool,
    allow_interactive_authorization: bool,

    pub runtime_scope: Option<RuntimeScope>,
    pub description: Option<String>,
    pub patch_sender: Option<String>,

    pub rbuffer: Vec<u8>,
    pub rqueue: VecDeque<Message>,
    wqueue: VecDeque<Message>,
    windex: usize,
    /// Messages that turned up while a blocking call was waiting for something else.
    undispatched: VecDeque<Message>,

    cookie: u64,
    pub read_counter: u64,
    hello_cookie: Option<u64>,
    /// When a reply is overdue, relative to the start until the connection is up. 0 is never.
    reply_callbacks: IndexMap<u64, Usec>,
    timeouts: BTreeSet<(Usec, u64)>,

    pub unique_name: Option<String>,
    pub server_id: Id128,

    pub sockaddr: SockAddr,
    pub nspid: libc::pid_t,
    pub machine: Option<String>,
    address: Option<String>,
    address_index: usize,
    pub connect_as_uid: Option<libc::uid_t>,
    pub connect_as_gid: Option<libc::gid_t>,
    pub last_connect_error: Option<Errno>,
    pub exec_path: Option<String>,
    pub exec_argv: Vec<String>,
    pub busexec: Option<Child>,

    pub auth: Option<BusAuth>,
    pub auth_buffer: Vec<u8>,
    pub auth_rbegin: usize,
    pub auth_timeout: Usec,

    pub peer: Option<Rc<PeerCreds>>,
    pub creds_mask: u64,

    pub fds: Vec<OwnedFd>,
    pub got_ctrunc: bool,

    method_call_timeout: Usec,
}

/// A connection. Clones refer to the same one, it is closed when the last one goes away.
#[derive(Clone)]
pub struct Bus(Rc<RefCell<Inner>>);

/// Does not keep the connection open.
#[derive(Clone, Default)]
pub struct WeakBus(Weak<RefCell<Inner>>);

impl WeakBus {
    pub fn upgrade(&self) -> Option<Bus> {
        self.0.upgrade().map(Bus)
    }
}

impl PartialEq for Bus {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Bus {}

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.try_borrow() {
            Ok(b) => write!(f, "Bus({:?}, {:?})", b.description(), b.state),
            Err(_) => f.write_str("Bus"),
        }
    }
}

macro_rules! setter {
    ($($(#[$meta:meta])* $name:ident($field:ident: $t:ty);)*) => {$(
        $(#[$meta])*
        pub fn $name(&self, $field: $t) -> Result {
            let mut b = self.0.borrow_mut();
            if b.state != BusState::Unset {
                return Err(Errno::EPERM);
            }
            b.$field = $field.into();
            Ok(())
        }
    )*};
}

impl Bus {
    /// A connection yet to be configured with the `set_*()` functions and then started.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(Rc::new_cyclic(|weak| {
            RefCell::new(Inner {
                weak: WeakBus(weak.clone()),
                state: BusState::Unset,
                input_fd: None,
                output_fd: None,
                inotify_fd: None,
                inotify_watches: Vec::new(),
                exit_errno: None,
                can_fds: false,
                accept_fd: true,
                bus_client: false,
                is_server: false,
                anonymous_auth: false,
                prefer_readv: false,
                prefer_writev: false,
                trusted: false,
                is_local: false,
                watch_bind: false,
                is_monitor: false,
                attach_timestamp: false,
                connected_signal: false,
                allow_interactive_authorization: false,
                runtime_scope: None,
                description: None,
                patch_sender: None,
                rbuffer: Vec::new(),
                rqueue: VecDeque::new(),
                wqueue: VecDeque::new(),
                windex: 0,
                undispatched: VecDeque::new(),
                cookie: 0,
                read_counter: 0,
                hello_cookie: None,
                reply_callbacks: IndexMap::new(),
                timeouts: BTreeSet::new(),
                unique_name: None,
                server_id: Id128::NULL,
                sockaddr: SockAddr::unspec(),
                nspid: 0,
                machine: None,
                address: None,
                address_index: 0,
                connect_as_uid: None,
                connect_as_gid: None,
                last_connect_error: None,
                exec_path: None,
                exec_argv: Vec::new(),
                busexec: None,
                auth: None,
                auth_buffer: Vec::new(),
                auth_rbegin: 0,
                auth_timeout: 0,
                peer: None,
                creds_mask: crate::bus_creds::SD_BUS_CREDS_WELL_KNOWN_NAMES
                    | crate::bus_creds::SD_BUS_CREDS_UNIQUE_NAME,
                fds: Vec::new(),
                got_ctrunc: false,
                method_call_timeout: 0,
            })
        }))
    }

    pub fn downgrade(&self) -> WeakBus {
        WeakBus(Rc::downgrade(&self.0))
    }

    pub(crate) fn inner(&self) -> std::cell::RefMut<'_, Inner> {
        self.0.borrow_mut()
    }

    // Configuration

    setter! {
        /// Several addresses may be given, separated by semicolons. The first that works is used.
        set_address(address: String);
        /// Whether the peer is a bus, which wants a Hello(), or another program.
        set_bus_client(bus_client: bool);
        /// Whether file descriptors are accepted, which is the default.
        negotiate_fds(accept_fd: bool);
        set_anonymous(anonymous_auth: bool);
        set_trusted(trusted: bool);
        set_description(description: String);
        /// Waits for the socket to appear in the file system if it is not there yet.
        set_watch_bind(watch_bind: bool);
        /// Has `process()` return a local signal when the connection is up.
        set_connected_signal(connected_signal: bool);
        set_runtime_scope(runtime_scope: RuntimeScope);
    }

    pub fn set_fd(&self, fd: OwnedFd) -> Result {
        let fd = Rc::new(fd);
        self.set_fds_shared(fd.clone(), fd)
    }

    pub fn set_fds(&self, input_fd: OwnedFd, output_fd: OwnedFd) -> Result {
        self.set_fds_shared(Rc::new(input_fd), Rc::new(output_fd))
    }

    fn set_fds_shared(&self, input_fd: Rc<OwnedFd>, output_fd: Rc<OwnedFd>) -> Result {
        let mut b = self.inner();
        if b.state != BusState::Unset {
            return Err(Errno::EPERM);
        }
        b.input_fd = Some(input_fd);
        b.output_fd = Some(output_fd);
        Ok(())
    }

    pub fn set_exec(&self, path: &str, argv: &[&str]) -> Result {
        let mut b = self.inner();
        if b.state != BusState::Unset {
            return Err(Errno::EPERM);
        }
        b.exec_path = Some(path.into());
        b.exec_argv = argv.iter().map(|s| (*s).into()).collect();
        Ok(())
    }

    pub fn set_server(&self, server_id: Id128) -> Result {
        let mut b = self.inner();
        if b.state != BusState::Unset {
            return Err(Errno::EPERM);
        }
        b.is_server = true;
        b.server_id = server_id;
        Ok(())
    }

    /// Whether this connection only listens. Can be changed at any time.
    pub fn set_monitor(&self, b: bool) {
        self.inner().is_monitor = b;
    }

    pub fn negotiate_timestamp(&self, b: bool) {
        self.inner().attach_timestamp = b;
    }

    /// What `Message::creds()` contains. The names are always part of it, matching needs them.
    pub fn negotiate_creds(&self, b: bool, mask: u64) -> Result {
        if mask & !crate::bus_creds::SD_BUS_CREDS_ALL != 0 {
            return Err(Errno::EINVAL);
        }
        let mut bus = self.inner();
        if matches!(bus.state, BusState::Closing | BusState::Closed) {
            return Err(Errno::ENOTCONN);
        }
        if b {
            bus.creds_mask |= mask;
        } else {
            bus.creds_mask &= !mask;
        }
        bus.creds_mask |= crate::bus_creds::SD_BUS_CREDS_WELL_KNOWN_NAMES
            | crate::bus_creds::SD_BUS_CREDS_UNIQUE_NAME;
        Ok(())
    }

    /// The sender to put into messages that have none, for connections without a bus in between.
    pub fn set_sender(&self, sender: Option<&str>) -> Result {
        if sender.is_some_and(|s| !service_name_is_valid(s)) {
            return Err(Errno::EINVAL);
        }
        self.inner().patch_sender = sender.map(Into::into);
        Ok(())
    }

    pub fn set_allow_interactive_authorization(&self, b: bool) {
        self.inner().allow_interactive_authorization = b;
    }

    pub fn set_method_call_timeout(&self, usec: Usec) {
        self.inner().method_call_timeout = usec;
    }

    pub fn method_call_timeout(&self) -> Usec {
        self.inner().method_call_timeout()
    }

    // Opening

    /// Starts connecting. Whether that works out shows later, in `process()`.
    pub fn start(&self) -> Result {
        self.inner().start()
    }

    fn open_with(description: Option<&str>, f: impl FnOnce(&mut Inner) -> Result) -> Result<Self> {
        let bus = Self::new();
        {
            let mut b = bus.inner();
            b.description = description.map(Into::into);
            f(&mut b)?;
            b.bus_client = true;
            b.start()?;
        }
        Ok(bus)
    }

    /// `sd_bus_open()`: the bus that started this program, or the one of the scope it runs in.
    pub fn open() -> Result<Self> {
        match secure_getenv("DBUS_STARTER_BUS_TYPE").as_deref() {
            Some("system") => return Self::open_system(),
            Some("session" | "user") => return Self::open_user(),
            _ => (),
        }

        let Some(e) = secure_getenv("DBUS_STARTER_ADDRESS") else {
            return if crate::bus_creds::cgroup_owner_uid_of_self().is_some() {
                Self::open_user()
            } else {
                Self::open_system()
            };
        };
        Self::open_address(&e)
    }

    /// A connection to the bus at `address`, which is not trusted.
    pub fn open_address(address: &str) -> Result<Self> {
        Self::open_with(None, |b| {
            b.address = Some(address.into());
            b.creds_mask |= crate::bus_creds::CREDS_FOR_ACCESS_CONTROL;
            Ok(())
        })
    }

    pub fn open_system() -> Result<Self> {
        Self::open_system_with_description(None)
    }

    pub fn open_system_with_description(description: Option<&str>) -> Result<Self> {
        Self::open_with(description, |b| {
            b.set_address_system();
            b.creds_mask |= crate::bus_creds::CREDS_FOR_ACCESS_CONTROL;
            b.is_local = true;
            Ok(())
        })
    }

    pub fn open_user() -> Result<Self> {
        Self::open_user_with_description(None)
    }

    /// ENOMEDIUM if there is no hint where the user bus is.
    pub fn open_user_with_description(description: Option<&str>) -> Result<Self> {
        Self::open_with(description, |b| {
            b.set_address_user()?;
            b.trusted = true;
            b.is_local = true;
            Ok(())
        })
    }

    /// Over ssh, `host` is as for systemctl -H: `[user@]host[:port][/container]`.
    pub fn open_system_remote(host: &str) -> Result<Self> {
        Self::open_with(None, |b| {
            b.address = Some(address_system_remote(host)?);
            b.runtime_scope = Some(RuntimeScope::System);
            Ok(())
        })
    }

    /// In a container, `user_and_machine` is as for systemctl -M: `[[user]@]container`.
    pub fn open_system_machine(user_and_machine: &str) -> Result<Self> {
        if machine_spec_is_current_identity(user_and_machine) {
            return Self::open_system();
        }
        Self::open_machine(RuntimeScope::System, user_and_machine)
    }

    pub fn open_user_machine(user_and_machine: &str) -> Result<Self> {
        if machine_spec_is_current_identity(user_and_machine)
            && (secure_getenv("DBUS_SESSION_BUS_ADDRESS").is_some()
                || secure_getenv("XDG_RUNTIME_DIR").is_some())
        {
            return Self::open_user();
        }
        Self::open_machine(RuntimeScope::User, user_and_machine)
    }

    fn open_machine(scope: RuntimeScope, user_and_machine: &str) -> Result<Self> {
        if !machine_spec_valid(user_and_machine) {
            return Err(Errno::EINVAL);
        }
        Self::open_with(None, |b| {
            b.address = Some(address_machine(scope, user_and_machine)?);
            b.runtime_scope = Some(scope);
            b.trusted = scope == RuntimeScope::User;
            Ok(())
        })
    }

    pub fn set_address_system(&self) {
        self.inner().set_address_system();
    }

    pub fn set_address_user(&self) -> Result {
        self.inner().set_address_user()
    }

    pub fn set_address_system_remote(&self, host: &str) -> Result {
        self.inner().address = Some(address_system_remote(host)?);
        Ok(())
    }

    pub fn set_address_machine(&self, scope: RuntimeScope, machine: &str) -> Result {
        self.inner().address = Some(address_machine(scope, machine)?);
        Ok(())
    }

    // State

    pub fn state(&self) -> BusState {
        self.inner().state
    }

    pub fn is_open(&self) -> bool {
        self.inner().state.is_open()
    }

    pub fn is_ready(&self) -> bool {
        self.inner().state == BusState::Running
    }

    pub fn is_bus_client(&self) -> bool {
        self.inner().bus_client
    }

    pub fn is_server(&self) -> bool {
        self.inner().is_server
    }

    pub fn is_monitor(&self) -> bool {
        self.inner().is_monitor
    }

    /// Whether everybody who can connect may do everything. Methods then do not check privileges.
    pub fn is_trusted(&self) -> bool {
        self.inner().trusted
    }

    /// `None` before the connection is up, and always without a bus.
    pub fn unique_name(&self) -> Option<String> {
        self.inner().unique_name.clone()
    }

    /// `sd_bus_get_unique_name()`: waits for the connection if need be.
    pub fn get_unique_name(&self) -> Result<String> {
        let mut b = self.inner();
        if !b.bus_client {
            return Err(Errno::EINVAL);
        }
        b.ensure_running()?;
        b.unique_name.clone().ok_or(Errno::ENODATA)
    }

    /// Waits for the connection if need be.
    pub fn bus_id(&self) -> Result<Id128> {
        let mut b = self.inner();
        b.ensure_running()?;
        Ok(b.server_id)
    }

    pub fn description(&self) -> Option<String> {
        self.inner().description()
    }

    pub fn scope(&self) -> Option<RuntimeScope> {
        self.inner().runtime_scope
    }

    pub fn address(&self) -> Option<String> {
        self.inner().address.clone()
    }

    pub fn creds_mask(&self) -> u64 {
        self.inner().creds_mask
    }

    /// The other end of the connection. `None` before it was made.
    pub fn peer_creds(&self) -> Option<Rc<PeerCreds>> {
        self.inner().peer.clone()
    }

    pub fn n_queued_read(&self) -> usize {
        self.inner().rqueue.len()
    }

    pub fn n_queued_write(&self) -> usize {
        self.inner().wqueue.len()
    }

    /// How many replies are outstanding.
    pub fn pending_method_calls(&self) -> usize {
        let b = self.inner();
        if b.state.is_open() {
            b.reply_callbacks.len()
        } else {
            0
        }
    }

    /// Whether descriptors get through. `None` as long as that is not negotiated yet.
    pub fn can_send_fds(&self) -> Option<bool> {
        let b = self.inner();
        if b.is_monitor || !b.accept_fd {
            return Some(false);
        }
        (b.state == BusState::Running).then_some(b.can_fds)
    }

    /// `sd_bus_can_send()`: whether a type can be sent, waits for the negotiation if need be.
    pub fn can_send(&self, type_: u8) -> Result<bool> {
        let mut b = self.inner();
        if b.state == BusState::Unset {
            return Err(Errno::ENOTCONN);
        }
        if b.is_monitor {
            return Ok(false);
        }
        if type_ == SD_BUS_TYPE_UNIX_FD {
            if !b.accept_fd {
                return Ok(false);
            }
            b.ensure_running()?;
            return Ok(b.can_fds);
        }
        Ok(bus_type_is_valid(type_))
    }

    pub(crate) fn message_context(&self) -> MessageContext {
        self.inner().message_context()
    }

    // Event loop integration

    /// EPERM if input and output are different, see `fds()`.
    pub fn fd(&self) -> Result<RawFd> {
        match self.fds()? {
            (i, o) if i == o => Ok(i),
            _ => Err(Errno::EPERM),
        }
    }

    /// Where to poll for POLLIN and where for POLLOUT.
    pub fn fds(&self) -> Result<(RawFd, RawFd)> {
        let b = self.inner();
        if b.state == BusState::Closed {
            return Err(Errno::ENOTCONN);
        }
        if let Some(fd) = &b.inotify_fd {
            return Ok((fd.as_raw_fd(), fd.as_raw_fd()));
        }
        match (&b.input_fd, &b.output_fd) {
            (Some(i), Some(o)) => Ok((i.as_raw_fd(), o.as_raw_fd())),
            _ => Err(Errno::ENOTCONN),
        }
    }

    /// What to poll for, POLLIN and POLLOUT.
    pub fn events(&self) -> Result<libc::c_short> {
        self.inner().events()
    }

    /// When to call `process()` even without an event: a CLOCK_MONOTONIC time, 0 for right away,
    /// USEC_INFINITY for never.
    pub fn timeout(&self) -> Result<Usec> {
        self.inner().timeout()
    }

    /// Does one thing that can be done without blocking. An error means that the connection is
    /// unusable, ECONNRESET that it is closed.
    pub fn process(&self) -> Result<Processed> {
        self.inner().process()
    }

    /// Waits until `process()` has something to do, or for `timeout_usec`. Returns whether it has.
    pub fn wait(&self, timeout_usec: Usec) -> Result<bool> {
        self.inner().wait(timeout_usec)
    }

    /// Waits until everything that was sent is on its way.
    pub fn flush(&self) -> Result {
        self.inner().flush()
    }

    pub fn close(&self) {
        self.inner().close();
    }

    /// For an error outside of `process()`: fails outstanding calls and reports the disconnect from
    /// there.
    pub fn enter_closing(&self, e: Errno) {
        self.inner().enter_closing(e);
    }

    /// `sd_bus_flush_close_unref()`
    pub fn flush_close(&self) {
        let mut b = self.inner();
        // A program at the other end is asked to quit first, waiting for it could take forever.
        b.terminate_busexec();
        let _ = b.flush();
        b.close();
    }

    /// Waits until the connection is up.
    pub fn ensure_running(&self) -> Result {
        self.inner().ensure_running()
    }

    // Sending

    /// Sends a message nobody waits for a reply to. Never blocks, what does not fit into the socket
    /// is queued. Returns the cookie.
    pub fn send(&self, m: Message) -> Result<u64> {
        self.inner().send(m, false).map(|m| m.cookie())
    }

    /// `sd_bus_send_to()`
    pub fn send_to(&self, mut m: Message, destination: &str) -> Result<u64> {
        if m.destination() != Some(destination) {
            m.set_destination(destination)?;
        }
        self.send(m)
    }

    /// `sd_bus_call_async()`: the reply comes out of `process()` with the returned cookie as its
    /// reply cookie. Without one within `usec` it is an error reply. 0 is the default timeout,
    /// USEC_INFINITY none.
    pub fn send_with_reply(&self, m: Message, usec: Usec) -> Result<u64> {
        self.inner().call_async(m, usec)
    }

    /// Forgets about a pending call. If a reply comes it is still returned by `process()`.
    pub fn cancel_reply(&self, cookie: u64) {
        self.inner().take_reply_callback(cookie);
    }

    pub fn is_reply_pending(&self, cookie: u64) -> bool {
        self.inner().reply_callbacks.contains_key(&cookie)
    }

    /// Sends a call and waits for the reply. Other messages that come in meanwhile are left for
    /// `process()`.
    pub fn call(&self, m: Message, usec: Usec) -> BusResult<Message> {
        self.inner().call(m, usec)
    }

    /// Has `process()` return a message once more, for one that could not be dealt with right away.
    pub fn enqueue_for_read(&self, m: Message) -> Result {
        let mut b = self.inner();
        if !m.is_sealed() {
            return Err(Errno::EINVAL);
        }
        if !b.state.is_open() {
            return Err(Errno::ENOTCONN);
        }
        b.rqueue_make_room()?;
        b.rqueue.push_back(m);
        Ok(())
    }
}

impl Inner {
    pub fn message_context(&self) -> MessageContext {
        MessageContext {
            bus: self.weak.clone(),
            allow_fds: self.can_fds || !matches!(self.state, BusState::Hello | BusState::Running),
            allow_interactive_authorization: self.allow_interactive_authorization,
        }
    }

    pub fn description(&self) -> Option<String> {
        self.description
            .clone()
            .or_else(|| self.runtime_scope.map(|s| s.as_str().into()))
    }

    pub fn method_call_timeout(&mut self) -> Usec {
        if self.method_call_timeout == 0 {
            self.method_call_timeout = secure_getenv("SYSTEMD_BUS_TIMEOUT")
                .and_then(|e| parse_sec(&e).ok())
                .filter(|u| *u != 0)
                .unwrap_or(BUS_DEFAULT_TIMEOUT);
        }
        self.method_call_timeout
    }

    /// To put after the word "bus" in log messages.
    pub fn spaced_description(&self) -> String {
        self.description
            .as_ref()
            .map(|d| format!(" {d}"))
            .unwrap_or_default()
    }

    pub fn set_state(&mut self, state: BusState) {
        if state == self.state {
            return;
        }
        log_debug!(
            "Bus {}: changing state {} {} {}",
            self.description.as_deref().unwrap_or("n/a"),
            self.state.as_str(),
            glyph(Glyph::ArrowRight),
            state.as_str()
        );
        self.state = state;
    }

    fn set_address_system(&mut self) {
        self.address = Some(
            secure_getenv("DBUS_SYSTEM_BUS_ADDRESS")
                .unwrap_or_else(|| DEFAULT_SYSTEM_BUS_ADDRESS.into()),
        );
        self.runtime_scope = Some(RuntimeScope::System);
    }

    fn set_address_user(&mut self) -> Result {
        let a = match secure_getenv("DBUS_SESSION_BUS_ADDRESS") {
            Some(a) => a,
            None => {
                let e = secure_getenv("XDG_RUNTIME_DIR").ok_or_else(|| {
                    log_debug!("sd-bus: $XDG_RUNTIME_DIR not set, cannot connect to user bus.");
                    Errno::ENOMEDIUM
                })?;
                format!("unix:path={}/bus", bus_address_escape(&e))
            }
        };
        self.address = Some(a);
        self.runtime_scope = Some(RuntimeScope::User);
        Ok(())
    }

    fn start(&mut self) -> Result {
        if self.state != BusState::Unset {
            return Err(Errno::EPERM);
        }
        self.set_state(BusState::Opening);

        if self.is_server && self.bus_client {
            return Err(Errno::EINVAL);
        }

        let r = if let (Some(i), Some(o)) = (&self.input_fd, &self.output_fd) {
            let path = |fd: &OwnedFd| fd_get_path(fd.as_fd()).unwrap_or_else(|_| "???".into());
            let (pi, po) = (path(i), path(o));
            log_debug!(
                "sd-bus: starting bus{} on fds {}/{} ({pi}, {po})...",
                self.spaced_description(),
                i.as_raw_fd(),
                o.as_raw_fd()
            );
            sys::fd_prepare(i.as_fd())
                .and_then(|()| sys::fd_prepare(o.as_fd()))
                .and_then(|()| self.socket_take_fd())
        } else if self.address.is_some()
            || self.sockaddr.family() != libc::AF_UNSPEC
            || self.exec_path.is_some()
            || self.machine.is_some()
        {
            self.start_address()
        } else {
            return Err(Errno::EINVAL);
        };
        if let Err(e) = r {
            self.close();
            return Err(e);
        }

        if self.bus_client {
            let m = Message::new_method_call(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "Hello",
            )?;
            self.hello_cookie = Some(self.call_async(m, 0)?);
        }
        Ok(())
    }

    /// Tries all addresses in order and uses the first that works.
    fn start_address(&mut self) -> Result {
        loop {
            self.close_fds();
            self.terminate_busexec();

            let r = if self.exec_path.is_some() {
                Some(self.socket_exec())
            } else if self.sockaddr.family() == libc::AF_UNSPEC {
                None
            } else if self.nspid > 0 || self.machine.is_some() {
                Some(self.container_connect_socket())
            } else {
                Some(self.socket_connect())
            };
            match r {
                Some(Ok(())) => return Ok(()),
                Some(Err(e)) => self.last_connect_error = Some(e),
                None => (),
            }

            if !self.parse_next_address()? {
                return Err(self.last_connect_error.unwrap_or(Errno::ECONNREFUSED));
            }
        }
    }

    pub fn next_address(&mut self) -> Result {
        self.reset_parsed_address();
        self.start_address()
    }

    fn reset_parsed_address(&mut self) {
        self.sockaddr = SockAddr::unspec();
        self.exec_argv.clear();
        self.exec_path = None;
        self.server_id = Id128::NULL;
        self.machine = None;
        self.nspid = 0;
    }

    fn parse_next_address(&mut self) -> Result<bool> {
        let Some(address) = self.address.clone() else {
            return Ok(false);
        };
        if address.len() == self.address_index {
            return Ok(false);
        }

        self.reset_parsed_address();

        let mut a = &address[self.address_index..];
        let mut guid = None;
        while !a.is_empty() {
            if let Some(r) = a.strip_prefix(';') {
                a = r;
                continue;
            }

            if let Some(r) = a.strip_prefix("unix:") {
                a = r;
                self.parse_unix_address(&mut a, &mut guid)?;
                break;
            } else if let Some(r) = a.strip_prefix("tcp:") {
                a = r;
                self.parse_tcp_address(&mut a, &mut guid)?;
                break;
            } else if let Some(r) = a.strip_prefix("unixexec:") {
                a = r;
                self.parse_exec_address(&mut a, &mut guid)?;
                break;
            } else if let Some(r) = a.strip_prefix("x-machine-unix:") {
                a = r;
                self.parse_container_unix_address(&mut a, &mut guid)?;
                break;
            }

            match a.find(';') {
                Some(i) => a = &a[i..],
                None => return Ok(false),
            }
        }

        if let Some(guid) = guid {
            self.server_id = guid.parse()?;
        }
        self.address_index = address.len() - a.len();
        Ok(true)
    }

    fn parse_unix_address(&mut self, p: &mut &str, guid: &mut Option<String>) -> Result {
        let (mut path, mut abstract_, mut uids, mut gids) = (None, None, None, None);
        while !p.is_empty() && !p.starts_with(';') {
            if !(parse_address_key(p, "guid", guid)?
                || parse_address_key(p, "path", &mut path)?
                || parse_address_key(p, "abstract", &mut abstract_)?
                || parse_address_key(p, "uid", &mut uids)?
                || parse_address_key(p, "gid", &mut gids)?)
            {
                skip_address_key(p);
            }
        }

        self.sockaddr = match (path, abstract_) {
            (Some(path), None) => SockAddr::unix(path.as_bytes())?,
            (None, Some(a)) => SockAddr::unix(&[b"\0", a.as_bytes()].concat())?,
            _ => return Err(Errno::EINVAL),
        };

        if let Some(uids) = uids {
            self.connect_as_uid = Some(parse_uid(&uids)?);
        }
        if let Some(gids) = gids {
            self.connect_as_gid = Some(parse_uid(&gids)?);
        }
        self.is_local = true;
        Ok(())
    }

    fn parse_tcp_address(&mut self, p: &mut &str, guid: &mut Option<String>) -> Result {
        let (mut host, mut port, mut family) = (None, None, None);
        while !p.is_empty() && !p.starts_with(';') {
            if !(parse_address_key(p, "guid", guid)?
                || parse_address_key(p, "host", &mut host)?
                || parse_address_key(p, "port", &mut port)?
                || parse_address_key(p, "family", &mut family)?)
            {
                skip_address_key(p);
            }
        }
        let (Some(host), Some(port)) = (host, port) else {
            return Err(Errno::EINVAL);
        };

        // SAFETY: all-zero is a valid addrinfo.
        let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
        hints.ai_socktype = libc::SOCK_STREAM;
        hints.ai_family = match family.as_deref() {
            None => libc::AF_UNSPEC,
            Some("ipv4") => libc::AF_INET,
            Some("ipv6") => libc::AF_INET6,
            Some(_) => return Err(Errno::EINVAL),
        };

        let (Ok(host), Ok(port)) = (std::ffi::CString::new(host), std::ffi::CString::new(port))
        else {
            return Err(Errno::EINVAL);
        };
        let mut result = std::ptr::null_mut();
        // SAFETY: the strings are terminated, the result is freed below.
        let r = unsafe { libc::getaddrinfo(host.as_ptr(), port.as_ptr(), &hints, &mut result) };
        if r == libc::EAI_SYSTEM {
            return Err(Errno::last());
        }
        if r != 0 {
            return Err(Errno::EADDRNOTAVAIL);
        }
        // SAFETY: if it succeeds there is at least one address.
        let first = unsafe { *result };
        let mut a = SockAddr::unspec();
        a.len = first.ai_addrlen;
        // SAFETY: the storage is large enough for every kind of address.
        unsafe {
            std::ptr::copy_nonoverlapping(
                first.ai_addr.cast::<u8>(),
                (&raw mut a.storage).cast::<u8>(),
                a.len as usize,
            );
        }
        // SAFETY: nothing refers to the list any more.
        unsafe { libc::freeaddrinfo(result) };
        self.sockaddr = a;
        self.is_local = false;
        Ok(())
    }

    fn parse_exec_address(&mut self, p: &mut &str, guid: &mut Option<String>) -> Result {
        let mut path = None;
        let mut argv: Vec<Option<String>> = Vec::new();
        while !p.is_empty() && !p.starts_with(';') {
            if parse_address_key(p, "guid", guid)? || parse_address_key(p, "path", &mut path)? {
                continue;
            }

            if let Some(rest) = p.strip_prefix("argv") {
                let l = rest.bytes().take_while(u8::is_ascii_digit).count();
                let n: usize = rest[..l].parse().unwrap_or(0);
                let value = rest[l..]
                    .strip_prefix('=')
                    .filter(|_| n <= BUS_EXEC_ARGV_MAX);
                *p = value.ok_or(Errno::EINVAL)?;
                if n >= argv.len() {
                    argv.resize(n + 1, None);
                }
                argv[n] = Some(parse_address_value(p)?);
                continue;
            }

            skip_address_key(p);
        }

        let path = path.ok_or(Errno::EINVAL)?;
        // There may be no holes, except that argv[0] defaults to the path.
        if argv.iter().skip(1).any(Option::is_none) {
            return Err(Errno::EINVAL);
        }
        self.exec_argv = argv
            .into_iter()
            .map(|a| a.unwrap_or_else(|| path.clone()))
            .collect();
        self.exec_path = Some(path);
        self.is_local = false;
        Ok(())
    }

    fn parse_container_unix_address(&mut self, p: &mut &str, guid: &mut Option<String>) -> Result {
        let (mut machine, mut pid) = (None, None);
        while !p.is_empty() && !p.starts_with(';') {
            if !(parse_address_key(p, "guid", guid)?
                || parse_address_key(p, "machine", &mut machine)?
                || parse_address_key(p, "pid", &mut pid)?)
            {
                skip_address_key(p);
            }
        }

        match (&machine, &pid) {
            (Some(m), None) if hostname_is_valid(m, ValidHostnameFlags::DOT_HOST) => (),
            (None, Some(_)) => (),
            _ => return Err(Errno::EINVAL),
        }
        self.machine = machine;
        self.nspid = match pid {
            Some(pid) => pid.parse().ok().filter(|p| *p > 0).ok_or(Errno::EINVAL)?,
            None => 0,
        };
        // Really old containers only know the old /var/run prefix.
        self.sockaddr = SockAddr::unix(b"/var/run/dbus/system_bus_socket")?;
        self.is_local = false;
        Ok(())
    }

    pub fn terminate_busexec(&mut self) {
        if let Some(mut child) = self.busexec.take() {
            // SAFETY: the child has not been waited for, so the PID is still its own.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            let _ = child.wait();
        }
    }

    pub fn close_io_fds(&mut self) {
        self.input_fd = None;
        self.output_fd = None;
    }

    pub fn close_inotify_fd(&mut self) {
        self.inotify_fd = None;
        self.inotify_watches.clear();
    }

    fn close_fds(&mut self) {
        self.close_io_fds();
        self.close_inotify_fd();
    }

    fn close(&mut self) {
        if self.state == BusState::Closed {
            return;
        }
        // Do not leave ssh hanging around.
        self.terminate_busexec();
        self.set_state(BusState::Closed);
        self.rqueue.clear();
        self.wqueue.clear();
        self.close_fds();
    }

    pub fn enter_closing(&mut self, e: Errno) {
        if self.state.is_open() {
            self.set_state(BusState::Closing);
            self.exit_errno = Some(e);
        }
    }

    /// Timeouts start to run now, they do not cover how long it takes to connect.
    pub fn start_running(&mut self) -> Result {
        let n = now(libc::CLOCK_MONOTONIC);
        self.timeouts.clear();
        for (cookie, t) in &mut self.reply_callbacks {
            if *t != 0 {
                *t = usec_add(n, *t);
                self.timeouts.insert((*t, *cookie));
            }
        }

        if self.bus_client {
            self.set_state(BusState::Hello);
            return Ok(());
        }
        self.set_state(BusState::Running);
        self.synthesize_connected_signal()
    }

    fn synthesize_connected_signal(&mut self) -> Result {
        if !self.connected_signal {
            return Ok(());
        }
        let m = self.new_local_signal("Connected")?;
        self.rqueue_make_room()?;
        self.rqueue.push_front(m);
        Ok(())
    }

    fn new_local_signal(&mut self, member: &str) -> Result<Message> {
        let mut m = Message::new_signal(
            "/org/freedesktop/DBus/Local",
            "org.freedesktop.DBus.Local",
            member,
        )?;
        m.set_sender_name("org.freedesktop.DBus.Local");
        self.seal_synthetic_message(m)
    }

    fn seal_synthetic_message(&mut self, mut m: Message) -> Result<Message> {
        if self.attach_timestamp {
            m.set_timestamp(now(libc::CLOCK_MONOTONIC), now(libc::CLOCK_REALTIME), 0);
        }
        self.read_counter += 1;
        m.received(&self.message_context(), self.read_counter);
        // The serial must not be 0 and must not look like one of the real sender.
        m.seal(u32::MAX.into(), 0)?;
        Ok(m)
    }

    fn synthetic_error(&mut self, cookie: u64, e: &Error) -> Result<Message> {
        let m = Message::new_synthetic_error(self.unique_name.as_deref(), cookie, e)?;
        self.seal_synthetic_message(m)
    }

    // Sending

    fn next_cookie(&mut self) -> Result<u64> {
        // Classic D-Bus only has 32 bits. The highest one tells that we went around once, only then
        // cookies can still be in use.
        let inc = |c: u64| {
            if c >= u32::MAX.into() {
                COOKIE_CYCLED
            } else {
                c + 1
            }
        };
        let mut c = inc(self.cookie);
        if c & COOKIE_CYCLED != 0 {
            let mut left = COOKIE_CYCLED;
            while self.reply_callbacks.contains_key(&c) {
                left -= 1;
                if left == 0 {
                    return Err(Errno::EBUSY);
                }
                c = inc(c);
            }
        }
        self.cookie = c;
        Ok(c)
    }

    /// Seals a message and converts it to the format of this connection.
    fn seal_message(&mut self, mut m: Message, timeout: Usec) -> Result<Message> {
        if m.is_sealed() {
            // For one message to several destinations, avoids using its cookie again.
            self.cookie = self.cookie.max(m.cookie());
        } else {
            let timeout = if timeout == 0 {
                self.method_call_timeout()
            } else {
                timeout
            };
            m.apply_context(&self.message_context());
            if m.sender().is_none()
                && let Some(sender) = &self.patch_sender
            {
                m.set_sender(sender)?;
            }
            let cookie = self.next_cookie()?;
            m.seal(cookie, timeout)?;
        }

        if m.version() != 1 {
            let timeout = self.method_call_timeout();
            m = m.remarshal(timeout)?;
        }
        Ok(m)
    }

    fn write_message(&mut self, m: &Message, idx: &mut usize) -> Result<bool> {
        let r = self.socket_write_message(m, idx)?;
        if r && *idx >= m.size() {
            m.log_debug("Sent", "", "");
        }
        Ok(r)
    }

    fn dispatch_wqueue(&mut self) -> Result<bool> {
        let mut progress = false;
        while let Some(m) = self.wqueue.front().cloned() {
            if !m.fds().is_empty() && !self.can_fds {
                // Queued before it was known that the peer does not take descriptors.
                self.wqueue.pop_front();
                let cookie = m.cookie();
                if self.take_reply_callback(cookie) {
                    let e = self.synthetic_error(cookie, &Errno::EOPNOTSUPP.into())?;
                    self.undispatched.push_back(e);
                }
                progress = true;
                continue;
            }

            let mut idx = self.windex;
            let r = self.write_message(&m, &mut idx);
            self.windex = idx;
            if !r? {
                break;
            }
            if self.windex >= m.size() {
                self.wqueue.pop_front();
                self.windex = 0;
                progress = true;
            }
        }
        Ok(progress)
    }

    fn send(&mut self, mut m: Message, expect_reply: bool) -> Result<Message> {
        if !self.state.is_open() {
            return Err(Errno::ENOTCONN);
        }

        let negotiated = matches!(self.state, BusState::Running | BusState::Hello);
        if !m.fds().is_empty()
            && (self.is_monitor || !self.accept_fd || (negotiated && !self.can_fds))
        {
            return Err(Errno::EOPNOTSUPP);
        }

        if !expect_reply && !m.is_sealed() {
            m.set_no_reply_expected()?;
        }
        let m = self.seal_message(m, 0)?;

        if m.dont_send() {
            return Ok(m);
        }

        if negotiated && self.wqueue.is_empty() {
            let mut idx = 0;
            if let Err(e) = self.write_message(&m, &mut idx) {
                return Err(self.connection_error(e));
            }
            if idx < m.size() {
                self.wqueue.push_back(m.clone());
                self.windex = idx;
            }
        } else {
            if self.wqueue.len() >= BUS_WQUEUE_MAX {
                return Err(Errno::ENOBUFS);
            }
            self.wqueue.push_back(m.clone());
        }
        Ok(m)
    }

    fn connection_error(&mut self, e: Errno) -> Errno {
        if errno_is_disconnect(e) {
            self.enter_closing(e);
            Errno::ECONNRESET
        } else {
            e
        }
    }

    /// The absolute end of a timeout, or the relative one while still connecting.
    fn calc_elapse(&self, usec: Usec) -> Usec {
        if usec == USEC_INFINITY {
            0
        } else if matches!(
            self.state,
            BusState::WatchBind | BusState::Opening | BusState::Authenticating
        ) {
            usec
        } else {
            usec_add(now(libc::CLOCK_MONOTONIC), usec)
        }
    }

    fn call_async(&mut self, m: Message, usec: Usec) -> Result<u64> {
        if m.type_() != MessageType::MethodCall || (m.is_sealed() && !m.expect_reply()) {
            return Err(Errno::EINVAL);
        }
        if !self.state.is_open() {
            return Err(Errno::ENOTCONN);
        }

        let m = self.seal_message(m, usec)?;
        let cookie = m.cookie();
        let t = self.calc_elapse(m.timeout());
        if self.reply_callbacks.insert(cookie, t).is_some() {
            return Err(Errno::EEXIST);
        }
        if t != 0 {
            self.timeouts.insert((t, cookie));
        }

        if let Err(e) = self.send(m, true) {
            self.take_reply_callback(cookie);
            return Err(e);
        }
        Ok(cookie)
    }

    fn take_reply_callback(&mut self, cookie: u64) -> bool {
        match self.reply_callbacks.shift_remove(&cookie) {
            Some(t) => {
                self.timeouts.remove(&(t, cookie));
                true
            }
            None => false,
        }
    }

    // Blocking

    pub fn ensure_running(&mut self) -> Result {
        loop {
            match self.state {
                BusState::Running => return Ok(()),
                BusState::Unset | BusState::Closed | BusState::Closing => {
                    return Err(Errno::ENOTCONN);
                }
                _ => (),
            }
            match self.process()? {
                Processed::Message(m) => self.undispatched.push_back(m),
                Processed::Progress => (),
                Processed::Idle => {
                    self.wait(USEC_INFINITY)?;
                }
            }
        }
    }

    fn call(&mut self, m: Message, usec: Usec) -> BusResult<Message> {
        if m.type_() != MessageType::MethodCall || !m.expect_reply() {
            return Err(Errno::EINVAL.into());
        }
        if !self.state.is_open() {
            return Err(Errno::ENOTCONN.into());
        }
        self.ensure_running()?;

        let mut i = self.rqueue.len();
        let m = self.seal_message(m, usec)?;
        let m = self.send(m, true)?;
        let cookie = m.cookie();
        let timeout = self.calc_elapse(m.timeout());

        loop {
            while let Some(incoming) = self.rqueue.get(i) {
                if incoming.reply_cookie() == cookie {
                    let Some(incoming) = self.rqueue.remove(i) else {
                        break;
                    };
                    incoming.log_debug("Got", " ", "");
                    return match incoming.type_() {
                        MessageType::MethodReturn => {
                            if !incoming.fds().is_empty() && !self.accept_fd {
                                return Err(Error::new(
                                    names::SD_BUS_ERROR_INCONSISTENT_MESSAGE,
                                    "Reply message contained file descriptors which I couldn't accept. Sorry.",
                                ));
                            }
                            Ok(incoming)
                        }
                        MessageType::MethodError => incoming.into_result(),
                        _ => Err(Errno::EIO.into()),
                    };
                }

                // Somebody calls itself. That could wait forever, hence fail right away.
                if incoming.cookie() == cookie
                    && incoming.sender().is_some()
                    && incoming.sender() == self.unique_name.as_deref()
                {
                    self.rqueue.remove(i);
                    return Err(Errno::ELOOP.into());
                }
                i += 1;
            }

            match self.socket_read_message() {
                Ok(true) => continue,
                Ok(false) => (),
                Err(e) => return Err(self.connection_error(e).into()),
            }

            let left = if timeout > 0 {
                let n = now(libc::CLOCK_MONOTONIC);
                if n >= timeout {
                    return Err(Errno::ETIMEDOUT.into());
                }
                timeout - n
            } else {
                USEC_INFINITY
            };

            match self.poll(true, left) {
                Err(e) if errno_is_transient(e) => continue,
                Err(e) => return Err(e.into()),
                Ok(false) => return Err(Errno::ETIMEDOUT.into()),
                Ok(true) => (),
            }

            if let Err(e) = self.dispatch_wqueue() {
                return Err(self.connection_error(e).into());
            }
        }
    }

    fn poll(&mut self, need_more: bool, timeout_usec: Usec) -> Result<bool> {
        if self.state == BusState::Closing {
            return Ok(true);
        }
        if !self.state.is_open() {
            return Err(Errno::ENOTCONN);
        }

        let mut m = USEC_INFINITY;
        let mut p = Vec::with_capacity(2);
        let mut add = |fd: Option<&OwnedFd>, events| -> Result {
            let fd = fd.ok_or(Errno::ENOTCONN)?.as_raw_fd();
            p.push(libc::pollfd {
                fd,
                events,
                revents: 0,
            });
            Ok(())
        };
        if self.state == BusState::WatchBind {
            add(self.inotify_fd.as_ref(), libc::POLLIN)?;
        } else {
            let mut e = self.events()?;
            if need_more {
                // The caller waits for more data, no matter what is queued already.
                e |= libc::POLLIN;
            } else {
                let until = self.timeout()?;
                if until != USEC_INFINITY {
                    m = until.saturating_sub(now(libc::CLOCK_MONOTONIC));
                }
            }

            let (i, o) = (self.input_fd.as_deref(), self.output_fd.as_deref());
            if i.map(AsRawFd::as_raw_fd) == o.map(AsRawFd::as_raw_fd) {
                add(i, e)?;
            } else {
                add(i, e & libc::POLLIN)?;
                add(o, e & libc::POLLOUT)?;
            }
        }
        sys::ppoll_usec(&mut p, m.min(timeout_usec))
    }

    fn wait(&mut self, timeout_usec: Usec) -> Result<bool> {
        if self.state == BusState::Closing || !self.undispatched.is_empty() {
            return Ok(true);
        }
        if !self.state.is_open() {
            return Err(Errno::ENOTCONN);
        }
        if !self.rqueue.is_empty() {
            return Ok(true);
        }
        match self.poll(false, timeout_usec) {
            Err(e) if errno_is_transient(e) => Ok(true),
            r => r,
        }
    }

    fn flush(&mut self) -> Result {
        if self.state == BusState::Closing {
            return Ok(());
        }
        if !self.state.is_open() {
            return Err(Errno::ENOTCONN);
        }
        // Never connected. There is no telling how long that takes.
        if self.state == BusState::WatchBind {
            return Err(Errno::EUNATCH);
        }
        self.ensure_running()?;

        while !self.wqueue.is_empty() {
            if let Err(e) = self.dispatch_wqueue() {
                return Err(self.connection_error(e));
            }
            if self.wqueue.is_empty() {
                break;
            }
            match self.poll(false, USEC_INFINITY) {
                Err(e) if !errno_is_transient(e) => return Err(e),
                _ => (),
            }
        }
        Ok(())
    }

    // Processing

    fn events(&self) -> Result<libc::c_short> {
        Ok(match self.state {
            BusState::Unset | BusState::Closed => return Err(Errno::ENOTCONN),
            BusState::WatchBind => libc::POLLIN,
            BusState::Opening => libc::POLLOUT,
            BusState::Authenticating if self.auth_buffer.is_empty() => libc::POLLIN,
            BusState::Authenticating => libc::POLLIN | libc::POLLOUT,
            BusState::Running | BusState::Hello => {
                let mut flags = 0;
                if self.rqueue.is_empty() {
                    flags |= libc::POLLIN;
                }
                if !self.wqueue.is_empty() {
                    flags |= libc::POLLOUT;
                }
                flags
            }
            BusState::Closing => 0,
        })
    }

    fn timeout(&self) -> Result<Usec> {
        if !self.undispatched.is_empty() {
            return Ok(0);
        }
        Ok(match self.state {
            BusState::Unset | BusState::Closed => return Err(Errno::ENOTCONN),
            BusState::Authenticating => self.auth_timeout,
            BusState::Running | BusState::Hello if !self.rqueue.is_empty() => 0,
            BusState::Running | BusState::Hello => {
                self.timeouts.first().map_or(USEC_INFINITY, |(t, _)| *t)
            }
            BusState::Closing => 0,
            BusState::WatchBind | BusState::Opening => USEC_INFINITY,
        })
    }

    pub fn rqueue_make_room(&self) -> Result {
        if self.rqueue.len() >= BUS_RQUEUE_MAX {
            return Err(Errno::ENOBUFS);
        }
        Ok(())
    }

    fn process(&mut self) -> Result<Processed> {
        if let Some(m) = self.undispatched.pop_front() {
            return Ok(Processed::Message(m));
        }

        let progress = |b| {
            if b {
                Processed::Progress
            } else {
                Processed::Idle
            }
        };
        let r = match self.state {
            BusState::Unset => return Err(Errno::ENOTCONN),
            BusState::Closed => return Err(Errno::ECONNRESET),
            BusState::WatchBind => self.socket_process_watch_bind().map(progress),
            BusState::Opening => self.socket_process_opening().map(progress),
            BusState::Authenticating => self.socket_process_authenticating().map(progress),
            BusState::Running | BusState::Hello => self.process_running(),
            BusState::Closing => return self.process_closing(),
        };
        match r {
            Err(e) if errno_is_disconnect(e) => {
                self.enter_closing(e);
                Ok(Processed::Progress)
            }
            r => r,
        }
    }

    fn process_running(&mut self) -> Result<Processed> {
        if let Some(m) = self.process_timeout()? {
            return self.process_message(m);
        }
        if self.dispatch_wqueue()? {
            return Ok(Processed::Progress);
        }

        loop {
            if let Some(m) = self.rqueue.pop_front() {
                return self.process_message(m);
            }
            if !self.socket_read_message()? {
                return Ok(Processed::Idle);
            }
        }
    }

    fn process_timeout(&mut self) -> Result<Option<Message>> {
        let Some((t, cookie)) = self.timeouts.first().copied() else {
            return Ok(None);
        };
        if t > now(libc::CLOCK_MONOTONIC) {
            return Ok(None);
        }
        let e = Error::new(names::SD_BUS_ERROR_NO_REPLY, "Method call timed out");
        self.synthetic_error(cookie, &e).map(Some)
    }

    fn process_message(&mut self, m: Message) -> Result<Processed> {
        m.log_debug("Got", " ", "");
        let is_reply = matches!(
            m.type_(),
            MessageType::MethodReturn | MessageType::MethodError
        );

        // Nothing may come before the reply to Hello().
        if self.state == BusState::Hello && (!is_reply || m.reply_cookie() != 1) {
            return Err(Errno::EIO);
        }

        if is_reply {
            if let (Some(d), Some(n)) = (m.destination(), &self.unique_name)
                && d != n
            {
                return Ok(Processed::Message(m));
            }
            if !self.take_reply_callback(m.reply_cookie()) {
                return Ok(Processed::Message(m));
            }
            if self.hello_cookie == Some(m.reply_cookie()) {
                self.hello_cookie = None;
                return self.process_hello(&m).map(|()| Processed::Progress);
            }
            if !m.fds().is_empty() && !self.accept_fd {
                let e = Error::new(
                    names::SD_BUS_ERROR_INCONSISTENT_MESSAGE,
                    "Reply message contained file descriptor",
                );
                return self
                    .synthetic_error(m.reply_cookie(), &e)
                    .map(Processed::Message);
            }
            return Ok(Processed::Message(m));
        }

        // A name that takes descriptors may be activated by a call, and then be owned by a
        // connection that did not ask for any.
        if !self.is_monitor && !m.fds().is_empty() && !self.accept_fd {
            if m.expect_reply() {
                let e = Error::new(
                    names::SD_BUS_ERROR_INCONSISTENT_MESSAGE,
                    "Message contains file descriptors, which I cannot accept. Sorry.",
                );
                self.send(m.new_method_error(&e)?, false)?;
            }
            return Ok(Processed::Progress);
        }

        Ok(Processed::Message(m))
    }

    /// The reply to Hello(). If it is an error the connection is useless.
    fn process_hello(&mut self, reply: &Message) -> Result {
        let r = match reply.error() {
            Some(e) => Err(e.errno()),
            None => reply.read::<&str>().and_then(|s| {
                if service_name_is_valid(s) && s.starts_with(':') {
                    Ok(s.to_owned())
                } else {
                    Err(Errno::EBADMSG)
                }
            }),
        };
        let r = r.and_then(|s| {
            self.unique_name = Some(s);
            if self.state == BusState::Hello {
                self.set_state(BusState::Running);
                self.synthesize_connected_signal()?;
            }
            Ok(())
        });
        if r.is_err() {
            self.set_state(BusState::Closing);
        }
        r
    }

    fn process_closing(&mut self) -> Result<Processed> {
        // First fail all outstanding calls, then tell that the connection is gone.
        if let Some(cookie) = self.reply_callbacks.keys().next().copied() {
            self.take_reply_callback(cookie);
            let e = Error::from_errno(
                self.exit_errno.unwrap_or(Errno::ETIMEDOUT),
                "Connection terminated",
            );
            let m = self.synthetic_error(cookie, &e)?;
            if self.hello_cookie == Some(cookie) {
                self.hello_cookie = None;
                return Ok(Processed::Progress);
            }
            return Ok(Processed::Message(m));
        }

        let m = self.new_local_signal("Disconnected")?;
        self.close();
        Ok(Processed::Message(m))
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.terminate_busexec();
    }
}

// Addresses

fn parse_address_key(p: &mut &str, key: &str, value: &mut Option<String>) -> Result<bool> {
    let Some(rest) = p.strip_prefix(key).and_then(|r| r.strip_prefix('=')) else {
        return Ok(false);
    };
    if value.is_some() {
        return Err(Errno::EINVAL);
    }
    *p = rest;
    *value = Some(parse_address_value(p)?);
    Ok(true)
}

fn parse_address_value(p: &mut &str) -> Result<String> {
    let l = p.find([';', ',']).unwrap_or(p.len());
    let mut r = Vec::with_capacity(l);
    let mut b = p[..l].bytes();
    while let Some(c) = b.next() {
        if c == b'%' {
            let x = b
                .next()
                .and_then(unhexchar)
                .zip(b.next().and_then(unhexchar));
            r.push(x.map(|(x, y)| x << 4 | y).ok_or(Errno::EINVAL)?);
        } else {
            r.push(c);
        }
    }
    *p = &p[l..];
    *p = p.strip_prefix(',').unwrap_or(p);
    String::from_utf8(r).ok().ok_or(Errno::EINVAL)
}

fn skip_address_key(p: &mut &str) {
    *p = p.split_once(',').map_or("", |(_, r)| r);
}

fn parse_uid(s: &str) -> Result<u32> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return Err(Errno::EINVAL);
    }
    // The two values that mean "invalid" in 32 and in 16 bits.
    s.parse()
        .ok()
        .filter(|u| *u != u32::MAX && *u != 0xFFFF)
        .ok_or(Errno::ENXIO)
}

/// `bus_set_address_system_remote()`
pub fn address_system_remote(host: &str) -> Result<String> {
    let mut e = None;
    // Colons in IPv6 addresses do not separate a port.
    let mut rest = host;
    if let Some(h) = host.strip_prefix('[') {
        let (addr, r) = h.split_once(']').ok_or(Errno::EINVAL)?;
        e = Some(bus_address_escape(addr));
        rest = r;
    } else if let Some((user, h)) = host.split_once('@') {
        if let Some(h) = h.strip_prefix('[') {
            let (addr, r) = h.split_once(']').ok_or(Errno::EINVAL)?;
            e = Some(bus_address_escape(&format!("{user}@{addr}")));
            rest = r;
        } else if h.is_empty() || h.contains('@') {
            return Err(Errno::EINVAL);
        }
    }

    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());

    let mut port = None;
    let mut machine = None;
    if let Some((_, p)) = rest.split_once(':') {
        let (p, m) = match p.split_once('/') {
            Some((p, m)) => (p, Some(m)),
            None => (p, None),
        };
        if is_number(p) {
            port = Some(p);
            machine = m;
        } else if m.is_some() || !hostname_is_valid(p, ValidHostnameFlags::empty()) {
            return Err(Errno::EINVAL);
        } else {
            // The old syntax, host:container.
            machine = Some(p);
        }
    } else if let Some((_, m)) = rest.split_once('/') {
        machine = Some(m);
    }
    let machine = machine
        .filter(|m| !m.bytes().all(|c| c.is_ascii_digit()))
        .filter(|m| hostname_is_valid(m, ValidHostnameFlags::empty()));

    let e = e.unwrap_or_else(|| {
        let l = host.find([':', '/']).unwrap_or(host.len());
        bus_address_escape(&host[..l])
    });

    let ssh = secure_getenv("SYSTEMD_SSH").unwrap_or_else(|| "ssh".into());
    let mut a = format!("unixexec:path={},argv1=-xT", bus_address_escape(&ssh));
    let mut n = 2;
    if let Some(port) = port {
        a += &format!(",argv2=-p,argv3={port}");
        n = 4;
    }
    a += &format!(
        ",argv{n}=--,argv{}={e},argv{}=systemd-stdio-bridge",
        n + 1,
        n + 2
    );
    if let Some(m) = machine {
        a += &format!(",argv{}=--machine={m}", n + 3);
    }
    Ok(a)
}

/// `bus_set_address_machine()`
pub fn address_machine(scope: RuntimeScope, machine: &str) -> Result<String> {
    let (u, h) = split_user_at_host(machine)?;
    let with_at = machine.contains('@');

    if !with_at && scope != RuntimeScope::User {
        // Just a container: join it and connect to the well-known path there.
        return Ok(format!(
            "x-machine-unix:machine={}",
            bus_address_escape(h.unwrap_or(".host"))
        ));
    }

    // Where the user bus is depends on what PAM sets up. Hence get a session with systemd-run and
    // have a program in there forward the bus. Without a user that is root, no matter who asks, as it
    // is for the system bus.
    let eu = match u {
        Some(u) => bus_address_escape(u),
        None if with_at => bus_address_escape(&getusername_malloc()),
        None => "root".into(),
    };
    let mut a = format!(
        "unixexec:path=systemd-run,argv1=-M{},argv2=-PGq,argv3=--wait,argv4=-pUser%3d{eu},\
         argv5=-pPAMName%3dlogin,argv6=systemd-stdio-bridge",
        h.map_or_else(|| ".host".into(), bus_address_escape)
    );

    // The version in a container may be older and not know --user and --quiet.
    let local = h.is_none_or(|h| h == ".host");
    match (scope, local) {
        (RuntimeScope::User, true) => a += ",argv7=--user,argv8=--quiet",
        (RuntimeScope::User, false) => {
            a += ",argv7=-punix:path%3d%24%7bXDG_RUNTIME_DIR%7d/bus";
        }
        (_, true) => a += ",argv7=--quiet",
        (_, false) => (),
    }
    Ok(a)
}

/// Whether the specification is a complicated way to name ourselves. Connecting directly then works
/// without privileges, and the peer sees who we are.
pub fn machine_spec_is_current_identity(user_and_machine: &str) -> bool {
    if matches!(user_and_machine, "@.host" | "@") {
        return true;
    }

    // SAFETY: geteuid() cannot fail.
    let uid = unsafe { libc::geteuid() };
    if uid == 0 && matches!(user_and_machine, ".host" | "root@.host" | "0@.host") {
        return true;
    }

    let f = user_and_machine
        .strip_prefix(&uid.to_string())
        .or_else(|| user_and_machine.strip_prefix(&getusername_malloc()));
    matches!(f, Some("@" | "@.host"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-bus-address.c
    #[test]
    fn remote_addresses() {
        for (host, expected) in [
            (
                "host",
                Some("argv2=--,argv3=host,argv4=systemd-stdio-bridge"),
            ),
            (
                "host:123",
                Some("argv2=-p,argv3=123,argv4=--,argv5=host,argv6=systemd-stdio-bridge"),
            ),
            ("host:123:123", None),
            ("host:", None),
            (
                "user@host",
                Some("argv2=--,argv3=user%40host,argv4=systemd-stdio-bridge"),
            ),
            ("user@host@host", None),
            (
                "[::1]",
                Some("argv2=--,argv3=%3a%3a1,argv4=systemd-stdio-bridge"),
            ),
            (
                "user@[::1]",
                Some("argv2=--,argv3=user%40%3a%3a1,argv4=systemd-stdio-bridge"),
            ),
            (
                "user@[::1]:99",
                Some("argv2=-p,argv3=99,argv4=--,argv5=user%40%3a%3a1,argv6=systemd-stdio-bridge"),
            ),
            ("user@[::1]:", None),
            ("user@[::1:", None),
            ("user@", None),
            ("user@@", None),
            (
                "host/container",
                Some("argv2=--,argv3=host,argv4=systemd-stdio-bridge,argv5=--machine=container"),
            ),
            (
                "host:container",
                Some("argv2=--,argv3=host,argv4=systemd-stdio-bridge,argv5=--machine=container"),
            ),
            (
                "host:22/container",
                Some(
                    "argv2=-p,argv3=22,argv4=--,argv5=host,argv6=systemd-stdio-bridge,argv7=--machine=container",
                ),
            ),
        ] {
            assert_eq!(
                address_system_remote(host).ok(),
                expected.map(|e| format!("unixexec:path=ssh,argv1=-xT,{e}")),
                "{host}"
            );
        }
    }

    #[test]
    fn machine_addresses() {
        assert_eq!(
            address_machine(RuntimeScope::System, "foo").as_deref(),
            Ok("x-machine-unix:machine=foo")
        );
        assert_eq!(
            address_machine(RuntimeScope::User, "waldo@foo").as_deref(),
            Ok(
                "unixexec:path=systemd-run,argv1=-Mfoo,argv2=-PGq,argv3=--wait,argv4=-pUser%3dwaldo,\
                argv5=-pPAMName%3dlogin,argv6=systemd-stdio-bridge,\
                argv7=-punix:path%3d%24%7bXDG_RUNTIME_DIR%7d/bus"
            )
        );
        assert_eq!(
            address_machine(RuntimeScope::System, "waldo@").as_deref(),
            Ok(
                "unixexec:path=systemd-run,argv1=-M.host,argv2=-PGq,argv3=--wait,argv4=-pUser%3dwaldo,\
                argv5=-pPAMName%3dlogin,argv6=systemd-stdio-bridge,argv7=--quiet"
            )
        );
    }

    fn parse(address: &str) -> Result<Vec<(String, Vec<String>)>> {
        let bus = Bus::new();
        bus.set_address(address.into())?;
        let mut b = bus.inner();
        let mut l = Vec::new();
        while b.parse_next_address()? {
            let path = b.sockaddr.sun_path().unwrap_or_default();
            let path = String::from_utf8_lossy(&path)
                .trim_end_matches('\0')
                .to_owned();
            l.push((b.exec_path.clone().unwrap_or(path), b.exec_argv.clone()));
        }
        Ok(l)
    }

    #[test]
    fn address_lists() {
        assert_eq!(
            parse("unix:path=/foo%2fbar,guid=0123456789abcdef0123456789abcdef;unix:abstract=x")
                .unwrap(),
            [("/foo/bar".into(), vec![]), ("\0x".into(), vec![])]
        );
        assert_eq!(
            parse("foo:bar=baz;unixexec:path=ssh,argv1=-x,argv2=a%2cb").unwrap(),
            [("ssh".into(), vec!["ssh".into(), "-x".into(), "a,b".into()])]
        );
        for a in [
            "unix:",
            "unix:path=/a,path=/b",
            "unix:path=/a,abstract=b",
            "unix:path=/a%2",
            "unix:path=/a,guid=1234",
            "unixexec:argv1=a",
            "unixexec:path=a,argv2=b",
            "x-machine-unix:",
            "x-machine-unix:machine=foo,pid=7",
        ] {
            assert!(parse(a).is_err(), "{a}");
        }
        assert_eq!(parse("").unwrap(), []);
    }
}
