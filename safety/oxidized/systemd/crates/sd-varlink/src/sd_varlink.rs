//! The state machine of a connection, which clients and servers share, and the client.

use crate::idl::{self, Interface, Symbol};
use crate::json::{self, Builder, Map, Value};
use crate::json_stream::{JsonStream, Phase};
use crate::process::{self, Child};
use crate::socket_util::{SCM_MAX_FD, UCred, borrow, mark_varlink_socket};
use crate::{MethodFlags, ReplyFlags};
use nix::poll::PollFlags;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::{errno_from_name, errno_to_name};
use sd_basic::fd_util::{fd_dup, fd_nonblock};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{path_is_normalized, path_is_valid, path_simplify};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::user_util::uid_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field};
use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::rc::Rc;

const DEFAULT_TIMEOUT_USEC: Usec = 45 * USEC_PER_SEC;
const COLLECT_MAX: usize = 1024;
const VARLINK_BRIDGES_DIR: &str = "/usr/lib/systemd/varlink-bridges";

/// Local errors, which never cross the wire.
pub const ERROR_DISCONNECTED: &str = "io.systemd.Disconnected";
pub const ERROR_TIMEOUT: &str = "io.systemd.TimedOut";
pub const ERROR_PROTOCOL: &str = "io.systemd.Protocol";

/// Carries an errno, see [`error_errno_parameters`].
pub const ERROR_SYSTEM: &str = "io.systemd.System";
/// Like [`ERROR_PERMISSION_DENIED`], but interactive authentication might help.
pub const ERROR_INTERACTIVE_AUTHENTICATION_REQUIRED: &str =
    "io.systemd.InteractiveAuthenticationRequired";

pub const ERROR_INTERFACE_NOT_FOUND: &str = "org.varlink.service.InterfaceNotFound";
pub const ERROR_METHOD_NOT_FOUND: &str = "org.varlink.service.MethodNotFound";
pub const ERROR_METHOD_NOT_IMPLEMENTED: &str = "org.varlink.service.MethodNotImplemented";
pub const ERROR_INVALID_PARAMETER: &str = "org.varlink.service.InvalidParameter";
pub const ERROR_PERMISSION_DENIED: &str = "org.varlink.service.PermissionDenied";
pub const ERROR_EXPECTED_MORE: &str = "org.varlink.service.ExpectedMore";
pub const ERROR_EXPECTED_UPGRADE: &str = "org.varlink.service.ExpectedUpgrade";

sd_basic::string_table! {
    pub(crate) enum State {
        IdleClient = "idle-client",
        AwaitingReply = "awaiting-reply",
        AwaitingReplyMore = "awaiting-reply-more",
        Calling = "calling",
        Called = "called",
        Collecting = "collecting",
        CollectingReply = "collecting-reply",
        IdleServer = "idle-server",
        ProcessingMethod = "processing-method",
        ProcessingMethodMore = "processing-method-more",
        ProcessingMethodOneway = "processing-method-oneway",
        ProcessingMethodUpgrade = "processing-method-upgrade",
        ProcessedMethod = "processed-method",
        ProcessedMethodUpgrade = "processed-method-upgrade",
        PendingMethod = "pending-method",
        PendingMethodMore = "pending-method-more",
        PendingMethodUpgrade = "pending-method-upgrade",
        Upgrading = "upgrading",
        PendingDisconnect = "pending-disconnect",
        PendingTimeout = "pending-timeout",
        ProcessingFailure = "processing-failure",
        Disconnected = "disconnected",
    }
}

impl State {
    /// Whether the connection is still good for something. True while an asynchronous
    /// `connect()` is pending.
    pub fn is_alive(self) -> bool {
        !matches!(
            self,
            State::PendingDisconnect
                | State::PendingTimeout
                | State::ProcessingFailure
                | State::Disconnected
        )
    }

    /// Whether a method is being processed that has to be replied to.
    pub fn wants_reply(self) -> bool {
        matches!(
            self,
            State::ProcessingMethod | State::ProcessingMethodMore | State::ProcessingMethodUpgrade
        )
    }

    /// Whether a method was left unanswered, for its reply to come later.
    pub fn is_pending(self) -> bool {
        matches!(
            self,
            State::PendingMethod | State::PendingMethodMore | State::PendingMethodUpgrade
        )
    }
}

/// What to send if a method returns without having replied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Sentinel {
    Empty,
    Error(String),
}

/// The method and error definitions of a server, by their full name.
pub(crate) type Symbols = HashMap<String, (&'static Interface, &'static Symbol)>;

/// A message that was read and is being processed.
pub(crate) struct Message {
    pub object: Map<String, Value>,
    /// The key of `object` that was there twice, or the path to one inside of it.
    pub duplicate: Option<Vec<String>>,
}

/// A connection, for either side.
pub(crate) struct Connection {
    state: State,
    pub stream: JsonStream,
    n_pending: u32,

    pub current: Option<Message>,
    /// The parameters of `current`, shared with the method that processes them.
    pub current_parameters: Option<Rc<Value>>,
    current_reply_flags: ReplyFlags,
    pub current_method: Option<(&'static Interface, &'static Symbol)>,
    /// The definitions of the server, empty for clients.
    pub symbols: Rc<Symbols>,

    pushed_fds: Vec<OwnedFd>,
    /// The next message has parameters that are not to be logged.
    output_sensitive: bool,

    /// With a sentinel set, a reply waits here until it is known if it is the last one.
    pub previous: Option<(Value, bool, Vec<OwnedFd>)>,
    pub sentinel: Option<Sentinel>,

    exec: Option<Child>,
}

macro_rules! varlink_log {
    ($v:expr, $($arg:tt)+) => {
        log_debug!("{}: {}", $v.stream.description(), format_args!($($arg)+))
    };
}
macro_rules! varlink_log_errno {
    ($v:expr, $e:expr, $($arg:tt)+) => {
        log_debug_errno!($e, "{}: {}", $v.stream.description(), format_args!($($arg)+))
    };
}
pub(crate) use {varlink_log, varlink_log_errno};

/// A message with its parameters, which are left out if there are none.
fn message(parameters: Value) -> Builder {
    Builder::new().non_empty("parameters", parameters)
}

fn method_message(method: &str, parameters: Value) -> Result<Builder> {
    json::check_string(method)?;
    json::check_strings(&parameters)?;
    Ok(Builder::new()
        .string("method", method)
        .non_empty("parameters", parameters))
}

