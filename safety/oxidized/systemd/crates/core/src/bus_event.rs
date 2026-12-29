//! What sd-bus does with the help of an event loop, for the connections of the manager: watching
//! them (`sd_bus_attach_event()`), and handing on what comes in to whoever waits for it: slots
//! (`sd_bus_slot`), tracked names (`src/libsystemd/sd-bus/bus-track.c`) and objects.

use std::collections::HashMap;
use std::rc::{Rc, Weak};

use indexmap::IndexMap;
use sd_basic::config::HAVE_SELINUX;
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field};
use sd_bus::bus_control::default_request_name_handler;
use sd_bus::bus_internal::service_name_is_valid;
use sd_bus::{
    Bus, BusState as ConnectionState, MatchRule, MatchScope, Message, MessageType, Processed,
    WeakBus,
};
use sd_event::{Enabled, Handler, SourceId};

use crate::dbus::{BusState, mac_selinux_filter, signal_disconnected};
use crate::job::JobIdx;
use crate::manager::Manager;
use crate::unit::UnitIdx;

/// Gets the reply to a call, which can be an error.
pub type BusReplyHandler = Rc<dyn Fn(&mut Manager, &Message)>;

/// Gets a message that matches. Returning true means that nobody else has to see it.
pub type BusMatchHandler = Rc<dyn Fn(&mut Manager, &Message) -> bool>;

enum SlotKind {
    Reply {
        cookie: u64,
        handler: BusReplyHandler,
    },
    Match {
        rule: MatchRule,
        installed: Option<String>,
        handler: BusMatchHandler,
    },
}

struct SlotData {
    bus: WeakBus,
    kind: SlotKind,
}

impl Drop for SlotData {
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
#[derive(Clone)]
pub struct BusSlot(Rc<SlotData>);

impl BusSlot {
    pub fn bus(&self) -> Option<Bus> {
        self.0.bus.upgrade()
    }
}

impl std::fmt::Debug for BusSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0.kind {
            SlotKind::Reply { cookie, .. } => write!(f, "BusSlot(call {cookie})"),
            SlotKind::Match { rule, .. } => write!(f, "BusSlot(match {rule})"),
        }
    }
}

/// How a connection refers to its slots.
#[derive(Clone)]
enum SlotRef {
    /// Kept by whoever asked for it.
    Weak(Weak<SlotData>),
    /// "Floating" in terms of upstream: nobody else keeps it, so it lives as long as the connection.
    Floating(Rc<SlotData>),
}

impl SlotRef {
    fn upgrade(&self) -> Option<Rc<SlotData>> {
        match self {
            Self::Weak(s) => s.upgrade(),
            Self::Floating(s) => Some(s.clone()),
        }
    }
}

/// A connection the event loop takes care of.
pub(crate) struct Connection {
    bus: Bus,
    priority: i64,
    input_event_source: Option<SourceId>,
    output_event_source: Option<SourceId>,
    time_event_source: Option<SourceId>,
    replies: HashMap<u64, SlotRef>,
    matches: Vec<SlotRef>,
    /// Tracks without any name left, their owners have to be told.
    track_queue: Vec<BusTrackOwner>,
}

impl BusState {
    fn connection(&mut self, bus: &Bus) -> Option<&mut Connection> {
        self.connections.iter_mut().find(|c| c.bus == *bus)
    }
}

// Event loop

fn enter_closing(bus: &Bus, e: Errno, what: &str) {
    log_debug_errno!(e, "{what} failed, closing down");
    bus.enter_closing(e);
}

/// A handler for an event source of `bus`.
fn bus_handler(bus: &Bus, f: fn(&mut Manager, &Bus)) -> Handler<Manager> {
    let weak = bus.downgrade();
    Rc::new(move |m, _, _| {
        if let Some(bus) = weak.upgrade() {
            f(m, &bus);
        }
        Ok(())
    })
}

