//! `src/shared/qmp-client.c`: commands to QEMU by way of its machine protocol, and the events that it sends.
//!
//! What a reply leads to is a callback, never a coroutine: see "The event loop" in docs/ARCHITECTURE.md.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::fd_util::fd_nonblock;
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::{Errno, Result, log_debug};
use sd_event::{Enabled, Fired, HasEventLoop, SourceId};
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::json_stream::{JsonStream, Phase};

macro_rules! client_log {
    ($c:expr, $($arg:tt)+) => {
        log_debug!("{}: {}", $c.0.stream.borrow().description(), format_args!($($arg)+))
    };
}
macro_rules! client_log_errno {
    ($c:expr, $e:expr, $($arg:tt)+) => {{
        let e: Errno = $e;
        client_log!($c, "{}: {}", format_args!($($arg)+), sd_basic::errno::strerror(e));
        e
    }};
}

/// Why there is no result: QEMU has refused the command and says why, or its reply never came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QmpError {
    /// `EIO` if there is a description.
    pub errno: Errno,
    pub desc: Option<String>,
}

impl From<Errno> for QmpError {
    fn from(errno: Errno) -> Self {
        Self { errno, desc: None }
    }
}

/// What a command returns, null if that is nothing.
pub type QmpResult = std::result::Result<Value, QmpError>;

/// Gets the reply to a command. An error is only logged.
pub type QmpCommandCallback<M> = Box<dyn FnOnce(&mut M, &QmpClient<M>, QmpResult) -> Result>;
/// Gets the name of an event and its data. An error is only logged.
pub type QmpEventCallback<M> = Rc<dyn Fn(&mut M, &QmpClient<M>, &str, Option<&Value>) -> Result>;
pub type QmpDisconnectCallback<M> = Rc<dyn Fn(&mut M, &QmpClient<M>)>;

/// The arguments of a command, and descriptors to go with it.
#[derive(Default)]
pub struct QmpClientArgs {
    pub arguments: Option<Value>,
    pub fds: Vec<OwnedFd>,
}

impl QmpClientArgs {
    pub fn new(arguments: impl Into<Value>) -> Self {
        Self {
            arguments: Some(arguments.into()),
            fds: Vec::new(),
        }
    }

    pub fn with_fd(arguments: impl Into<Value>, fd: OwnedFd) -> Self {
        Self {
            arguments: Some(arguments.into()),
            fds: vec![fd],
        }
    }
}

struct ClientData<M> {
    stream: RefCell<JsonStream>,
    /// For the socket, and for what there is to do without an event on it.
    sources: Cell<Option<(SourceId, SourceId)>>,
    next_id: Cell<u64>,
    /// The commands that wait for a reply, by their ID. Those without a callback are [`QmpClient::call`]'s.
    slots: RefCell<BTreeMap<u64, Option<QmpCommandCallback<M>>>>,
    event_callback: RefCell<Option<QmpEventCallback<M>>>,
    disconnect_callback: RefCell<Option<QmpDisconnectCallback<M>>>,
    next_fdset_id: Cell<u64>,
    disconnected: Cell<bool>,
    /// A message that was read and not dispatched yet.
    current: RefCell<Option<Value>>,
}

/// A connection to QEMU. Clones are handles to the same one.
///
/// It has to be closed with [`close`](Self::close) at the end: only then those who still wait for a reply hear that there
/// will be none.
pub struct QmpClient<M>(Rc<ClientData<M>>);

impl<M> Clone for QmpClient<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// A command whose reply is not of interest anymore once this is dropped.
pub struct QmpSlot<M> {
    client: QmpClient<M>,
    id: u64,
}

impl<M> QmpSlot<M> {
    /// `None` after the reply, or if there will be none.
    pub fn client(&self) -> Option<&QmpClient<M>> {
        let pending = self.client.0.slots.borrow().contains_key(&self.id);
        pending.then_some(&self.client)
    }
}