/// Whether receivers have to treat parameters as an object without fields, which null, a missing
/// field and an empty object all are.
pub(crate) fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// The functions that send something check its text before anything else, as upstream has the
/// error before it calls them. A method whose reply fails that way still has to reply, and the
/// server does so with the errno.
impl Connection {
    pub fn new(state: State) -> Self {
        Connection {
            state,
            stream: JsonStream::new(DEFAULT_TIMEOUT_USEC),
            n_pending: 0,
            current: None,
            current_parameters: None,
            current_reply_flags: ReplyFlags::empty(),
            current_method: None,
            symbols: Rc::default(),
            pushed_fds: Vec::new(),
            output_sensitive: false,
            previous: None,
            sentinel: None,
            exec: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn set_state(&mut self, state: State) {
        varlink_log!(self, "Changing state {} → {}", self.state, state);
        self.state = state;
    }

    pub fn phase(&self) -> Phase {
        match self.state {
            State::AwaitingReply
            | State::AwaitingReplyMore
            | State::Calling
            | State::Collecting
                if self.current.is_none() =>
            {
                Phase::AwaitingReply
            }
            State::IdleServer if self.current.is_none() => Phase::Reading,
            State::IdleClient => Phase::IdleClient,
            state if state.is_pending() => Phase::PendingOutput,
            _ => Phase::Other,
        }
    }

    /// `ENOTCONN` once the connection is closed.
    pub fn check_connected(&self) -> Result {
        if self.state == State::Disconnected {
            return Err(varlink_log_errno!(self, Errno::ENOTCONN, "Not connected"));
        }
        Ok(())
    }

    fn busy(&self) -> Errno {
        varlink_log_errno!(self, Errno::EBUSY, "Connection busy")
    }

    pub fn clear_current(&mut self) {
        self.current = None;
        self.current_parameters = None;
        self.current_method = None;
        self.current_reply_flags = ReplyFlags::empty();
        self.stream.input_fds.clear();
        self.previous = None;
        self.sentinel = None;
    }

    /// Closes the connection, and returns whether it was open.
    pub fn close(&mut self) -> bool {
        if self.state == State::Disconnected {
            return false;
        }
        self.set_state(State::Disconnected);
        self.clear_current();
        self.stream.clear();
        self.pushed_fds.clear();
        self.exec = None;
        true
    }

    pub fn write(&mut self) -> Result<bool> {
        if !self.state.is_alive() {
            return Ok(false);
        }
        self.stream.write()
    }

    pub fn parse_message(&mut self) -> Result<bool> {
        if self.current.is_some() {
            return Ok(false);
        }
        let Some(parsed) = self.stream.parse()? else {
            return Ok(false);
        };
        let Value::Object(object) = parsed.value else {
            return Err(Errno::EINVAL);
        };
        self.current = Some(Message {
            object,
            duplicate: parsed.duplicate,
        });
        Ok(true)
    }

    pub fn read(&mut self) -> Result<bool> {
        if self.current.is_some()
            || !matches!(
                self.state,
                State::AwaitingReply
                    | State::AwaitingReplyMore
                    | State::Calling
                    | State::Collecting
                    | State::IdleServer
            )
        {
            return Ok(false);
        }
        self.stream.read()
    }

    pub fn test_disconnect(&mut self) -> bool {
        if !self.state.is_alive() || !self.stream.should_disconnect(self.phase()) {
            return false;
        }
        self.set_state(State::PendingDisconnect);
        true
    }

    fn test_timeout(&mut self) -> bool {
        let deadline = self.stream.deadline(self.phase());
        if deadline == USEC_INFINITY || now(libc::CLOCK_MONOTONIC) < deadline {
            return false;
        }
        self.set_state(State::PendingTimeout);
        true
    }

    /// What to do about an error of one of the steps of processing.
    pub fn failed(&mut self) {
        if self.state.is_alive() {
            self.set_state(State::PendingDisconnect);
        } else {
            self.close();
        }
    }

    pub fn enqueue(&mut self, m: Value) -> Result {
        let fds = std::mem::take(&mut self.pushed_fds);
        let sensitive = std::mem::take(&mut self.output_sensitive);
        self.stream.enqueue(m, sensitive, fds).inspect_err(|e| {
            varlink_log_errno!(self, *e, "Failed to enqueue json message");
        })
    }

    fn enqueue_previous(&mut self, continues: bool) -> Result {
        if let Some((mut m, sensitive, fds)) = self.previous.take() {
            if continues {
                json::set_field(&mut m, "continues", Value::Bool(true))?;
            }
            self.stream.enqueue(m, sensitive, fds).inspect_err(|e| {
                varlink_log_errno!(self, *e, "Failed to enqueue json message");
            })?;
        }
        Ok(())
    }

    pub fn push_fd(&mut self, fd: OwnedFd) -> Result<usize> {
        if !self.stream.allow_fd_passing_output() {
            return Err(Errno::EPERM);
        }
        if self.pushed_fds.len() >= SCM_MAX_FD {
            return Err(Errno::ENOBUFS);
        }
        self.pushed_fds.push(fd);
        Ok(self.pushed_fds.len() - 1)
    }

    pub fn reset_fds(&mut self) {
        self.pushed_fds.clear();
    }

    pub fn set_output_sensitive(&mut self) {
        self.output_sensitive = true;
    }

    pub fn n_fds(&self) -> Result<usize> {
        if !self.stream.allow_fd_passing_input() {
            return Err(Errno::EPERM);
        }
        Ok(self.stream.input_fds.len())
    }

    pub fn peek_fd(&self, i: usize) -> Result<RawFd> {
        if i >= self.n_fds()? {
            return Err(Errno::ENXIO);
        }
        self.stream.input_fds[i]
            .as_ref()
            .map(AsRawFd::as_raw_fd)
            .ok_or(Errno::EBADF)
    }

    pub fn take_fd(&mut self, i: usize) -> Result<OwnedFd> {
        if i >= self.n_fds()? {
            return Err(Errno::ENXIO);
        }
        self.stream.input_fds[i].take().ok_or(Errno::EBADF)
    }

    /// Whether this is a state in which a reply can be sent.
    fn check_replying(&self) -> Result {
        self.check_connected()?;
        if !self.state.wants_reply() && !self.state.is_pending() {
            return Err(self.busy());
        }
        Ok(())
    }

    fn is_more(&self) -> bool {
        matches!(
            self.state,
            State::ProcessingMethodMore | State::PendingMethodMore
        )
    }

    /// Replies that do not match the definition are logged and sent nevertheless.
    fn validate_reply(&self, parameters: &Value, flags: ReplyFlags) {
        let Some((interface, method)) = self.current_method else {
            return;
        };
        let name = method.name.unwrap_or_default();
        let empty = empty_object();
        let parameters = if parameters.is_null() {
            &empty
        } else {
            parameters
        };
        match idl::varlink_idl_validate_method_reply(interface, method, parameters, flags) {
            Ok(()) => {}
            Err(e) if e.errno == Errno::EBADE => {
                varlink_log_errno!(
                    self,
                    e.errno,
                    "Method reply for {name}() has 'continues' flag set, but IDL structure doesn't allow that, ignoring"
                );
            }
            Err(e) => {
                varlink_log_errno!(
                    self,
                    e.errno,
                    "Return parameters for method reply {name}() didn't pass validation on field '{}', ignoring",
                    e.bad_field.as_deref().unwrap_or("n/a")
                );
            }
        }
    }

    /// Where the state machine goes with a reply sent. A method that is still running leaves the
    /// rest to the code that called it.
    fn replied(&mut self) {
        if self.state.is_pending() {
            self.clear_current();
            self.set_state(State::IdleServer);
        } else {
            self.set_state(State::ProcessedMethod);
        }
    }

    pub fn reply(&mut self, parameters: Value) -> Result {
        self.reply_internal(parameters, false)
    }

    fn reply_internal(&mut self, parameters: Value, skip_validation: bool) -> Result {
        json::check_strings(&parameters)?;
        self.check_replying()?;
        let hold_back = self.is_more() && self.sentinel.is_some();

        if !skip_validation {
            let flags = if hold_back {
                ReplyFlags::CONTINUES
            } else {
                ReplyFlags::empty()
            };
            self.validate_reply(&parameters, flags);
        }
        let m = message(parameters).build();
        if hold_back {
            self.enqueue_previous(true)?;
            self.previous = Some((
                m,
                std::mem::take(&mut self.output_sensitive),
                std::mem::take(&mut self.pushed_fds),
            ));
            return Ok(());
        }
        self.enqueue(m)?;
        self.replied();
        Ok(())
    }

    pub fn notify(&mut self, parameters: Value) -> Result {
        json::check_strings(&parameters)?;
        if self.sentinel.is_some() {
            return Err(varlink_log_errno!(
                self,
                Errno::EINVAL,
                "Cannot use notify() on method with sentinel set"
            ));
        }
        self.check_connected()?;
        if matches!(self.state, State::ProcessingMethod | State::PendingMethod) {
            return self.error(ERROR_EXPECTED_MORE, Value::Null);
        }
        if !self.is_more() {
            return Err(self.busy());
        }
        self.validate_reply(&parameters, ReplyFlags::CONTINUES);
        self.enqueue(message(parameters).boolean("continues", true).build())
    }

    /// Always fails, with the errno that stands for the error if it could be sent. That way a
    /// method can return the result of this.
    pub fn error(&mut self, error_id: &str, parameters: Value) -> Result {
        json::check_string(error_id)?;
        json::check_strings(&parameters)?;
        self.check_replying()?;
        self.enqueue_previous(true)?;

        // Never makes sense along with an error, and saves methods that fail half-way from having
        // to do it.
        self.reset_fds();

        match self.symbols.get(error_id) {
            None => varlink_log!(
                self,
                "No interface description defined for error '{error_id}', not validating."
            ),
            Some((interface, symbol)) => {
                let empty = empty_object();
                let p = if parameters.is_null() {
                    &empty
                } else {
                    &parameters
                };
                if let Err(e) = idl::varlink_idl_validate_error(interface, symbol, p) {
                    varlink_log_errno!(
                        self,
                        e.errno,
                        "Parameters for error {error_id} didn't pass validation on field '{}', ignoring",
                        e.bad_field.as_deref().unwrap_or("n/a")
                    );
                }
            }
        }

        let errno = error_to_errno(error_id, &parameters);
        self.enqueue(
            Builder::new()
                .string("error", error_id)
                .non_empty("parameters", parameters)
                .build(),
        )?;
        self.replied();
        Err(errno)
    }

    /// Sends what the sentinel stands for, or the reply held back because of it.
    pub fn dispatch_sentinel(&mut self) -> Result {
        if self.previous.is_some() {
            self.enqueue_previous(false)?;
            self.replied();
            return Ok(());
        }
        match self.sentinel.take() {
            None => Ok(()),
            // Not validated, as nothing is not what the definition of a reply says.
            Some(Sentinel::Empty) => self.reply_internal(Value::Null, true),
            Some(Sentinel::Error(id)) => {
                let r = self.error(&id, Value::Null);
                // The errno only stands for the error. Whether it was sent shows in the state.
                if matches!(self.state, State::ProcessedMethod | State::IdleServer) {
                    return Ok(());
                }
                r
            }
        }
    }

    pub fn set_sentinel(&mut self, sentinel: Sentinel) -> Result {
        match self.state {
            State::ProcessingMethodOneway => Ok(()),
            State::ProcessingMethod
            | State::ProcessingMethodMore
            | State::PendingMethod
            | State::PendingMethodMore => {
                self.sentinel = Some(sentinel);
                Ok(())
            }
            _ => Err(Errno::EUCLEAN),
        }
    }

    /// Replies to a request for an upgrade. The descriptors change hands once that is written.
    pub fn respond_and_upgrade(&mut self, parameters: Value) -> Result {
        json::check_strings(&parameters)?;
        self.check_connected()?;
        if !self.state.wants_reply()
            && !self.state.is_pending()
            && self.state != State::ProcessingMethodOneway
        {
            return Err(self.busy());
        }
        if !matches!(
            self.state,
            State::ProcessingMethodUpgrade | State::PendingMethodUpgrade
        ) {
            return Err(varlink_log_errno!(
                self,
                Errno::EPROTO,
                "Method call did not request a protocol upgrade"
            ));
        }
        // Not possible unless the client did not wait for the reply, since reads are bounded.
        if self.stream.has_buffered_input() {
            return Err(varlink_log_errno!(
                self,
                Errno::EBADMSG,
                "Unexpected buffered data from client during protocol upgrade"
            ));
        }
        self.validate_reply(&parameters, ReplyFlags::empty());
        self.enqueue(message(parameters).build())?;
        if self.state == State::PendingMethodUpgrade {
            self.clear_current();
            self.set_state(State::Upgrading);
        } else {
            self.set_state(State::ProcessedMethodUpgrade);
        }
        Ok(())
    }

    /// Hands out the descriptors for the protocol that follows Varlink on this connection.
    pub fn take_upgrade_fds(&mut self) -> Result<(OwnedFd, OwnedFd)> {
        if self.stream.has_buffered_input() {
            return Err(varlink_log_errno!(
                self,
                Errno::EPROTO,
                "Unexpected buffered data during protocol upgrade, refusing"
            ));
        }
        self.stream.take_fds()
    }

    pub fn flush(&mut self) -> Result<bool> {
        self.check_connected()?;
        self.stream.flush()
    }

    pub fn ready(&self) -> bool {
        match self.state {
            State::IdleServer => self.current.is_some(),
            State::PendingDisconnect | State::PendingTimeout => true,
            // Everything written, and the descriptors not handed out yet.
            State::Upgrading => self.stream.has_buffered_output() != Ok(true),
            _ => false,
        }
    }
}

/// The parameters of [`ERROR_SYSTEM`], which carry an errno in a form that programs on other
/// systems can make sense of.
pub fn error_errno_parameters(error: Errno) -> Value {
    Builder::new()
        .string("origin", "linux")
        .integer("errno", error as i32)
        .string_non_empty("errnoName", errno_to_name(error as i32))
        .build()
}

/// The errno closest to an error, `EBADR` if there is none.
pub fn error_to_errno(error: &str, parameters: &Value) -> Errno {
    match error {
        ERROR_DISCONNECTED => return Errno::ECONNRESET,
        ERROR_TIMEOUT => return Errno::ETIMEDOUT,
        ERROR_PROTOCOL => return Errno::EPROTO,
        ERROR_INTERFACE_NOT_FOUND => return Errno::EADDRNOTAVAIL,
        ERROR_METHOD_NOT_FOUND => return Errno::ENXIO,
        ERROR_METHOD_NOT_IMPLEMENTED => return Errno::ENOTTY,
        ERROR_INVALID_PARAMETER => return Errno::EINVAL,
        ERROR_PERMISSION_DENIED => return Errno::EACCES,
        ERROR_EXPECTED_MORE => return Errno::EBADE,
        ERROR_EXPECTED_UPGRADE => return Errno::EPROTOTYPE,
        ERROR_SYSTEM => {}
        _ => return Errno::EBADR,
    }
    // Errnos of other systems are different ones.
    if parameters.get("origin").is_some_and(|o| o != "linux") {
        return Errno::EBADR;
    }
    let errno = match parameters.get("errnoName") {
        Some(name) => name.as_str().and_then(errno_from_name),
        None => parameters
            .get("errno")
            .and_then(json::integer)
            .filter(|i| (1..=4095).contains(i))
            .map(|i| i as i32),
    };
    errno
        .map(Errno::from_raw)
        .filter(|e| *e != Errno::UnknownErrno)
        .unwrap_or(Errno::EBADR)
}

/// Whether an error is about an invalid parameter, and about the one called `name` if given.
pub fn error_is_invalid_parameter(
    error: Option<&str>,
    parameters: &Value,
    name: Option<&str>,
) -> bool {
    error == Some(ERROR_INVALID_PARAMETER)
        && name.is_none_or(|n| parameters.get("parameter").is_some_and(|p| p == n))
}

/// The reply to a call, or one of several.
#[derive(Debug)]
pub struct Reply {
    /// Never null: an object, or for a collected reply an array of objects.
    pub parameters: Value,
    pub error_id: Option<String>,
    pub flags: ReplyFlags,
    /// What came along. Empty unless [`Varlink::set_allow_fd_passing_input`] was called.
    pub fds: Vec<Option<OwnedFd>>,
}

impl Reply {
    /// The parameters, or the errno that stands for the error.
    pub fn into_result(self) -> Result<Value> {
        match &self.error_id {
            None => Ok(self.parameters),
            Some(id) => Err(error_to_errno(id, &self.parameters)),
        }
    }

    /// Whether more replies follow this one.
    pub fn continues(&self) -> bool {
        self.flags.contains(ReplyFlags::CONTINUES)
    }

    pub fn peek_fd(&self, i: usize) -> Result<BorrowedFd<'_>> {
        let fd = self.fds.get(i).ok_or(Errno::ENXIO)?;
        fd.as_ref().map(AsFd::as_fd).ok_or(Errno::EBADF)
    }

    pub fn take_fd(&mut self, i: usize) -> Result<OwnedFd> {
        self.fds
            .get_mut(i)
            .ok_or(Errno::ENXIO)?
            .take()
            .ok_or(Errno::EBADF)
    }

    fn local(error_id: &str) -> Self {
        Reply {
            parameters: empty_object(),
            error_id: Some(error_id.to_owned()),
            flags: ReplyFlags::ERROR | ReplyFlags::LOCAL,
            fds: Vec::new(),
        }
    }
}

/// What came of one step of [`Varlink::process`].
#[derive(Debug)]
pub enum Step {
    /// Nothing to do until one of the descriptors is ready, or the timeout elapses.
    Idle,
    /// Something was done, and there may be more.
    Progress,
    /// A reply to a call made with [`Varlink::invoke`] or [`Varlink::observe`]. Errors made up
    /// here (disconnected, timed out, ...) come this way too, with [`ReplyFlags::LOCAL`] set.
    Reply(Reply),
}

/// The client side of a connection.
///
/// The simplest use blocks for each call:
///
/// ```no_run
/// use sd_varlink::{Varlink, json::Builder};
/// # fn main() -> sd_basic::Result<()> {
/// let mut link = Varlink::connect_address("/run/systemd/io.systemd.Hostname")?;
/// let info = link.call("io.systemd.Hostname.Describe", Builder::new())?;
/// println!("{}", info["Hostname"]);
/// # Ok(()) }
/// ```
///
/// From an event loop, queue calls with [`send`](Self::send), [`invoke`](Self::invoke) or
/// [`observe`](Self::observe), poll [`fd`](Self::fd) for [`events`](Self::events) until
/// [`timeout`](Self::timeout), hand the result to [`handle_revents`](Self::handle_revents) and
/// then call [`process`](Self::process) until it returns [`Step::Idle`].
///
/// Dropping the client closes the connection, without waiting for output to be written: see
/// [`flush`](Self::flush).
pub struct Varlink(Connection);

impl Drop for Varlink {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Varlink {
    fn new() -> Self {
        Varlink(Connection::new(State::IdleClient))
    }