/// `sd_bus_attach_event()`: closes the connection if that fails.
pub fn bus_attach_event(m: &mut Manager, bus: &Bus, priority: i64) -> Result {
    if m.bus.connection(bus).is_some() {
        return Err(Errno::EBUSY);
    }
    m.bus.connections.push(Connection {
        bus: bus.clone(),
        priority,
        input_event_source: None,
        output_event_source: None,
        time_event_source: None,
        replies: HashMap::new(),
        matches: Vec::new(),
        track_queue: Vec::new(),
    });

    let r = (|| {
        let time = m
            .event
            .add_time(libc::CLOCK_MONOTONIC, 0, 0, bus_handler(bus, io_callback))?;
        if let Some(c) = m.bus.connection(bus) {
            c.time_event_source = Some(time);
        }
        m.event.set_priority(time, priority)?;
        m.event.set_description(time, "bus-time");
        attach_io_events(m, bus)
    })();
    if r.is_err() {
        bus_close_unref(m, bus);
    }
    r
}

/// `sd_bus_close_unref()`: the event loop forgets about the connection, and so do its slots.
pub fn bus_close_unref(m: &mut Manager, bus: &Bus) {
    let i = m.bus.connections.iter().position(|c| c.bus == *bus);
    let c = i.map(|i| m.bus.connections.remove(i));
    if let Some(c) = &c {
        for source in [
            c.input_event_source,
            c.output_event_source,
            c.time_event_source,
        ]
        .into_iter()
        .flatten()
        {
            m.event.remove(source);
        }
    }
    // Before the slots are dropped, which would tell the bus about each.
    bus.close();
}

