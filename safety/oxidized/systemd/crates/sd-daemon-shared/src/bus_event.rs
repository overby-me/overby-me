//! What sd-bus does with the help of an event loop: watching connections (`sd_bus_attach_event()`), and handing on what
//! comes in to whoever waits for it: slots (`sd_bus_slot`), tracked names and objects.

use std::collections::HashMap;
use std::rc::{Rc, Weak};

use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_bus::bus_control::request_name_result;
use sd_bus::{
    Bus, BusState as ConnectionState, EncodeArgs, MatchRule, MatchScope, Message, MessageType,
    ObjectServer, Processed, WeakBus,
};
use sd_event::{Enabled, Handler, HasEventLoop, SourceId};

use crate::bus_polkit::{PolkitRegistry, async_polkit_forget_bus};
use crate::bus_track::{TrackData, bus_track_close_all, bus_track_dispatch};

/// The state of a program with connections to the bus.
pub trait HasBus: HasEventLoop + 'static {
    /// What tells the objects on the bus apart, `()` if there is only one.
    type Object: Clone + 'static;
    /// What is kept about each Varlink client.
    type LinkData: Default + 'static;
    fn bus_event_state(&mut self) -> &mut BusEventState<Self>;
}

/// Gets the reply to a call, which can be an error.
pub type BusReplyHandler<M> = Rc<dyn Fn(&mut M, &Message)>;

/// Gets a message that matches. Returning true means that nobody else has to see it.
pub type BusMatchHandler<M> = Rc<dyn Fn(&mut M, &Message) -> bool>;

pub struct BusEventState<M: HasBus> {
    pub(crate) connections: Vec<Connection<M>>,
    /// The same for all connections.
    pub objects: Rc<ObjectServer<M, M::Object>>,
    pub polkit_registry: PolkitRegistry<M>,
    /// `sd_bus_get_current_message()`: the call whose method or property handler is running, for the handlers of
    /// properties, which are not passed it.
    pub current_message: Option<Message>,
}

impl<M: HasBus> Default for BusEventState<M> {
    fn default() -> Self {
        Self {
            connections: Vec::new(),
            objects: Rc::new(ObjectServer::new()),
            polkit_registry: PolkitRegistry::default(),
            current_message: None,
        }
    }
}

enum SlotKind<M> {
    Reply {
        cookie: u64,
        handler: BusReplyHandler<M>,
    },
    Match {
        rule: MatchRule,
        installed: Option<String>,
        handler: BusMatchHandler<M>,
    },
}

struct SlotData<M> {
    bus: WeakBus,
    kind: SlotKind<M>,
}

impl<M> Drop for SlotData<M> {
    fn drop(&mut self) {
        let Some(bus) = self.bus.upgrade() else {
            return;
        };
        match &self.kind {
            SlotKind::Reply { cookie, .. } => bus.cancel_reply(*cookie),
            SlotKind::Match {
                installed: Some(rule),
                ..
            } => {
                let _ = bus.remove_match(rule);
            }
            SlotKind::Match { .. } => (),
        }
    }
}

/// A match, or a call without a reply yet: `sd_bus_slot`. Ends when the last clone is dropped.
pub struct BusSlot<M>(Rc<SlotData<M>>);

impl<M> Clone for BusSlot<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<M> BusSlot<M> {
    pub fn bus(&self) -> Option<Bus> {
        self.0.bus.upgrade()
    }
}

impl<M> std::fmt::Debug for BusSlot<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0.kind {
            SlotKind::Reply { cookie, .. } => write!(f, "BusSlot(call {cookie})"),
            SlotKind::Match { rule, .. } => write!(f, "BusSlot(match {rule})"),
        }
    }
}

/// How a connection refers to its slots.
enum SlotRef<M> {
    /// Kept by whoever asked for it.
    Weak(Weak<SlotData<M>>),
    /// "Floating" in terms of upstream: nobody else keeps it, so it lives as long as the connection.
    Floating(Rc<SlotData<M>>),
}