    /// Connects to a path, or to a name in the abstract namespace that starts with '@'. Does not
    /// wait for the connection to be established.
    pub fn connect_address(address: &str) -> Result<Self> {
        let mut v = Self::new();
        v.0.stream.connect_address(address)?;
        v.mark();
        Ok(v)
    }

    fn mark(&self) {
        if let Some(fd) = self.0.stream.single_fd() {
            let _ = mark_varlink_socket(fd, "client");
        }
    }

    /// Takes over a socket that is connected already.
    pub fn connect_fd(fd: OwnedFd) -> Result<Self> {
        fd_nonblock(fd.as_fd(), true)?;
        let mut v = Self::new();
        v.0.stream.attach_fd(fd)?;
        v.mark();
        Ok(v)
    }

    /// Takes over one descriptor to read from and one to write to. `ucred` is who to report as
    /// the peer, which the kernel does not know for these.
    pub fn connect_fd_pair(input: OwnedFd, output: OwnedFd, ucred: Option<UCred>) -> Result<Self> {
        fd_nonblock(input.as_fd(), true)?;
        fd_nonblock(output.as_fd(), true)?;
        let mut v = Self::new();
        v.0.stream.attach_fd_pair(input, output)?;
        if let Some(u) = ucred {
            v.0.stream.set_peer_ucred(u);
        }
        Ok(v)
    }