impl<M> Drop for QmpSlot<M> {
    fn drop(&mut self) {
        let slot = self.client.0.slots.borrow_mut().remove(&self.id);
        drop(slot);
    }
}

/// QEMU's "class" is nearly always "GenericError", only the description says something.
fn qmp_extract_error_description(v: &Value) -> Option<String> {
    let desc = v.get("error")?.get("desc").map(|d| d.as_str());
    match desc {
        Some(desc) => desc.map(str::to_owned),
        None => Some("unspecified error".to_owned()),
    }
}

/// `None` if there is no ID, as in errors about something that is no command.
fn qmp_extract_response_id(v: &Value) -> Result<Option<u64>> {
    let Some(id) = v.get("id") else {
        return Ok(None);
    };
    let id = json::unsigned(id).ok_or_else(|| {
        log_debug!("QMP response 'id' field is not an unsigned integer.");
        Errno::EBADMSG
    })?;
    Ok(Some(id))
}

fn qmp_parse_response(mut v: Value) -> QmpResult {
    if let Some(desc) = qmp_extract_error_description(&v) {
        return Err(QmpError {
            errno: Errno::EIO,
            desc: Some(desc),
        });
    }
    Ok(v.get_mut("return").map(Value::take).unwrap_or_default())
}

impl<M: HasEventLoop + 'static> QmpClient<M> {
    /// Talks to QEMU on this socket, and first of all tells it to accept commands. QEMU does so as soon as the socket is
    /// open, there is no need to wait for its greeting.
    pub fn connect_fd(fd: OwnedFd) -> Result<Self> {
        fd_nonblock(fd.as_fd(), true)?;
        let mut stream = JsonStream::new(USEC_INFINITY).with_delimiter(b"\r\n");
        stream.attach_fd(fd)?;

        let c = Self(Rc::new(ClientData {
            stream: RefCell::new(stream),
            sources: Cell::new(None),
            next_id: Cell::new(1),
            slots: RefCell::default(),
            event_callback: RefCell::default(),
            disconnect_callback: RefCell::default(),
            next_fdset_id: Cell::new(0),
            disconnected: Cell::new(false),
            current: RefCell::default(),
        }));
        c.enqueue(
            "qmp_capabilities",
            QmpClientArgs::default(),
            Some(Box::new(|m, c: &Self, reply| {
                c.capabilities_reply(m, reply);
                Ok(())
            })),
        )?;
        Ok(c)
    }

    /// Without this there is no use for the connection, so the next command had better fail than wait forever.
    fn capabilities_reply(&self, m: &mut M, reply: QmpResult) {
        if self.is_disconnected() {
            return;
        }
        if let Err(e) = reply {
            let desc = e.desc.as_deref().unwrap_or("n/a");
            client_log!(self, "qmp_capabilities failed: {desc}");
            self.handle_disconnect(m);
        }
    }

    pub fn attach_event(&self, m: &mut M, priority: i64) -> Result {
        let fd = self.0.stream.borrow().single_fd().ok_or(Errno::ENOTCONN)?;
        let event = m.event_loop();

        let c = self.clone();
        let io = event.add_io(
            fd,
            0,
            Rc::new(move |m, _, fired| {
                if let Fired::Io { revents, .. } = fired {
                    let revents = nix::poll::PollFlags::from_bits_truncate(revents as i16);
                    c.0.stream.borrow_mut().handle_revents(revents);
                }
                if let Err(e) = c.process(m) {
                    client_log_errno!(c, e, "Dispatch callback failed, ignoring");
                }
                Ok(())
            }),
        )?;
        let c = self.clone();
        let defer = match event.add_defer(Rc::new(move |m, _, _| {
            let _ = c.process(m);
            Ok(())
        })) {
            Ok(defer) => defer,
            Err(e) => {
                event.remove(io);
                return Err(e);
            }
        };
        self.0.sources.set(Some((io, defer)));

        let c = self.clone();
        let r = (|| {
            event.set_prepare(
                io,
                Some(Rc::new(move |m: &mut M, source, _| {
                    let events = c.0.stream.borrow().events(c.phase());
                    m.event_loop()
                        .set_io_events(source, u32::from(events.bits().cast_unsigned()))
                })),
            )?;
            event.set_priority(io, priority)?;
            event.set_priority(defer, priority)?;
            event.set_enabled(defer, Enabled::Off)?;
            event.set_description(io, "json-stream-input");
            event.set_description(defer, "qmp-client-defer");
            Ok(())
        })();
        if r.is_err() {
            self.detach_event(m);
        }
        r
    }

    fn detach_event(&self, m: &mut M) {
        if let Some((io, defer)) = self.0.sources.take() {
            m.event_loop().remove(io);
            m.event_loop().remove(defer);
        }
    }

    fn phase(&self) -> Phase {
        // What was read but not dispatched does not wait for the socket.
        if self.0.current.borrow().is_some() || self.is_disconnected() {
            Phase::Other
        } else if self.is_idle() {
            Phase::Reading
        } else {
            Phase::AwaitingReply
        }
    }

    fn enqueue(
        &self,
        command: &str,
        args: QmpClientArgs,
        callback: Option<QmpCommandCallback<M>>,
    ) -> Result<u64> {
        if self.is_disconnected() {
            return Err(Errno::ENOTCONN);
        }
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);

        let mut cmd = Builder::new().string("execute", command);
        if let Some(arguments) = args.arguments {
            cmd = cmd.pair("arguments", arguments);
        }
        self.0
            .stream
            .borrow_mut()
            .enqueue(cmd.unsigned("id", id).build(), false, args.fds)?;
        self.0.slots.borrow_mut().insert(id, callback);
        Ok(id)
    }

    fn send(
        &self,
        m: &mut M,
        command: &str,
        args: QmpClientArgs,
        callback: Option<QmpCommandCallback<M>>,
    ) -> Result<u64> {
        let id = self.enqueue(command, args, callback)?;
        // So that it is written in the next iteration.
        if let Some((_, defer)) = self.0.sources.get() {
            let _ = m.event_loop().set_enabled(defer, Enabled::On);
        }
        Ok(id)
    }

    /// Sends a command. `callback` gets the reply, or an error if the connection ends before that.
    pub fn invoke(
        &self,
        m: &mut M,
        command: &str,
        args: QmpClientArgs,
        callback: impl FnOnce(&mut M, &Self, QmpResult) -> Result + 'static,
    ) -> Result {
        self.send(m, command, args, Some(Box::new(callback)))
            .map(drop)
    }

    /// The same for a caller who may lose interest in the reply.
    pub fn invoke_with_slot(
        &self,
        m: &mut M,
        command: &str,
        args: QmpClientArgs,
        callback: impl FnOnce(&mut M, &Self, QmpResult) -> Result + 'static,
    ) -> Result<QmpSlot<M>> {
        let id = self.send(m, command, args, Some(Box::new(callback)))?;
        Ok(QmpSlot {
            client: self.clone(),
            id,
        })
    }

    /// Sends a command and blocks until the reply is there. Events and replies to other commands are dispatched meanwhile.
    pub fn call(&self, m: &mut M, command: &str, args: QmpClientArgs) -> QmpResult {
        let slot = QmpSlot {
            client: self.clone(),
            id: self.send(m, command, args, None)?,
        };
        loop {
            if self.is_disconnected() {
                return Err(Errno::ECONNRESET.into());
            }
            if slot.client().is_none() {
                break;
            }
            if !self.process(m)? {
                self.wait(USEC_INFINITY)?;
            }
        }
        let current = self.0.current.take().ok_or(Errno::ENODATA)?;
        qmp_parse_response(current)
    }

    fn dispatch_event(&self, m: &mut M, v: &Value) {
        #[derive(Default)]
        struct Event {
            event: Option<String>,
            /// Null if there is none.
            data: Value,
        }
        static TABLE: &[DispatchField<Event>] = sd_varlink::dispatch_table! { Event;
            "event", VariantType::String, json::dispatch_string, event, json::MANDATORY;
            "data", VariantType::Object, json::dispatch_variant, data, 0;
        };

        let Some(callback) = self.0.event_callback.borrow().clone() else {
            return;
        };
        let mut p = Event::default();
        let flags = DispatchFlags::ALLOW_EXTENSIONS | DispatchFlags::LOG | DispatchFlags::DEBUG;
        if json::dispatch(v, TABLE, flags, &mut p).is_err() {
            return;
        }
        let event = p.event.unwrap_or_default();
        let data = Some(&p.data).filter(|d| !d.is_null());
        if let Err(e) = callback(m, self, &event, data) {
            client_log_errno!(self, e, "Event callback returned error, ignoring");
        }
    }

    /// Passes the current message on to whom it concerns. Returns whether there was one.
    fn dispatch(&self, m: &mut M) -> Result<bool> {
        let Some(v) = self.0.current.take() else {
            return Ok(false);
        };
        if v.get("event").is_some() {
            self.dispatch_event(m, &v);
            return Ok(true);
        }
        // The greeting
        if v.get("QMP").is_some() {
            return Ok(true);
        }

        let id = qmp_extract_response_id(&v)
            .map_err(|e| client_log_errno!(self, e, "Discarding QMP response with malformed id"))?;
        let Some(id) = id else {
            client_log!(self, "Discarding unrecognized QMP message");
            return Ok(true);
        };
        let slot = self.0.slots.borrow_mut().remove(&id);
        match slot {
            None => client_log!(self, "Discarding QMP response with unknown id {id}"),
            // call() takes it from here.
            Some(None) => *self.0.current.borrow_mut() = Some(v),
            Some(Some(callback)) => {
                if let Err(e) = callback(m, self, qmp_parse_response(v)) {
                    client_log_errno!(self, e, "Command callback returned error, ignoring");
                }
            }
        }
        Ok(true)
    }

    fn fail_pending(&self, m: &mut M, error: Errno) {
        loop {
            let slot = self.0.slots.borrow_mut().pop_first();
            let Some((_, callback)) = slot else {
                return;
            };
            if let Some(callback) = callback
                && let Err(e) = callback(m, self, Err(error.into()))
            {
                client_log_errno!(self, e, "Command callback returned error, ignoring");
            }
        }
    }

    /// Whoever listens to events has to learn that the VM is gone.
    fn emit_synthetic_shutdown(&self, m: &mut M) {
        let Some(callback) = self.0.event_callback.borrow().clone() else {
            return;
        };
        let data = Builder::new()
            .boolean("guest", false)
            .string("reason", "disconnected")
            .build();
        if let Err(e) = callback(m, self, "SHUTDOWN", Some(&data)) {
            client_log_errno!(self, e, "Event callback returned error, ignoring");
        }
    }

    fn handle_disconnect(&self, m: &mut M) {
        if self.0.disconnected.replace(true) {
            return;
        }
        if let Some((_, defer)) = self.0.sources.get() {
            let _ = m.event_loop().set_enabled(defer, Enabled::Off);
        }
        self.fail_pending(m, Errno::ECONNRESET);
        self.emit_synthetic_shutdown(m);
        let callback = self.0.disconnect_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self);
        }
    }

    fn process_step(&self, m: &mut M) -> Result<bool> {
        let step = |what: &str, r: Result<bool>| {
            r.inspect_err(|e| {
                client_log_errno!(self, *e, "Failed to {what}");
            })
        };

        let r = self.0.stream.borrow_mut().write();
        if step("write to QMP socket", r)? {
            return Ok(true);
        }
        let r = self.dispatch(m);
        if step("dispatch QMP message", r)? {
            return Ok(true);
        }
        let r = self.0.stream.borrow_mut().parse().map(|parsed| {
            let found = parsed.is_some();
            if let Some(parsed) = parsed {
                *self.0.current.borrow_mut() = Some(parsed.value);
            }
            found
        });
        if step("parse QMP message", r)? {
            return Ok(true);
        }
        let r = self.0.stream.borrow_mut().read();
        if step("read from QMP socket", r)? {
            return Ok(true);
        }
        if self.0.stream.borrow().should_disconnect(self.phase()) {
            self.handle_disconnect(m);
            return Ok(true);
        }
        Ok(false)
    }

    /// Does one step of what there is to do: writes, dispatches, parses or reads. Returns whether there was anything.
    /// `ENOTCONN` after the end of the connection.
    pub fn process(&self, m: &mut M) -> Result<bool> {
        if self.is_disconnected() {
            return Err(Errno::ENOTCONN);
        }
        let mut r = self.process_step(m);

        // Upstream's client turns it on after the end of the connection as well, and is then called in vain in every
        // iteration.
        if let Ok(progress) = r
            && !self.is_disconnected()
            && let Some((_, defer)) = self.0.sources.get()
        {
            let enabled = if progress { Enabled::On } else { Enabled::Off };
            if let Err(e) = m.event_loop().set_enabled(defer, enabled) {
                r = Err(client_log_errno!(
                    self,
                    e,
                    "Failed to enable deferred event source"
                ));
            }
        }

        // ENOBUFS is the limit of our buffers, the connection as such is fine.
        if r.is_err_and(|e| e != Errno::ENOBUFS) {
            self.handle_disconnect(m);
        }
        r
    }

    /// Blocks until [`process`](Self::process) has something to do, or the timeout elapses.
    pub fn wait(&self, timeout: Usec) -> Result<bool> {
        if self.is_disconnected() {
            return Err(Errno::ENOTCONN);
        }
        let phase = self.phase();
        self.0.stream.borrow_mut().wait(phase, timeout)
    }

    /// Closes the connection. Whoever waits for a reply gets `ECONNRESET`.
    pub fn close(&self, m: &mut M) {
        self.handle_disconnect(m);
        self.detach_event(m);
        self.0.current.take();
        self.0.stream.borrow_mut().clear();
    }

    /// The event source for the exit of the event loop, which ours does not have: call this after it has returned.
    pub fn quit(&self, m: &mut M) {
        if !self.is_disconnected() {
            let _ = self.0.stream.borrow_mut().flush();
        }
        self.close(m);
    }

    pub fn bind_event(&self, callback: QmpEventCallback<M>) {
        *self.0.event_callback.borrow_mut() = Some(callback);
    }

    pub fn bind_disconnect(&self, callback: QmpDisconnectCallback<M>) {
        *self.0.disconnect_callback.borrow_mut() = Some(callback);
    }
}