impl<M> Clone for SlotRef<M> {
    fn clone(&self) -> Self {
        match self {
            Self::Weak(s) => Self::Weak(s.clone()),
            Self::Floating(s) => Self::Floating(s.clone()),
        }
    }
}

impl<M> SlotRef<M> {
    fn new(slot: &Rc<SlotData<M>>, floating: bool) -> Self {
        if floating {
            Self::Floating(slot.clone())
        } else {
            Self::Weak(Rc::downgrade(slot))
        }
    }

    fn upgrade(&self) -> Option<Rc<SlotData<M>>> {
        match self {
            Self::Weak(s) => s.upgrade(),
            Self::Floating(s) => Some(s.clone()),
        }
    }
}

/// A connection the event loop takes care of.
pub(crate) struct Connection<M> {
    pub bus: Bus,
    priority: i64,
    input_event_source: Option<SourceId>,
    output_event_source: Option<SourceId>,
    time_event_source: Option<SourceId>,
    replies: HashMap<u64, SlotRef<M>>,
    matches: Vec<SlotRef<M>>,
    pub tracks: Vec<Weak<TrackData<M>>>,
    /// Tracks without any name left, their owners have to be told.
    pub track_queue: Vec<Weak<TrackData<M>>>,
}

pub(crate) fn connection<'a, M: HasBus>(m: &'a mut M, bus: &Bus) -> Option<&'a mut Connection<M>> {
    m.bus_event_state()
        .connections
        .iter_mut()
        .find(|c| c.bus == *bus)
}

// Event loop

fn enter_closing(bus: &Bus, e: Errno, what: &str) {
    log_debug_errno!(e, "{what} failed, closing down");
    bus.enter_closing(e);
}

/// A handler for an event source of `bus`.
fn bus_handler<M: HasBus>(bus: &Bus, f: fn(&mut M, &Bus)) -> Handler<M> {
    let weak = bus.downgrade();
    Rc::new(move |m, _, _| {
        if let Some(bus) = weak.upgrade() {
            f(m, &bus);
        }
        Ok(())
    })
}

/// `sd_bus_attach_event()`: closes the connection if that fails.
pub fn bus_attach_event<M: HasBus>(m: &mut M, bus: &Bus, priority: i64) -> Result {
    if connection(m, bus).is_some() {
        return Err(Errno::EBUSY);
    }
    m.bus_event_state().connections.push(Connection {
        bus: bus.clone(),
        priority,
        input_event_source: None,
        output_event_source: None,
        time_event_source: None,
        replies: HashMap::new(),
        matches: Vec::new(),
        tracks: Vec::new(),
        track_queue: Vec::new(),
    });

    let r = (|| {
        let time =
            m.event_loop()
                .add_time(libc::CLOCK_MONOTONIC, 0, 0, bus_handler(bus, io_callback))?;
        if let Some(c) = connection(m, bus) {
            c.time_event_source = Some(time);
        }
        m.event_loop().set_priority(time, priority)?;
        m.event_loop().set_description(time, "bus-time");
        attach_io_events(m, bus)
    })();
    if r.is_err() {
        bus_close_unref(m, bus);
    }
    r
}

/// `sd_bus_close_unref()`: the event loop forgets about the connection, and so do its slots.
pub fn bus_close_unref<M: HasBus>(m: &mut M, bus: &Bus) {
    async_polkit_forget_bus(m, bus);
    let connections = &mut m.bus_event_state().connections;
    let c = connections
        .iter()
        .position(|c| c.bus == *bus)
        .map(|i| connections.remove(i));
    if let Some(c) = &c {
        for source in [
            c.input_event_source,
            c.output_event_source,
            c.time_event_source,
        ]
        .into_iter()
        .flatten()
        {
            m.event_loop().remove(source);
        }
    }
    // Before the slots are dropped, which would tell the bus about each.
    bus.close();
}