    /// Starts a program and talks to it over the socket it gets as `$LISTEN_FDS`. The process is
    /// terminated and waited for when the connection is closed. Without arguments the command
    /// itself is the only one.
    pub fn connect_exec<S: AsRef<str>>(command: &str, argv: &[S]) -> Result<Self> {
        let argv: Vec<&str> = if argv.is_empty() {
            vec![command]
        } else {
            argv.iter().map(AsRef::as_ref).collect()
        };
        log_debug!("Forking off Varlink child process '{command}'.");

        let (client, server) = socketpair()?;
        fd_nonblock(server.as_fd(), false)?;
        let child = process::spawn(command, &argv, process::Fds::Listen(&server))?;
        drop(server);
        Self::connect_child(child, client)
    }

    fn connect_child(child: Child, fd: OwnedFd) -> Result<Self> {
        let mut v = Self::new();
        v.0.stream.attach_fd(fd)?;
        v.0.exec = Some(child);
        Ok(v)
    }

    /// `HOST:PATH`: a socket on another host, by way of OpenSSH's `-W`.
    fn connect_ssh_unix(where_: &str) -> Result<Self> {
        let ssh = ssh_path()?;
        let Some((host, path)) = where_.split_once(':') else {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EINVAL,
                "SSH specification lacks a : separator between host and path, refusing: {where_}"
            ));
        };
        if !path.starts_with('/') {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Remote AF_UNIX socket path is not absolute, refusing: {path}"
            ));
        }
        let path = path_simplify(path);
        if !path_is_normalized(&path) {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Specified path is not normalized, refusing: {path}"
            ));
        }

        log_debug!("Forking off SSH child process '{ssh} -W {path} {host}'.");
        let (client, server) = socketpair()?;
        fd_nonblock(server.as_fd(), false)?;
        let child = process::spawn(
            &ssh,
            &["ssh", "-W", &path, host],
            process::Fds::Stdio(&server, &server),
        )?;
        drop(server);
        Self::connect_child(child, client)
    }

    /// `HOST:COMMAND`: the standard input and output of a command on another host.
    fn connect_ssh_exec(where_: &str) -> Result<Self> {
        use sd_basic::extract_word::ExtractFlags;
        use sd_basic::strv::strv_split_full;

        let ssh = ssh_path()?;
        let Some((host, command)) = where_.split_once(':') else {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EINVAL,
                "SSH specification lacks a : separator between host and path, refusing: {where_}"
            ));
        };
        let command = strv_split_full(
            command,
            None,
            ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE,
        )
        .inspect_err(|e| {
            log_debug_errno!(e, "Failed to split command line");
        })?;
        if command.is_empty() {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Remote command line is empty, refusing."
            ));
        }
        let mut argv = vec![
            "ssh",
            "-e",
            "none",
            "-T",
            host,
            "env",
            "SYSTEMD_VARLINK_LISTEN=-",
        ];
        argv.extend(command.iter().map(String::as_str));

        log_debug!("Forking off SSH child process: {}", argv.join(" "));
        let (stdin, input) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
        let (output, stdout) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
        let child = process::spawn(&ssh, &argv, process::Fds::Stdio(&stdin, &stdout))?;
        let mut v = Self::connect_fd_pair(output, input, None)?;
        v.0.exec = Some(child);
        Ok(v)
    }

    /// Connects to one of
    ///
    /// * `unix:PATH`, `unix:@NAME`
    /// * `exec:PATH`, a program to start, see [`connect_exec`](Self::connect_exec)
    /// * `ssh-unix:HOST:PATH` (or `ssh:`), `ssh-exec:HOST:COMMAND`
    /// * `SCHEME:...`, if there is a bridge for the scheme: a program that is started with the
    ///   URL as its argument
    pub fn connect_url(url: &str) -> Result<Self> {
        let Some((scheme, p)) = url.split_once(':') else {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EPROTONOSUPPORT,
                "Invalid URL '{url}': does not contain a ':'"
            ));
        };
        if !matches!(scheme, "unix" | "exec" | "ssh" | "ssh-unix" | "ssh-exec") {
            return Self::connect_bridge(scheme, url);
        }
        // The reference library has parameters after the path, which nothing here supports.
        if p.contains([';', '?', '#']) {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EPROTONOSUPPORT,
                "URL parameterization with ';', '?', '#' not supported."
            ));
        }
        match scheme {
            "ssh" | "ssh-unix" => Self::connect_ssh_unix(p),
            "ssh-exec" => Self::connect_ssh_exec(p),
            "exec" => Self::connect_exec::<&str>(&absolute_path(p)?, &[]),
            _ if p.starts_with('@') => Self::connect_address(p),
            _ => Self::connect_address(&absolute_path(p)?),
        }
    }

    fn connect_bridge(scheme: &str, url: &str) -> Result<Self> {
        if !is_valid_url_scheme(scheme) {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EPROTONOSUPPORT,
                "URL scheme not valid as bridge name: {scheme}"
            ));
        }
        let dir = secure_getenv("SYSTEMD_VARLINK_BRIDGES_DIR");
        let bridge = format!("{}/{scheme}", dir.as_deref().unwrap_or(VARLINK_BRIDGES_DIR));
        match nix::unistd::access(bridge.as_str(), nix::unistd::AccessFlags::X_OK) {
            Ok(()) => Self::connect_exec(&bridge, &[bridge.as_str(), url]),
            Err(Errno::ENOENT) => Err(log_full_errno_field!(
                LOG_DEBUG,
                Errno::EPROTONOSUPPORT,
                "URL scheme '{scheme}' not supported (and no auxiliary bridge binary is available)."
            )),
            Err(e) => Err(log_debug_errno!(
                e,
                "Failed to look up varlink bridge binary '{bridge}'"
            )),
        }
    }

    /// The descriptor to poll, `EBADF` if there are two of them.
    pub fn fd(&self) -> Result<RawFd> {
        self.0.check_connected()?;
        self.0.stream.single_fd().ok_or(Errno::EBADF)
    }

    /// The descriptor to poll for the `POLLIN` in [`events`](Self::events).
    pub fn input_fd(&self) -> Result<RawFd> {
        self.0.check_connected()?;
        self.0.stream.input_fd().ok_or(Errno::EBADF)
    }

    /// The descriptor to poll for the `POLLOUT` in [`events`](Self::events).
    pub fn output_fd(&self) -> Result<RawFd> {
        self.0.check_connected()?;
        self.0.stream.output_fd().ok_or(Errno::EBADF)
    }

    /// The `poll()` events to wait for.
    pub fn events(&self) -> Result<i16> {
        self.0.check_connected()?;
        Ok(self.0.stream.events(self.0.phase()).bits())
    }

    /// When to call [`process`](Self::process) even without an event, on `CLOCK_MONOTONIC`.
    /// [`USEC_INFINITY`] for never.
    pub fn timeout(&self) -> Result<Usec> {
        self.0.check_connected()?;
        Ok(self.0.stream.deadline(self.0.phase()))
    }

    /// Takes note of what `poll()` returned.
    pub fn handle_revents(&mut self, revents: i16) {
        self.0
            .stream
            .handle_revents(PollFlags::from_bits_truncate(revents));
    }

    /// Whether [`process`](Self::process) has something to do without waiting for an event.
    pub fn ready(&self) -> bool {
        self.0.ready()
    }

    /// Does one step of what there is to do, and never blocks.
    ///
    /// An error is the end of the connection. The next call then returns that as a [`Reply`],
    /// and the one after that fails with `ENOTCONN`.
    pub fn process(&mut self) -> Result<Step> {
        self.0.check_connected()?;
        self.process_step().inspect_err(|_| self.0.failed())
    }

    fn process_step(&mut self) -> Result<Step> {
        let v = &mut self.0;
        if v.write().inspect_err(|e| {
            log_debug_errno!(e, "varlink: Write failed");
        })? {
            return Ok(Step::Progress);
        }
        if let Some(step) = Self::dispatch_reply(v) {
            return Ok(step);
        }
        if v.parse_message()? || v.read()? || v.test_disconnect() {
            return Ok(Step::Progress);
        }
        if v.state() == State::PendingDisconnect {
            v.close();
            return Ok(Step::Reply(Reply::local(ERROR_DISCONNECTED)));
        }
        if v.test_timeout() {
            return Ok(Step::Progress);
        }
        if v.state() == State::PendingTimeout {
            v.close();
            return Ok(Step::Reply(Reply::local(ERROR_TIMEOUT)));
        }
        Ok(Step::Idle)
    }

    fn dispatch_reply(v: &mut Connection) -> Option<Step> {
        if !matches!(
            v.state(),
            State::AwaitingReply | State::AwaitingReplyMore | State::Calling | State::Collecting
        ) {
            return None;
        }
        let current = v.current.as_mut()?;

        let Ok((parameters, error_id, flags)) = parse_reply(current).and_then(|r| {
            // Several replies only if that was asked for, and none after an error.
            if r.2.contains(ReplyFlags::CONTINUES)
                && (r.1.is_some()
                    || !matches!(v.state, State::AwaitingReplyMore | State::Collecting))
            {
                return Err(Errno::EINVAL);
            }
            Ok(r)
        }) else {
            v.set_state(State::ProcessingFailure);
            v.close();
            return Some(Step::Reply(Reply::local(ERROR_PROTOCOL)));
        };

        match v.state() {
            State::Calling | State::Collecting => {
                v.current_parameters = Some(Rc::new(parameters));
                v.current_reply_flags = flags;
                let state = if v.state() == State::Calling {
                    State::Called
                } else {
                    State::CollectingReply
                };
                v.set_state(state);
                Some(Step::Progress)
            }
            _ => {
                let reply = Reply {
                    parameters,
                    error_id,
                    flags,
                    fds: std::mem::take(&mut v.stream.input_fds),
                };
                v.clear_current();
                if !reply.continues() {
                    v.n_pending -= 1;
                    v.set_state(if v.n_pending == 0 {
                        State::IdleClient
                    } else {
                        State::AwaitingReply
                    });
                }
                Some(Step::Reply(reply))
            }
        }
    }

    /// Blocks until there is something to [`process`](Self::process), at most `timeout`
    /// microseconds. Returns `false` if nothing happened in that time.
    pub fn wait(&mut self, timeout: Usec) -> Result<bool> {
        self.0.check_connected()?;
        let phase = self.0.phase();
        self.0.stream.wait(phase, timeout)
    }

    /// Whether there is nothing going on: no reply to wait for, or no connection.
    pub fn is_idle(&self) -> bool {
        matches!(self.0.state(), State::IdleClient | State::Disconnected)
    }

    pub fn is_connected(&self) -> bool {
        self.0.state() != State::Disconnected
    }

    /// Blocks until all output is written.
    pub fn flush(&mut self) -> Result {
        self.0.flush().map(|_| ())
    }

    pub fn close(&mut self) {
        self.0.close();
    }

    fn check_can_queue(&self) -> Result {
        self.0.check_connected()?;
        match self.0.state() {
            State::IdleClient | State::AwaitingReply => Ok(()),
            _ => Err(self.0.busy()),
        }
    }

    fn check_idle(&self) -> Result {
        self.0.check_connected()?;
        match self.0.state() {
            State::IdleClient => Ok(()),
            _ => Err(self.0.busy()),
        }
    }

    /// Queues a call that has no reply.
    pub fn send(&mut self, method: &str, parameters: impl Into<Value>) -> Result {
        let m = method_message(method, parameters.into())?.boolean("oneway", true);
        self.check_can_queue()?;
        self.0.enqueue(m.build())?;
        self.0.stream.mark_activity();
        Ok(())
    }

    /// Queues a call whose reply [`process`](Self::process) returns. Several calls may wait for
    /// their replies, which come in the order of the calls.
    pub fn invoke(&mut self, method: &str, parameters: impl Into<Value>) -> Result {
        let m = method_message(method, parameters.into())?;
        self.check_can_queue()?;
        self.enqueue_call(m, State::AwaitingReply)
    }

    /// Queues a call that may have any number of replies, all returned by
    /// [`process`](Self::process). No other call may be made until the last one.
    pub fn observe(&mut self, method: &str, parameters: impl Into<Value>) -> Result {
        let m = method_message(method, parameters.into())?.boolean("more", true);
        self.check_idle()?;
        self.enqueue_call(m, State::AwaitingReplyMore)
    }

    fn enqueue_call(&mut self, m: Builder, state: State) -> Result {
        self.0.enqueue(m.build())?;
        self.0.set_state(state);
        self.0.n_pending += 1;
        self.0.stream.mark_activity();
        Ok(())
    }

    /// Processes until `state` is left, and fails unless that was because of a reply.
    fn wait_for_reply(&mut self, state: State) -> Result {
        while self.0.state() == state {
            if matches!(self.process()?, Step::Idle) {
                self.wait(USEC_INFINITY)?;
            }
        }
        match self.0.state() {
            State::Called | State::CollectingReply => Ok(()),
            State::PendingTimeout => Err(varlink_log_errno!(
                self.0,
                Errno::ETIME,
                "Connection timed out"
            )),
            _ => Err(varlink_log_errno!(
                self.0,
                Errno::ECONNRESET,
                "Connection was closed"
            )),
        }
    }

    /// The reply [`wait_for_reply`](Self::wait_for_reply) waited for.
    fn take_reply(&mut self) -> Reply {
        let v = &mut self.0;
        let error_id = v
            .current
            .as_ref()
            .and_then(|m| m.object.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let parameters = v.current_parameters.take();
        let reply = Reply {
            parameters: parameters.map_or_else(empty_object, Rc::unwrap_or_clone),
            error_id,
            flags: v.current_reply_flags,
            fds: std::mem::take(&mut v.stream.input_fds),
        };
        v.clear_current();
        reply
    }

    fn call_internal(&mut self, m: Builder) -> Result<Reply> {
        self.check_idle()?;
        self.enqueue_call(m, State::Calling)?;
        self.wait_for_reply(State::Calling)?;
        self.0.n_pending -= 1;
        Ok(self.take_reply())
    }

    /// Calls a method and blocks until the reply is there. Fails only if that did not work out,
    /// not for a reply that is an error.
    pub fn call_full(&mut self, method: &str, parameters: impl Into<Value>) -> Result<Reply> {
        let reply = self.call_internal(method_message(method, parameters.into())?)?;
        self.0.set_state(State::IdleClient);
        Ok(reply)
    }

    /// [`call_full`](Self::call_full) for callers that only want the parameters, and an errno for
    /// everything else.
    pub fn call(&mut self, method: &str, parameters: impl Into<Value>) -> Result<Value> {
        self.call_full(method, parameters)?.into_result()
    }

    /// Calls a method that takes the connection over for another protocol. With the reply come
    /// the descriptors to read from and write to, unless it is an error.
    pub fn call_and_upgrade(
        &mut self,
        method: &str,
        parameters: impl Into<Value>,
    ) -> Result<(Reply, Option<(OwnedFd, OwnedFd)>)> {
        let m = method_message(method, parameters.into())?.boolean("upgrade", true);
        self.0.stream.bounded_reads = true;
        let r = self.call_internal(m);
        let reply = match r {
            Ok(reply) if reply.error_id.is_none() => reply,
            r => {
                self.0.stream.bounded_reads = false;
                let reply = r?;
                self.0.set_state(State::IdleClient);
                return Ok((reply, None));
            }
        };
        // There is no way back if this fails: the server does not speak Varlink anymore.
        let fds = self.0.take_upgrade_fds();
        self.0.set_state(State::Disconnected);
        Ok((reply, Some(fds?)))
    }

    /// Calls a method with several replies and blocks for all of them. The parameters of the
    /// result are an array of those of the replies, unless one of them is an error: then it is
    /// that one.
    pub fn collect_full(&mut self, method: &str, parameters: impl Into<Value>) -> Result<Reply> {
        let m = method_message(method, parameters.into())?.boolean("more", true);
        self.check_idle()?;
        let mut collected = Vec::new();
        let mut fds = Vec::new();

        self.enqueue_call(m, State::Collecting)?;
        loop {
            self.wait_for_reply(State::Collecting)?;
            let reply = self.take_reply();
            if !reply.continues() {
                self.0.set_state(State::IdleClient);
                self.0.n_pending -= 1;
            }
            if reply.error_id.is_some() {
                return Ok(reply);
            }
            if collected.len() >= COLLECT_MAX {
                return Err(varlink_log_errno!(
                    self.0,
                    Errno::E2BIG,
                    "Number of reply messages grew too large ({}) while collecting",
                    collected.len()
                ));
            }
            let continues = reply.continues();
            fds.extend(reply.fds);
            collected.push(reply.parameters);
            if !continues {
                return Ok(Reply {
                    parameters: Value::Array(collected),
                    error_id: None,
                    flags: reply.flags,
                    fds,
                });
            }
            self.0.set_state(State::Collecting);
        }
    }

    /// [`collect_full`](Self::collect_full) with an errno in place of an error.
    pub fn collect(&mut self, method: &str, parameters: impl Into<Value>) -> Result<Vec<Value>> {
        match self.collect_full(method, parameters)?.into_result()? {
            Value::Array(a) => Ok(a),
            v => Ok(vec![v]),
        }
    }

    /// Attaches a descriptor to the next message, and returns its index there. Needs
    /// [`set_allow_fd_passing_output`](Self::set_allow_fd_passing_output).
    pub fn push_fd(&mut self, fd: OwnedFd) -> Result<usize> {
        self.0.push_fd(fd)
    }

    pub fn push_dup_fd(&mut self, fd: BorrowedFd<'_>) -> Result<usize> {
        self.0.push_fd(fd_dup(fd)?)
    }

    /// Closes what was pushed since the last message.
    pub fn reset_fds(&mut self) {
        self.0.reset_fds();
    }

    pub fn set_allow_fd_passing_input(&mut self, b: bool) -> Result {
        self.0.stream.set_allow_fd_passing_input(b, true)
    }

    pub fn set_allow_fd_passing_output(&mut self, b: bool) -> Result {
        self.0.stream.set_allow_fd_passing_output(b)
    }

    /// How long to wait for a reply, in microseconds. 0 for the default of 45 seconds.
    pub fn set_relative_timeout(&mut self, timeout: Usec) {
        self.0.stream.set_timeout(match timeout {
            0 => DEFAULT_TIMEOUT_USEC,
            t => t,
        });
    }

    /// What log messages call this connection.
    pub fn set_description(&mut self, description: impl Into<String>) {
        self.0.stream.set_description(description.into());
    }

    pub fn description(&self) -> &str {
        self.0.stream.description()
    }

    /// Keeps the parameters of replies out of the log, and wipes them from the buffers.
    pub fn set_input_sensitive(&mut self) {
        self.0.stream.input_sensitive = true;
    }

    /// Does the same for the parameters of the next message sent, and only that.
    pub fn set_output_sensitive(&mut self) {
        self.0.set_output_sensitive();
    }

    pub fn peer_uid(&mut self) -> Result<libc::uid_t> {
        peer_uid(&mut self.0)
    }

    pub fn peer_gid(&mut self) -> Result<libc::gid_t> {
        peer_gid(&mut self.0)
    }

    pub fn peer_pid(&mut self) -> Result<libc::pid_t> {
        peer_pid(&mut self.0)
    }

    pub fn peer_pidfd(&mut self) -> Result<BorrowedFd<'_>> {
        self.0.stream.peer_pidfd().map(borrow)
    }
}