/// `bus_attach_io_events()`: the descriptors change while a connection is being set up.
fn attach_io_events(m: &mut Manager, bus: &Bus) -> Result {
    let (input, output) = match bus.fds() {
        Ok(fds) => fds,
        Err(Errno::ENOTCONN) => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(c) = m.bus.connection(bus) else {
        return Ok(());
    };
    let (mut i, mut o, priority) = (c.input_event_source, c.output_event_source, c.priority);

    if i.and_then(|i| m.event.io_fd(i)) != Some(input) {
        m.event.drop_source(&mut i);
        let source = m.event.add_io(input, 0, bus_handler(bus, io_callback))?;
        m.event
            .set_prepare(source, Some(bus_handler(bus, prepare_callback)))?;
        m.event.set_description(source, "bus-input");
        i = Some(source);
    }
    let output = Some(output).filter(|o| *o != input);
    if o.and_then(|o| m.event.io_fd(o)) != output {
        m.event.drop_source(&mut o);
        if let Some(output) = output {
            let source = m.event.add_io(output, 0, bus_handler(bus, io_callback))?;
            m.event.set_description(source, "bus-output");
            o = Some(source);
        }
    }
    if let Some(c) = m.bus.connection(bus) {
        (c.input_event_source, c.output_event_source) = (i, o);
    }

    for source in [i, o].into_iter().flatten() {
        m.event.set_priority(source, priority)?;
    }
    Ok(())
}

/// Before the loop waits: tells it what the connection waits for.
fn prepare_callback(m: &mut Manager, bus: &Bus) {
    let r = (|| -> Result {
        let events = bus.events()?;
        let until = bus.timeout()?;
        let Some(c) = m.bus.connection(bus) else {
            return Ok(());
        };
        let queued = !c.track_queue.is_empty();
        let (input, output, time) = (
            c.input_event_source,
            c.output_event_source,
            c.time_event_source,
        );

        let (pollin, pollout) = (
            (events & libc::POLLIN) as u32,
            (events & libc::POLLOUT) as u32,
        );
        match (input, output) {
            (Some(i), Some(o)) => {
                m.event.set_io_events(i, pollin)?;
                m.event.set_io_events(o, pollout)?;
            }
            (Some(i), None) => m.event.set_io_events(i, pollin | pollout)?,
            _ => (),
        }

        if let Some(time) = time {
            let until = if queued { 0 } else { until };
            if until == USEC_INFINITY {
                m.event.set_enabled(time, Enabled::Off)?;
            } else {
                m.event.set_time(time, until)?;
                m.event.set_enabled(time, Enabled::OneShot)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = r {
        enter_closing(bus, e, "Preparing of bus events");
    }
}

fn io_callback(m: &mut Manager, bus: &Bus) {
    if let Err(e) = bus_process(m, bus).and_then(|()| attach_io_events(m, bus)) {
        enter_closing(bus, e, "Processing of bus");
    }
}

// Dispatching

/// `sd_bus_process()`: does one thing.
fn bus_process(m: &mut Manager, bus: &Bus) -> Result {
    if matches!(
        bus.state(),
        ConnectionState::Running | ConnectionState::Hello
    ) && let Some(owner) = m.bus.connection(bus).and_then(|c| c.track_queue.pop())
    {
        bus_track_dispatch(m, owner);
        return Ok(());
    }
    match bus.process()? {
        Processed::Message(message) => process_message(m, bus, &message),
        Processed::Idle | Processed::Progress => Ok(()),
    }
}

fn process_message(m: &mut Manager, bus: &Bus, message: &Message) -> Result {
    if matches!(
        message.type_(),
        MessageType::MethodReturn | MessageType::MethodError
    ) {
        let slot = m
            .bus
            .connection(bus)
            .and_then(|c| c.replies.remove(&message.reply_cookie()));
        if let Some(slot) = slot.and_then(|s| s.upgrade())
            && let SlotKind::Reply { handler, .. } = &slot.kind
        {
            handler.clone()(m, message);
        }
        return Ok(());
    }

    if bus.state() == ConnectionState::Closed {
        // Nothing but the news about that comes from a closed connection.
        bus_track_close_all(m, bus);
        signal_disconnected(m, bus);
        return Ok(());
    }

    if HAVE_SELINUX
        && message.type_() == MessageType::MethodCall
        && let Err(e) = mac_selinux_filter(m, message)
    {
        return message.reply_method_error(&e);
    }

    let matches = m.bus.connection(bus).map_or_else(Vec::new, |c| {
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

    message.rewind(true)?;
    let objects = m.bus.objects.clone();
    objects.dispatch(m, bus, message).map(drop)
}

// Calls and matches

fn register_reply(
    m: &mut Manager,
    bus: &Bus,
    cookie: u64,
    handler: BusReplyHandler,
    floating: bool,
) -> Result<BusSlot> {
    let slot = Rc::new(SlotData {
        bus: bus.downgrade(),
        kind: SlotKind::Reply { cookie, handler },
    });
    let c = m.bus.connection(bus).ok_or(Errno::ENOTCONN)?;
    c.replies.insert(
        cookie,
        if floating {
            SlotRef::Floating(slot.clone())
        } else {
            SlotRef::Weak(Rc::downgrade(&slot))
        },
    );
    Ok(BusSlot(slot))
}

/// `sd_bus_call_async()`: the call is forgotten when the slot is dropped. `usec` is the time to wait
/// for a reply, 0 for the default.
pub fn bus_call_async(
    m: &mut Manager,
    bus: &Bus,
    message: Message,
    usec: Usec,
    handler: BusReplyHandler,
) -> Result<BusSlot> {
    let cookie = bus.send_with_reply(message, usec)?;
    register_reply(m, bus, cookie, handler, false)
}

/// The same without a slot: only the end of the connection keeps `handler` from being called, and
/// not even that before it got an error.
pub fn bus_call_async_floating(
    m: &mut Manager,
    bus: &Bus,
    message: Message,
    usec: Usec,
    handler: BusReplyHandler,
) -> Result {
    let cookie = bus.send_with_reply(message, usec)?;
    register_reply(m, bus, cookie, handler, true).map(drop)
}

/// `bus_call_async()` on the API bus.
pub fn bus_call_method_async_full(
    m: &mut Manager,
    message: Message,
    handler: BusReplyHandler,
    timeout_usec: Usec,
) -> Result<BusSlot> {
    let bus = m.bus.api_bus.clone().ok_or(Errno::ENOTCONN)?;
    bus_call_async(m, &bus, message, timeout_usec, handler)
}

pub fn bus_call_method_async(
    m: &mut Manager,
    message: Message,
    handler: BusReplyHandler,
) -> Result<BusSlot> {
    bus_call_method_async_full(m, message, handler, 0)
}

fn add_match(
    m: &mut Manager,
    bus: &Bus,
    rule: &str,
    handler: BusMatchHandler,
    install_handler: Option<BusReplyHandler>,
    usec: Usec,
    floating: bool,
) -> Result<BusSlot> {
    let parsed = MatchRule::parse(rule)?;
    let installed =
        (bus.is_bus_client() && parsed.scope() != MatchScope::Local).then(|| rule.to_owned());
    if m.bus.connection(bus).is_none() {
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
    if let Some(c) = m.bus.connection(bus) {
        c.matches.push(if floating {
            SlotRef::Floating(slot.clone())
        } else {
            SlotRef::Weak(Rc::downgrade(&slot))
        });
    }

    if let Some(cookie) = cookie {
        let (weak, rule) = (Rc::downgrade(&slot), rule.to_owned());
        let handler: BusReplyHandler = Rc::new(move |m, reply| {
            let Some(slot) = weak.upgrade() else { return };
            let Some(bus) = slot.bus.upgrade() else {
                return;
            };
            match reply.error() {
                Some(e) => {
                    log_debug_errno_field!(
                        e,
                        "Unable to add match {rule}, failing connection: {e}"
                    );
                }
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
                && let Some(c) = m.bus.connection(&bus)
            {
                c.matches
                    .retain(|s| !matches!(s, SlotRef::Floating(s) if Rc::ptr_eq(s, &slot)));
            }
        });
        register_reply(m, bus, cookie, handler, true)?;
    }
    Ok(BusSlot(slot))
}

/// `sd_bus_add_match_async()`: `install_handler` gets the answer of the bus. Without one the
/// connection is given up if the bus refuses.
pub fn bus_add_match_async(
    m: &mut Manager,
    bus: &Bus,
    rule: &str,
    handler: BusMatchHandler,
    install_handler: Option<BusReplyHandler>,
) -> Result<BusSlot> {
    add_match(m, bus, rule, handler, install_handler, 0, false)
}

/// `bus_add_match_full()` on the API bus: `timeout_usec` is how long to wait for its answer.
pub fn bus_add_match_async_full(
    m: &mut Manager,
    rule: &str,
    handler: BusReplyHandler,
    install_handler: BusReplyHandler,
    timeout_usec: Usec,
) -> Result<BusSlot> {
    let bus = m.bus.api_bus.clone().ok_or(Errno::ENOTCONN)?;
    let handler: BusMatchHandler = Rc::new(move |m, message| {
        handler(m, message);
        false
    });
    add_match(
        m,
        &bus,
        rule,
        handler,
        Some(install_handler),
        timeout_usec,
        false,
    )
}

/// The same for as long as the connection exists.
pub fn bus_add_match_async_floating(
    m: &mut Manager,
    bus: &Bus,
    rule: &str,
    handler: BusMatchHandler,
    install_handler: Option<BusReplyHandler>,
) -> Result {
    add_match(m, bus, rule, handler, install_handler, 0, true).map(drop)
}

/// `sd_bus_request_name_async()`: gives up the connection if the name is not to be had.
pub fn bus_request_name_async(m: &mut Manager, bus: &Bus, name: &str, flags: u64) -> Result {
    let cookie = bus.request_name_async(name, flags)?;
    let weak = bus.downgrade();
    let handler: BusReplyHandler = Rc::new(move |_, reply| {
        if let Some(bus) = weak.upgrade() {
            default_request_name_handler(&bus, reply);
        }
    });
    register_reply(m, bus, cookie, handler, true).map(drop)
}

pub fn bus_slot_unref(_m: &mut Manager, slot: &mut Option<BusSlot>) {
    *slot = None;
}

// Tracking of clients

/// What a [`BusTrack`] belongs to. It is found, and its handler is chosen, by this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BusTrackOwner {
    /// `BusState::subscribed`
    Subscribed,
    /// `Unit::bus_track`
    Unit(UnitIdx),
    /// `Job::bus_track`
    Job(JobIdx),
    /// `Scope::controller_track`
    ScopeController(UnitIdx),
}

struct TrackItem {
    n_ref: u32,
    /// Tells that the name lost its owner.
    _slot: BusSlot,
    /// Whether the name exists, if that was not known yet when it was added.
    _query: Option<BusSlot>,
}

/// Clients that are interested in something: `sd_bus_track`. When a client leaves the bus it is
/// removed, and when the last one is removed the owner of the track hears of it.
pub struct BusTrack {
    bus: Bus,
    owner: BusTrackOwner,
    /// To tell this one from an earlier one of the same owner.
    id: u64,
    names: IndexMap<String, TrackItem>,
    /// Whether to count how often a name was added.
    recursive: bool,
}

impl BusTrack {
    /// How many names there are, no matter how often each was added.
    pub fn count(&self) -> usize {
        self.names.len()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.contains_key(name)
    }

    /// How often `name` was added.
    pub fn count_name(&self, name: &str) -> u32 {
        self.names.get(name).map_or(0, |i| i.n_ref)
    }

    /// EINVAL if the message came in on another connection.
    pub fn count_sender(&self, message: &Message) -> Result<u32> {
        if message.bus().as_ref() != Some(&self.bus) {
            return Err(Errno::EINVAL);
        }
        Ok(self.count_name(message.sender().ok_or(Errno::EINVAL)?))
    }

    pub fn bus(&self) -> &Bus {
        &self.bus
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.keys().map(String::as_str)
    }

    /// `bus_track_to_strv()`: each name as often as it was added.
    pub fn to_strv(&self) -> Vec<String> {
        self.names
            .iter()
            .flat_map(|(name, i)| std::iter::repeat_n(name.clone(), i.n_ref as usize))
            .collect()
    }
}

/// The place of the owner, `None` if the owner is gone.
fn bus_track_field(m: &mut Manager, owner: BusTrackOwner) -> Option<&mut Option<BusTrack>> {
    match owner {
        BusTrackOwner::Subscribed => Some(&mut m.bus.subscribed),
        BusTrackOwner::Unit(u) => m.unit_exists(u).then(|| &mut m[u].bus_track),
        BusTrackOwner::Job(j) => m.job_exists(j).then(|| &mut m[j].bus_track),
        BusTrackOwner::ScopeController(u) => m
            .unit_exists(u)
            .then(|| &mut m[u].scope_mut().controller_track),
    }
}

pub(crate) fn bus_track_count(m: &mut Manager, owner: BusTrackOwner) -> usize {
    bus_track_mut(m, owner).map_or(0, |t| t.count())
}

fn bus_track_mut(m: &mut Manager, owner: BusTrackOwner) -> Option<&mut BusTrack> {
    bus_track_field(m, owner)?.as_mut()
}

/// `sd_bus_track_new()`: puts it where `owner` says.
pub fn bus_track_new(m: &mut Manager, bus: &Bus, owner: BusTrackOwner, recursive: bool) -> Result {
    if !bus.is_bus_client() {
        return Err(Errno::EINVAL);
    }
    m.bus.next_track_id += 1;
    let track = BusTrack {
        bus: bus.clone(),
        owner,
        id: m.bus.next_track_id,
        names: IndexMap::new(),
        recursive,
    };
    *bus_track_field(m, owner).ok_or(Errno::ESTALE)? = Some(track);
    bus_track_add_to_queue(m, owner);
    Ok(())
}

/// Has the owner told that there is no name, unless there is one.
fn bus_track_add_to_queue(m: &mut Manager, owner: BusTrackOwner) {
    // Nobody waits for the last subscriber to leave.
    if owner == BusTrackOwner::Subscribed {
        return;
    }
    let bus = match bus_track_mut(m, owner) {
        Some(t) if t.names.is_empty() => t.bus.clone(),
        _ => return,
    };
    if let Some(c) = m.bus.connection(&bus)
        && !c.track_queue.contains(&owner)
    {
        c.track_queue.push(owner);
    }
}

fn bus_track_remove_from_queue(m: &mut Manager, owner: BusTrackOwner) {
    let Some(bus) = bus_track_mut(m, owner).map(|t| t.bus.clone()) else {
        return;
    };
    if let Some(c) = m.bus.connection(&bus) {
        c.track_queue.retain(|o| *o != owner);
    }
}

fn bus_track_dispatch(m: &mut Manager, owner: BusTrackOwner) {
    // The owner may have been freed, or have added a name since.
    if !bus_track_mut(m, owner).is_some_and(|t| t.names.is_empty()) {
        return;
    }
    match owner {
        BusTrackOwner::Subscribed => (),
        BusTrackOwner::Unit(u) => crate::dbus_unit::bus_unit_track_handler(m, u),
        BusTrackOwner::Job(j) => crate::dbus_job::bus_job_track_handler(m, j),
        BusTrackOwner::ScopeController(u) => crate::dbus_scope::on_controller_gone(m, u),
    }
}

fn bus_track_remove_name_fully(m: &mut Manager, owner: BusTrackOwner, id: u64, name: &str) -> bool {
    let Some(t) = bus_track_mut(m, owner).filter(|t| t.id == id) else {
        return false;
    };
    if t.names.shift_remove(name).is_none() {
        return false;
    }
    bus_track_add_to_queue(m, owner);
    true
}

/// `sd_bus_track_add_name()`: returns whether the name is new. Asks the bus whether it exists, and
/// waits for the answer. Unlike upstream not while the connection is still being set up, though: the
/// names are those from before a reexecution then, and the bus daemon may take minutes to answer.
pub fn bus_track_add_name(m: &mut Manager, owner: BusTrackOwner, name: &str) -> Result<bool> {
    if !service_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    let t = bus_track_mut(m, owner).ok_or(Errno::EINVAL)?;
    if let Some(i) = t.names.get_mut(name) {
        if t.recursive {
            i.n_ref = i.n_ref.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        }
        return Ok(false);
    }
    let (bus, id) = (t.bus.clone(), t.id);

    // First subscribe, then look whether the name exists, so that its end cannot be missed.
    bus_track_remove_from_queue(m, owner);
    let rule = format!(
        "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',\
         interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"
    );
    let install_name = name.to_owned();
    let r = bus_add_match_async(
        m,
        &bus,
        &rule,
        Rc::new(move |m, message| {
            if let Ok((name, _, _)) = message.read_args::<(&str, &str, &str)>() {
                bus_track_remove_name_fully(m, owner, id, name);
            }
            false
        }),
        Some(Rc::new(move |m, reply| {
            if let Some(e) = reply.error() {
                log_debug_errno_field!(
                    e,
                    "Failed to install match for tracking name '{install_name}': {e}"
                );
                bus_track_remove_name_fully(m, owner, id, &install_name);
            }
        })),
    );
    let r = r.and_then(|slot| {
        if !bus.is_ready() {
            return Ok((slot, Some(bus_track_query_name(m, &bus, owner, id, name)?)));
        }
        bus.get_name_creds(name, 0).map_err(|e| e.errno())?;
        Ok((slot, None))
    });
    let (slot, query) = match r {
        Ok(slots) => slots,
        Err(e) => {
            bus_track_add_to_queue(m, owner);
            return Err(e);
        }
    };
    if let Some(t) = bus_track_mut(m, owner) {
        t.names.insert(
            name.into(),
            TrackItem {
                n_ref: 1,
                _slot: slot,
                _query: query,
            },
        );
    }
    Ok(true)
}

/// Removes the name again if the bus says that it does not exist.
fn bus_track_query_name(
    m: &mut Manager,
    bus: &Bus,
    owner: BusTrackOwner,
    id: u64,
    name: &str,
) -> Result<BusSlot> {
    let mut call = Message::new_method_call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
    )?;
    call.append(name)?;
    let name = name.to_owned();
    let handler: BusReplyHandler = Rc::new(move |m, reply| {
        if let Some(e) = reply.error() {
            log_debug!("Tracked name '{name}' is gone: {e}");
            bus_track_remove_name_fully(m, owner, id, &name);
        }
    });
    bus_call_async(m, bus, call, 0, handler)
}

/// `bus_track_add_name_many()`: goes on after a failure, and returns the first one.
pub fn bus_track_add_name_many(m: &mut Manager, owner: BusTrackOwner, names: &[String]) -> Result {
    let mut r = Ok(());
    for name in names {
        r = r.and(bus_track_add_name(m, owner, name).map(drop));
    }
    r
}

/// `sd_bus_track_remove_name()`: returns whether the name was there.
pub fn bus_track_remove_name(m: &mut Manager, owner: BusTrackOwner, name: &str) -> bool {
    let Some(t) = bus_track_mut(m, owner) else {
        return false;
    };
    let id = t.id;
    match t.names.get_mut(name) {
        None => false,
        Some(i) if i.n_ref > 1 => {
            i.n_ref -= 1;
            true
        }
        Some(_) => bus_track_remove_name_fully(m, owner, id, name),
    }
}

/// EINVAL if the message came in on another connection than the one the track is for.
fn bus_track_sender(m: &mut Manager, owner: BusTrackOwner, message: &Message) -> Result<String> {
    let t = bus_track_mut(m, owner).ok_or(Errno::EINVAL)?;
    if message.bus().as_ref() != Some(&t.bus) {
        return Err(Errno::EINVAL);
    }
    message.sender().map(Into::into).ok_or(Errno::EINVAL)
}

pub fn bus_track_add_sender(
    m: &mut Manager,
    owner: BusTrackOwner,
    message: &Message,
) -> Result<bool> {
    let sender = bus_track_sender(m, owner, message)?;
    bus_track_add_name(m, owner, &sender)
}

/// Without a track nothing is removed, that is no error.
pub fn bus_track_remove_sender(
    m: &mut Manager,
    owner: BusTrackOwner,
    message: &Message,
) -> Result<bool> {
    if bus_track_mut(m, owner).is_none() {
        return Ok(false);
    }
    let sender = bus_track_sender(m, owner, message)?;
    Ok(bus_track_remove_name(m, owner, &sender))
}

/// `bus_track_close()` for all tracks: with the connection all clients are gone.
fn bus_track_close_all(m: &mut Manager, bus: &Bus) {
    let units = m.unit_arena.iter().flat_map(|(u, unit)| {
        let controller = match &unit.kind {
            crate::unit::UnitKind::Scope(s) => s.controller_track.as_ref(),
            _ => None,
        };
        let controller = controller.map(|t| (BusTrackOwner::ScopeController(u), t));
        unit.bus_track
            .as_ref()
            .map(|t| (BusTrackOwner::Unit(u), t))
            .into_iter()
            .chain(controller)
    });
    let jobs = m
        .job_arena
        .iter()
        .filter_map(|(j, job)| Some((BusTrackOwner::Job(j), job.bus_track.as_ref()?)));
    let subscribed = m
        .bus
        .subscribed
        .as_ref()
        .map(|t| (BusTrackOwner::Subscribed, t));
    let owners: Vec<_> = subscribed
        .into_iter()
        .chain(units)
        .chain(jobs)
        .filter(|(_, t)| t.bus == *bus && !t.names.is_empty())
        .map(|(o, t)| {
            debug_assert_eq!(o, t.owner, "a track that is not at its owner");
            o
        })
        .collect();

    for owner in owners {
        if let Some(t) = bus_track_mut(m, owner) {
            t.names.clear();
            bus_track_dispatch(m, owner);
        }
    }
}