impl<M> QmpClient<M> {
    /// Whether no command waits for a reply.
    pub fn is_idle(&self) -> bool {
        self.0.slots.borrow().is_empty()
    }

    /// Whether the connection has ended, for good.
    pub fn is_disconnected(&self) -> bool {
        self.0.disconnected.get()
    }

    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn set_description(&self, description: &str) {
        self.0
            .stream
            .borrow_mut()
            .set_description(description.to_owned());
    }

    /// Numbers for sets of descriptors, each only once.
    pub fn next_fdset_id(&self) -> u64 {
        let id = self.0.next_fdset_id.get();
        self.0.next_fdset_id.set(id + 1);
        id
    }
}

/// Whether any object in what query-qmp-schema returns has a member of this name. The names of the types are opaque
/// numbers there, so the name of the member has to be unique.
pub fn qmp_schema_has_member(schema: &Value, member_name: &str) -> bool {
    let name_is = |m: &Value| m.get("name").and_then(Value::as_str) == Some(member_name);
    schema.as_array().into_iter().flatten().any(|entry| {
        entry.get("meta-type").and_then(Value::as_str) == Some("object")
            && entry
                .get("members")
                .and_then(Value::as_array)
                .is_some_and(|members| members.iter().any(name_is))
    })
}

#[cfg(test)]
#[path = "tests/qmp_client.rs"]
mod tests;