/// `ENODATA` where the kernel did not say, for example for an unmapped user.
pub(crate) fn peer_uid(v: &mut Connection) -> Result<libc::uid_t> {
    let uid = v.stream.peer_ucred()?.uid;
    if !uid_is_valid(uid) {
        return Err(varlink_log_errno!(v, Errno::ENODATA, "Peer UID is invalid"));
    }
    Ok(uid)
}

pub(crate) fn peer_gid(v: &mut Connection) -> Result<libc::gid_t> {
    let gid = v.stream.peer_ucred()?.gid;
    if !uid_is_valid(gid) {
        return Err(varlink_log_errno!(v, Errno::ENODATA, "Peer GID is invalid"));
    }
    Ok(gid)
}

pub(crate) fn peer_pid(v: &mut Connection) -> Result<libc::pid_t> {
    let pid = v.stream.peer_ucred()?.pid;
    if pid <= 0 {
        return Err(varlink_log_errno!(v, Errno::ENODATA, "Peer PID is invalid"));
    }
    Ok(pid)
}

/// Takes the fields of a reply apart. Unknown ones and those that are there twice are errors.
fn parse_reply(m: &mut Message) -> Result<(Value, Option<String>, ReplyFlags)> {
    if m.duplicate.as_ref().is_some_and(|d| d.len() == 1) {
        return Err(Errno::EINVAL);
    }
    let mut parameters = Value::Null;
    let mut error_id = None;
    let mut flags = ReplyFlags::empty();
    for (k, e) in &mut m.object {
        match (k.as_str(), e) {
            ("error", Value::String(s)) => {
                error_id = Some(s.clone());
                flags |= ReplyFlags::ERROR;
            }
            ("parameters", e @ (Value::Object(_) | Value::Null)) => parameters = e.take(),
            ("continues", Value::Bool(b)) => flags.set(ReplyFlags::CONTINUES, *b),
            _ => return Err(Errno::EINVAL),
        }
    }
    if parameters.is_null() {
        parameters = empty_object();
    }
    Ok((parameters, error_id, flags))
}