/// `bus_attach_io_events()`: the descriptors change while a connection is being set up.
fn attach_io_events<M: HasBus>(m: &mut M, bus: &Bus) -> Result {
    let (input, output) = match bus.fds() {
        Ok(fds) => fds,
        Err(Errno::ENOTCONN) => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(c) = connection(m, bus) else {
        return Ok(());
    };
    let (mut i, mut o, priority) = (c.input_event_source, c.output_event_source, c.priority);

    let event = m.event_loop();
    if i.and_then(|i| event.io_fd(i)) != Some(input) {
        event.drop_source(&mut i);
        let source = event.add_io(input, 0, bus_handler(bus, io_callback))?;
        event.set_prepare(source, Some(bus_handler(bus, prepare_callback)))?;
        event.set_description(source, "bus-input");
        i = Some(source);
    }
    let output = Some(output).filter(|o| *o != input);
    if o.and_then(|o| event.io_fd(o)) != output {
        event.drop_source(&mut o);
        if let Some(output) = output {
            let source = event.add_io(output, 0, bus_handler(bus, io_callback))?;
            event.set_description(source, "bus-output");
            o = Some(source);
        }
    }
    if let Some(c) = connection(m, bus) {
        (c.input_event_source, c.output_event_source) = (i, o);
    }

    [i, o]
        .into_iter()
        .flatten()
        .try_for_each(|source| m.event_loop().set_priority(source, priority))
}

/// Before the loop waits: tells it what the connection waits for.
fn prepare_callback<M: HasBus>(m: &mut M, bus: &Bus) {
    let r = (|| -> Result {
        let events = bus.events()?;
        let until = bus.timeout()?;
        let Some(c) = connection(m, bus) else {
            return Ok(());
        };
        let queued = !c.track_queue.is_empty();
        let (input, output, time) = (
            c.input_event_source,
            c.output_event_source,
            c.time_event_source,
        );

        let event = m.event_loop();
        let (pollin, pollout) = (
            (events & libc::POLLIN) as u32,
            (events & libc::POLLOUT) as u32,
        );
        match (input, output) {
            (Some(i), Some(o)) => {
                event.set_io_events(i, pollin)?;
                event.set_io_events(o, pollout)?;
            }
            (Some(i), None) => event.set_io_events(i, pollin | pollout)?,
            _ => (),
        }

        if let Some(time) = time {
            let until = if queued { 0 } else { until };
            if until == USEC_INFINITY {
                event.set_enabled(time, Enabled::Off)?;
            } else {
                event.set_time(time, until)?;
                event.set_enabled(time, Enabled::OneShot)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = r {
        enter_closing(bus, e, "Preparing of bus events");
    }
}

fn io_callback<M: HasBus>(m: &mut M, bus: &Bus) {
    if let Err(e) = bus_process(m, bus).and_then(|()| attach_io_events(m, bus)) {
        enter_closing(bus, e, "Processing of bus");
    }
}

// Dispatching

/// `sd_bus_process()`: does one thing.
fn bus_process<M: HasBus>(m: &mut M, bus: &Bus) -> Result {
    if matches!(
        bus.state(),
        ConnectionState::Running | ConnectionState::Hello
    ) && let Some(track) = connection(m, bus).and_then(|c| c.track_queue.pop())
    {
        bus_track_dispatch(m, &track);
        return Ok(());
    }
    match bus.process()? {
        Processed::Message(message) => process_message(m, bus, &message),
        Processed::Idle | Processed::Progress => Ok(()),
    }
}

fn process_message<M: HasBus>(m: &mut M, bus: &Bus, message: &Message) -> Result {
    if matches!(
        message.type_(),
        MessageType::MethodReturn | MessageType::MethodError
    ) {
        let slot = connection(m, bus).and_then(|c| c.replies.remove(&message.reply_cookie()));
        if let Some(slot) = slot.and_then(|s| s.upgrade())
            && let SlotKind::Reply { handler, .. } = &slot.kind
        {
            handler.clone()(m, message);
        }
        return Ok(());
    }

    let closed = bus.state() == ConnectionState::Closed;
    if closed {
        // Nothing but the news about that comes from a closed connection.
        bus_track_close_all(m, bus);
    }

    let matches = connection(m, bus).map_or_else(Vec::new, |c| {
        c.matches.retain(|s| s.upgrade().is_some());
        c.matches.clone()
    });
    for slot in matches {
        // It may have been released by the handler of the previous one.
        let Some(slot) = slot.upgrade() else { continue };
        if let SlotKind::Match { rule, handler, .. } = &slot.kind
            && rule.matches(message)
        {
            message.rewind(true)?;
            if handler(m, message) {
                return Ok(());
            }
        }
    }
    if closed {
        return Ok(());
    }

    message.rewind(true)?;
    let objects = m.bus_event_state().objects.clone();
    m.bus_event_state().current_message = Some(message.clone());
    let r = objects.dispatch(m, bus, message);
    m.bus_event_state().current_message = None;
    r.map(drop)
}

// Calls and matches

fn register_reply<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    cookie: u64,
    handler: BusReplyHandler<M>,
    floating: bool,
) -> Result<BusSlot<M>> {
    let slot = Rc::new(SlotData {
        bus: bus.downgrade(),
        kind: SlotKind::Reply { cookie, handler },
    });
    let c = connection(m, bus).ok_or(Errno::ENOTCONN)?;
    c.replies.insert(cookie, SlotRef::new(&slot, floating));
    Ok(BusSlot(slot))
}

/// `sd_bus_call_async()`: the call is forgotten when the slot is dropped. `usec` is the time to wait for a reply, 0 for
/// the default.
pub fn bus_call_async<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    message: Message,
    usec: Usec,
    handler: BusReplyHandler<M>,
) -> Result<BusSlot<M>> {
    let cookie = bus.send_with_reply(message, usec)?;
    register_reply(m, bus, cookie, handler, false)
}

/// The same without a slot: only the end of the connection keeps `handler` from being called, and not even that before
/// it got an error.
pub fn bus_call_async_floating<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    message: Message,
    usec: Usec,
    handler: BusReplyHandler<M>,
) -> Result {
    let cookie = bus.send_with_reply(message, usec)?;
    register_reply(m, bus, cookie, handler, true).map(drop)
}

/// `sd_bus_call_method_async()`
#[allow(clippy::too_many_arguments)]
pub fn bus_call_method_async<M: HasBus, T: EncodeArgs>(
    m: &mut M,
    bus: &Bus,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    args: &T,
    handler: BusReplyHandler<M>,
) -> Result<BusSlot<M>> {
    let mut message = bus.new_method_call(Some(destination), path, Some(interface), member)?;
    message.append_args(args)?;
    bus_call_async(m, bus, message, 0, handler)
}

pub(crate) fn add_match<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    rule: &str,
    handler: BusMatchHandler<M>,
    install_handler: Option<BusReplyHandler<M>>,
    usec: Usec,
    floating: bool,
) -> Result<BusSlot<M>> {
    let parsed = MatchRule::parse(rule)?;
    let installed =
        (bus.is_bus_client() && parsed.scope() != MatchScope::Local).then(|| rule.to_owned());
    if connection(m, bus).is_none() {
        return Err(Errno::ENOTCONN);
    }
    let cookie = if installed.is_some() {
        bus.add_match_async_full(rule, usec)?
    } else {
        None
    };

    let slot = Rc::new(SlotData {
        bus: bus.downgrade(),
        kind: SlotKind::Match {
            rule: parsed,
            installed,
            handler,
        },
    });
    if let Some(c) = connection(m, bus) {
        c.matches.push(SlotRef::new(&slot, floating));
    }

    if let Some(cookie) = cookie {
        let (weak, rule) = (Rc::downgrade(&slot), rule.to_owned());
        let handler: BusReplyHandler<M> = Rc::new(move |m, reply| {
            let Some(slot) = weak.upgrade() else { return };
            let Some(bus) = slot.bus.upgrade() else {
                return;
            };
            match reply.error() {
                Some(e) => log_debug!("Unable to add match {rule}, failing connection: {e}"),
                None => log_debug!("Match {rule} successfully installed."),
            }
            match (&install_handler, reply.error()) {
                (Some(handler), _) => handler(m, reply),
                // A subscription that silently does not work would be worse than no connection.
                (None, Some(e)) => bus.enter_closing(e.errno()),
                (None, None) => (),
            }
            if floating
                && reply.error().is_some()
                && let Some(c) = connection(m, &bus)
            {
                c.matches
                    .retain(|s| !matches!(s, SlotRef::Floating(s) if Rc::ptr_eq(s, &slot)));
            }
        });
        register_reply(m, bus, cookie, handler, true)?;
    }
    Ok(BusSlot(slot))
}

/// `sd_bus_add_match_async()`: `install_handler` gets the answer of the bus. Without one the connection is given up if
/// the bus refuses.
pub fn bus_add_match_async<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    rule: &str,
    handler: BusMatchHandler<M>,
    install_handler: Option<BusReplyHandler<M>>,
) -> Result<BusSlot<M>> {
    add_match(m, bus, rule, handler, install_handler, 0, false)
}