/// Takes a call apart: the method, its parameters and flags, of which there may be only one.
/// The parameters are moved out of the message, and are not there if it is dispatched again.
pub(crate) fn parse_call(m: &mut Message) -> Result<(String, Value, MethodFlags)> {
    if m.duplicate.as_ref().is_some_and(|d| d.len() == 1) {
        return Err(Errno::EINVAL);
    }
    let mut method = None;
    let mut parameters = Value::Null;
    let mut flags = MethodFlags::empty();
    for (k, e) in &mut m.object {
        let flag = match (k.as_str(), e) {
            ("method", Value::String(s)) => {
                method = Some(s.clone());
                continue;
            }
            ("parameters", e @ (Value::Object(_) | Value::Null)) => {
                parameters = e.take();
                continue;
            }
            ("oneway", Value::Bool(b)) => (MethodFlags::ONEWAY, *b),
            ("more", Value::Bool(b)) => (MethodFlags::MORE, *b),
            ("upgrade", Value::Bool(b)) => (MethodFlags::UPGRADE, *b),
            _ => return Err(Errno::EINVAL),
        };
        if !flags.is_empty() {
            return Err(Errno::EINVAL);
        }
        flags.set(flag.0, flag.1);
    }
    if parameters.is_null() {
        parameters = empty_object();
    }
    Ok((method.ok_or(Errno::EINVAL)?, parameters, flags))
}