/// The same for as long as the connection exists.
pub fn bus_add_match_async_floating<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    rule: &str,
    handler: BusMatchHandler<M>,
    install_handler: Option<BusReplyHandler<M>>,
) -> Result {
    add_match(m, bus, rule, handler, install_handler, 0, true).map(drop)
}

/// `sd_bus_match_signal_async()`, for as long as the connection exists.
pub fn bus_match_signal_async_floating<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    sender: Option<&str>,
    path: Option<&str>,
    interface: Option<&str>,
    member: Option<&str>,
    handler: BusMatchHandler<M>,
) -> Result {
    let mut rule = "type='signal'".to_string();
    for (key, value) in [
        ("sender", sender),
        ("path", path),
        ("interface", interface),
        ("member", member),
    ] {
        if let Some(value) = value {
            rule += &format!(",{key}='{value}'");
        }
    }
    bus_add_match_async_floating(m, bus, &rule, handler, None)
}

/// `sd_bus_request_name_async()`: gives up the connection if the name is not to be had.
pub fn bus_request_name_async<M: HasBus>(m: &mut M, bus: &Bus, name: &str, flags: u64) -> Result {
    let cookie = bus.request_name_async(name, flags)?;
    let weak = bus.downgrade();
    let handler: BusReplyHandler<M> = Rc::new(move |_, reply| match request_name_result(reply) {
        Ok(true) => log_debug!("Successfully acquired requested service name."),
        Ok(false) => log_debug!("In queue for requested service name."),
        Err(e) => {
            log_debug!("Unable to request name, failing connection: {e}");
            if let Some(bus) = weak.upgrade() {
                bus.enter_closing(e.errno());
            }
        }
    });
    register_reply(m, bus, cookie, handler, true).map(drop)
}

/// `sd_bus_emit_properties_changed()`. That nobody could be told is hardly ever a reason to fail, so it is only logged.
pub fn bus_emit_properties_changed<M: HasBus>(
    m: &mut M,
    bus: &Bus,
    path: &str,
    interface: &str,
    names: &[&str],
) {
    let objects = m.bus_event_state().objects.clone();
    if let Err(e) = objects.emit_properties_changed(m, bus, path, interface, Some(names)) {
        log_debug!("Failed to announce changed properties of {path}, ignoring: {e}");
    }
}