fn socketpair() -> Result<(OwnedFd, OwnedFd)> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType};
    let (client, server) = nix::sys::socket::socketpair(
        AddressFamily::Unix,
        SockType::Stream,
        None,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
    )
    .inspect_err(|e| {
        log_debug_errno!(e, "Failed to allocate AF_UNIX socket pair");
    })?;
    let _ = mark_varlink_socket(client.as_raw_fd(), "client");
    let _ = mark_varlink_socket(server.as_raw_fd(), "server");
    Ok((client, server))
}

fn ssh_path() -> Result<String> {
    let ssh = secure_getenv("SYSTEMD_SSH").unwrap_or_else(|| "ssh".into());
    if !path_is_valid(&ssh) {
        return Err(log_full_errno_field!(
            LOG_DEBUG,
            Errno::EINVAL,
            "SSH path is not valid, refusing: {ssh}"
        ));
    }
    Ok(ssh)
}

fn absolute_path(p: &str) -> Result<String> {
    if !p.starts_with('/') {
        return Err(log_full_errno_field!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Specified path not absolute, refusing."
        ));
    }
    let p = path_simplify(p);
    if !path_is_normalized(&p) {
        return Err(log_full_errno_field!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Specified path is not normalized, refusing."
        ));
    }
    Ok(p)
}

/// Loosely following RFC 1738, and strict enough for a file name.
fn is_valid_url_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
        && sd_basic::path_util::filename_is_valid(s)
}
