//! `src/shared/bus-polkit.c`: asking polkit whether a client may do something, while other things go
//! on.
//!
//! A handler calls [`bus_verify_polkit_async`] before it changes anything. The first time that sends
//! a question to polkit and returns false, and the handler returns without a reply. When the answer
//! is there the original message is put into the queue of its connection once more. The handler then
//! runs again, with the object looked up again, and this time gets the answer. It can go on to ask
//! for another action, which takes one more round.
//!
//! The answers are forgotten when the event loop is idle, i.e. after the message was dealt with.

use std::any::Any;
use std::rc::Rc;

use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_bus::bus_polkit::{
    PolkitFlags, PolkitReply, bus_message_check_good_user,
    bus_message_new_polkit_auth_call_for_bus, polkit_read_reply,
};
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_STRUCT};
use sd_bus::names::SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED;
use sd_bus::{Bus, BusResult, DictEntry, Error, Message, UnixFd, Variant};
use sd_event::{Enabled, PRIORITY_IDLE, SourceId};
use sd_varlink::json::{Kind, Value, VariantType};
use sd_varlink::{
    ERROR_INTERACTIVE_AUTHENTICATION_REQUIRED, ERROR_PERMISSION_DENIED, Link, dispatch_table,
};

use crate::bus_event::{BusSlot, HasBus, bus_attach_event, bus_call_async, bus_close_unref};

/// A Varlink connection, whatever the server keeps about it.
trait VarlinkRequest {
    fn is_same(&self, other: &dyn Any) -> bool;
    fn dispatch_again(&self) -> Result;
    fn error_errno(&self, e: Errno);
}

impl<U: 'static> VarlinkRequest for Link<U> {
    fn is_same(&self, other: &dyn Any) -> bool {
        other
            .downcast_ref::<Self>()
            .is_some_and(|other| Self::is_same(self, other))
    }

    fn dispatch_again(&self) -> Result {
        Self::dispatch_again(self)
    }

    fn error_errno(&self, e: Errno) {
        let _ = Self::error_errno(self, e);
    }
}

/// The call that waits for the answer.
enum Request {
    Bus(Message),
    Varlink(Rc<dyn VarlinkRequest>),
}

impl Request {
    fn is_message(&self, message: &Message) -> bool {
        matches!(self, Self::Bus(m) if m.is_same(message))
    }

    fn is_link<U: 'static>(&self, link: &Link<U>) -> bool {
        matches!(self, Self::Varlink(l) if l.is_same(link))
    }
}

#[derive(Clone)]
struct Action {
    action: String,
    details: Vec<(String, String)>,
}

impl Action {
    fn new(action: &str, details: &[(&str, &str)]) -> Self {
        let details = details
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        Self {
            action: action.into(),
            details,
        }
    }

    fn is(&self, action: &str, details: &[(&str, &str)]) -> bool {
        self.action == action
            && self.details.len() == details.len()
            && self
                .details
                .iter()
                .zip(details)
                .all(|(a, b)| (a.0.as_str(), a.1.as_str()) == *b)
    }
}

/// `AsyncPolkitQuery`: what is known about one call so far.
struct AsyncPolkitQuery<M> {
    id: u64,
    bus: Bus,
    /// Whether the connection was only opened for this question.
    own_bus: bool,
    request: Request,
    /// The one polkit is being asked about, and the call to it.
    pending: Option<(Action, BusSlot<M>)>,
    /// With whether somebody privileged authenticated.
    authorized_actions: Vec<(Action, bool)>,
    /// An answer other than yes, which ends the matter.
    failed_action: Option<(Action, PolkitReply)>,
    defer_event_source: Option<SourceId>,
}

/// The calls that wait for an answer.
pub struct PolkitRegistry<M> {
    queries: Vec<AsyncPolkitQuery<M>>,
    last_id: u64,
}

impl<M> Default for PolkitRegistry<M> {
    fn default() -> Self {
        Self {
            queries: Vec::new(),
            last_id: 0,
        }
    }
}

impl<M> PolkitRegistry<M> {
    fn get(&mut self, id: u64) -> Option<&mut AsyncPolkitQuery<M>> {
        self.queries.iter_mut().find(|q| q.id == id)
    }

    fn remove(&mut self, id: u64) -> Option<AsyncPolkitQuery<M>> {
        let i = self.queries.iter().position(|q| q.id == id)?;
        Some(self.queries.remove(i))
    }

    /// Daemons do not exit while somebody is being asked.
    pub fn is_empty(&self) -> bool {
        self.queries.is_empty()
    }

    fn find(&self, is_request: impl Fn(&Request) -> bool) -> Option<&AsyncPolkitQuery<M>> {
        self.queries.iter().find(|q| is_request(&q.request))
    }
}

fn async_polkit_query_free<M: HasBus>(m: &mut M, id: u64) {
    let Some(mut q) = m.bus_event_state().polkit_registry.remove(id) else {
        return;
    };
    m.event_loop().drop_source(&mut q.defer_event_source);

    if q.own_bus {
        bus_close_unref(m, &q.bus);
    }
}

/// Runs once the method had the chance to look at the answer. By then the client may have called the next one, and polkit
/// is being asked again: C counts references for that, here the query stays until this is called after the next answer.
fn async_polkit_defer<M: HasBus>(m: &mut M, id: u64) {
    let registry = &mut m.bus_event_state().polkit_registry;
    if registry.get(id).is_some_and(|q| q.pending.is_none()) {
        async_polkit_query_free(m, id);
    }
}

/// When a connection is closed nobody is left to ask, and maybe nobody to reply to.
pub(crate) fn async_polkit_forget_bus<M: HasBus>(m: &mut M, bus: &Bus) {
    let queries = std::mem::take(&mut m.bus_event_state().polkit_registry.queries);
    for mut q in queries {
        if q.bus == *bus {
            m.event_loop().drop_source(&mut q.defer_event_source);
        } else {
            m.bus_event_state().polkit_registry.queries.push(q);
        }
    }
}

fn async_polkit_process_reply<M: HasBus>(m: &mut M, id: u64, reply: &Message) -> Result {
    let Some(q) = m.bus_event_state().polkit_registry.get(id) else {
        return Ok(());
    };
    let Some((a, _)) = q.pending.take() else {
        return Ok(());
    };

    let answer = polkit_read_reply(reply)?;
    match &answer {
        PolkitReply::Authorized { admin } => {
            log_debug!("Polkit authorization for action '{}' succeeded.", a.action);
            q.authorized_actions.push((a.clone(), *admin));
        }
        PolkitReply::Denied => match reply.error() {
            Some(e) => {
                log_debug!(
                    "Polkit authorization for action '{}' failed with an polkit error: {}",
                    a.action,
                    e.name
                )
            }
            None => log_debug!("Polkit authorization for action '{}' denied.", a.action),
        },
        PolkitReply::Challenge => log_debug!(
            "Polkit authorization for action '{}' requires interactive authentication, which we didn't allow.",
            a.action
        ),
        PolkitReply::Absent => {
            log_debug!(
                "Polkit found to be unavailable while trying to authorize action '{}'.",
                a.action
            );
        }
        PolkitReply::Error(e) => {
            log_debug!(
                "Polkit authorization for action '{}' failed with an unexpected error: {}",
                a.action,
                e.name
            )
        }
    }
    if !matches!(answer, PolkitReply::Authorized { .. }) {
        q.failed_action = Some((a, answer));
    }

    let mut defer = q.defer_event_source;
    if defer.is_none() {
        let source = m.event_loop().add_defer(Rc::new(move |m, _, _| {
            async_polkit_defer(m, id);
            Ok(())
        }))?;
        defer = Some(source);
        if let Some(q) = m.bus_event_state().polkit_registry.get(id) {
            q.defer_event_source = defer;
        }
        m.event_loop().set_priority(source, PRIORITY_IDLE)?;
    }
    if let Some(source) = defer {
        m.event_loop().set_enabled(source, Enabled::OneShot)?;
    }

    let Some(q) = m.bus_event_state().polkit_registry.get(id) else {
        return Ok(());
    };
    match &q.request {
        Request::Bus(message) => {
            message.rewind(true)?;
            q.bus.enqueue_for_read(message.clone())
        }
        Request::Varlink(link) => link.dispatch_again(),
    }
}

fn async_polkit_callback<M: HasBus>(m: &mut M, id: u64, reply: &Message) {
    if let Err(e) = async_polkit_process_reply(m, id, reply) {
        log_debug_errno!(
            e,
            "Processing asynchronous PolicyKit reply failed, ignoring"
        );
        if let Some(q) = m.bus_event_state().polkit_registry.get(id) {
            match &q.request {
                Request::Bus(message) => drop(message.reply_method_errno(e)),
                Request::Varlink(link) => link.error_errno(e),
            }
        }
        async_polkit_query_free(m, id);
    }
}

impl<M> AsyncPolkitQuery<M> {
    /// `async_polkit_query_check_action()`: `None` if the action was not asked about yet. Else
    /// whether somebody privileged authenticated.
    fn check_action(
        &self,
        action: &str,
        details: &[(&str, &str)],
        flags: PolkitFlags,
    ) -> BusResult<Option<bool>> {
        if let Some((_, admin)) = self
            .authorized_actions
            .iter()
            .find(|(a, _)| a.is(action, details))
        {
            return Ok(Some(*admin));
        }
        let Some((failed, answer)) = &self.failed_action else {
            return Ok(None);
        };

        // Without polkit there is no use in asking for other actions either.
        if failed.action == action || *answer == PolkitReply::Absent {
            return match answer.to_error(flags) {
                Some(e) => Err(e),
                None => Ok(Some(false)),
            };
        }
        // The failure for another action is final.
        Err(Errno::EBUSY.into())
    }
}

/// Sends the question. `id` is the one of the query if there is one for this request already.
fn async_polkit_ask<M: HasBus>(
    m: &mut M,
    bus: Bus,
    own_bus: bool,
    question: Message,
    id: Option<u64>,
    action: Action,
    request: impl FnOnce() -> Request,
) -> Result {
    let id = id.unwrap_or_else(|| {
        let registry = &mut m.bus_event_state().polkit_registry;
        registry.last_id += 1;
        registry.last_id
    });
    let slot = bus_call_async(
        m,
        &bus,
        question,
        0,
        Rc::new(move |m, reply| async_polkit_callback(m, id, reply)),
    )?;
    let pending = Some((action, slot));
    match m.bus_event_state().polkit_registry.get(id) {
        Some(q) => q.pending = pending,
        None => m
            .bus_event_state()
            .polkit_registry
            .queries
            .push(AsyncPolkitQuery {
                id,
                bus,
                own_bus,
                request: request(),
                pending,
                authorized_actions: Vec::new(),
                failed_action: None,
                defer_event_source: None,
            }),
    }
    Ok(())
}

/// `None` if polkit is being asked, else whether the caller is, or authenticated as, somebody
/// privileged. An error if access is denied. `good_user` is a user who may do this in any case.
pub fn bus_verify_polkit_async_full<M: HasBus>(
    m: &mut M,
    call: &Message,
    action: &str,
    details: &[(&str, &str)],
    good_user: Option<u32>,
    mut flags: PolkitFlags,
) -> BusResult<Option<bool>> {
    log_debug!("Trying to acquire polkit authentication for '{action}'.");

    if let (true, admin) = bus_message_check_good_user(call, good_user)? {
        return Ok(Some(admin));
    }

    let known = m
        .bus_event_state()
        .polkit_registry
        .find(|r| r.is_message(call));
    if let Some(q) = known {
        let r = q.check_action(action, details, flags);
        if !matches!(r, Ok(None)) {
            log_debug!("Found matching previous polkit authentication for '{action}'.");
            return r;
        }
    }
    let id = known.map(|q| q.id);

    if !flags.contains(PolkitFlags::ALWAYS_QUERY) && call.query_sender_privilege(None)? {
        return Ok(Some(true));
    }

    if call.allow_interactive_authorization() {
        flags |= PolkitFlags::ALLOW_INTERACTIVE;
    }
    let question = bus_message_new_polkit_auth_call_for_bus(call, action, details, flags)?;
    let bus = call.bus().ok_or(Errno::ENOTCONN)?;
    async_polkit_ask(
        m,
        bus,
        false,
        question,
        id,
        Action::new(action, details),
        || Request::Bus(call.clone()),
    )?;
    Ok(None)
}

/// True if the caller may go on. If not polkit is being asked, and the handler has to return without
/// a reply. An error if access is denied.
pub fn bus_verify_polkit_async<M: HasBus>(
    m: &mut M,
    call: &Message,
    action: &str,
    details: &[(&str, &str)],
) -> std::result::Result<bool, Error> {
    Ok(
        bus_verify_polkit_async_full(m, call, action, details, None, PolkitFlags::empty())?
            .is_some(),
    )
}

// Varlink

/// `varlink_check_peer_privilege()`: root, and whoever we run as.
fn varlink_check_peer_privilege<U>(link: &Link<U>) -> Result<bool> {
    let peer_uid = link.peer_uid()?;
    // SAFETY: getuid() cannot fail.
    let our_uid = unsafe { libc::getuid() };
    Ok(peer_uid == our_uid || (our_uid != 0 && peer_uid == 0))
}

fn varlink_allow_interactive_authentication<U>(link: &Link<U>) -> bool {
    let parameters = match link.current_parameters() {
        Ok(parameters) => parameters,
        Err(e) => {
            log_debug_errno!(e, "Unable to query current parameters");
            return false;
        }
    };
    match parameters
        .get("allowInteractiveAuthentication")
        .map(Value::kind)
    {
        None => false,
        Some(Kind::Bool(b)) => *b,
        Some(_) => {
            log_debug!(
                "Incoming 'allowInteractiveAuthentication' field is not a boolean, ignoring."
            );
            false
        }
    }
}

fn bus_message_new_polkit_auth_call_for_varlink<U>(
    bus: &Bus,
    link: &Link<U>,
    action: &str,
    details: &[(&str, &str)],
    flags: PolkitFlags,
) -> Result<Message> {
    // A PID could be reused by the time polkit looks at it.
    let pidfd = link.peer_pidfd().map_err(|e| {
        if !errno_is_not_supported(e) {
            return e;
        }
        log_debug!("Failed to get peer pidfd, cannot securely authenticate.");
        Errno::EPERM
    })?;
    let uid = link.peer_uid()?;

    let mut c = bus.new_method_call(
        Some("org.freedesktop.PolicyKit1"),
        "/org/freedesktop/PolicyKit1/Authority",
        Some("org.freedesktop.PolicyKit1.Authority"),
        "CheckAuthorization",
    )?;
    c.with_container(SD_BUS_TYPE_STRUCT, "sa{sv}", |c| {
        c.append("unix-process")?;
        c.with_container(SD_BUS_TYPE_ARRAY, "{sv}", |c| {
            c.append(&DictEntry("pidfd", Variant(UnixFd(pidfd))))?;
            c.append(&DictEntry("uid", Variant(uid as i32)))
        })
    })?;
    let details: Vec<_> = details.iter().map(|(k, v)| DictEntry(*k, *v)).collect();
    c.append_args(&(
        action,
        details,
        (flags & PolkitFlags::MASK_PUBLIC).bits(),
        "",
    ))?;
    Ok(c)
}

/// `bus_verify_polkit_async_full()` for the peer of a Varlink connection, which was sent the error if
/// access is denied. `None` means that the method has to return without a reply, it is called again.
pub fn varlink_verify_polkit_async_full<M: HasBus, U: 'static>(
    m: &mut M,
    link: &Link<U>,
    bus: Option<&Bus>,
    action: &str,
    details: &[(&str, &str)],
    good_user: Option<u32>,
    mut flags: PolkitFlags,
) -> Result<Option<bool>> {
    log_debug!("Trying to acquire polkit authentication for '{action}'.");

    if let Some(good_user) = good_user {
        let peer_uid = link.peer_uid()?;
        if peer_uid == good_user {
            return Ok(Some(peer_uid == 0));
        }
    }
    if !flags.contains(PolkitFlags::ALWAYS_QUERY) && varlink_check_peer_privilege(link)? {
        return Ok(Some(true));
    }

    let known = m
        .bus_event_state()
        .polkit_registry
        .find(|r| r.is_link(link));
    if let Some(q) = known {
        let r = q.check_action(action, details, flags);
        if !matches!(r, Ok(None)) {
            log_debug!("Found matching previous polkit authentication for '{action}'.");
        }
        match r {
            Ok(None) => (),
            Ok(admin) => return Ok(admin),
            Err(e) => {
                if !flags.contains(PolkitFlags::DONT_REPLY) {
                    if e.has_name(SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED) {
                        let _ = link.error(ERROR_INTERACTIVE_AUTHENTICATION_REQUIRED, Value::NULL);
                    } else if errno_is_privilege(e.errno()) {
                        let _ = link.error(ERROR_PERMISSION_DENIED, Value::NULL);
                    }
                }
                return Err(e.errno());
            }
        }
    }
    let id = known.map(|q| q.id);
    let known_bus = known.map(|q| q.bus.clone());

    if varlink_allow_interactive_authentication(link) {
        flags |= PolkitFlags::ALLOW_INTERACTIVE;
    }

    let (bus, own_bus) = match known_bus.or_else(|| bus.cloned()) {
        Some(bus) => (bus, false),
        None => {
            let bus = Bus::open_system()?;
            bus_attach_event(m, &bus, 0)?;
            (bus, true)
        }
    };
    let r = bus_message_new_polkit_auth_call_for_varlink(&bus, link, action, details, flags)
        .and_then(|question| {
            let request = || Request::Varlink(Rc::new(link.clone()));
            async_polkit_ask(
                m,
                bus.clone(),
                own_bus,
                question,
                id,
                Action::new(action, details),
                request,
            )
        });
    if let Err(e) = r {
        if own_bus {
            bus_close_unref(m, &bus);
        }
        return Err(e);
    }
    Ok(None)
}

/// True if the method may go on. If not polkit is being asked, and the method has to return without a
/// reply. An error, which the client was told, if access is denied.
pub fn varlink_verify_polkit_async<M: HasBus, U: 'static>(
    m: &mut M,
    link: &Link<U>,
    bus: Option<&Bus>,
    action: &str,
    details: &[(&str, &str)],
) -> Result<bool> {
    Ok(
        varlink_verify_polkit_async_full(
            m,
            link,
            bus,
            action,
            details,
            None,
            PolkitFlags::empty(),
        )?
        .is_some(),
    )
}

/// Whether polkit allowed the action already, and if so whether somebody privileged authenticated.
pub fn varlink_has_polkit_action<M: HasBus, U: 'static>(
    m: &mut M,
    link: &Link<U>,
    action: &str,
    details: &[(&str, &str)],
) -> Option<bool> {
    let q = m
        .bus_event_state()
        .polkit_registry
        .find(|r| r.is_link(link))?;
    q.authorized_actions
        .iter()
        .find(|(a, _)| a.is(action, details))
        .map(|(_, admin)| *admin)
}

/// `dispatch_table_polkit_only`: for methods whose only parameter is the flag for interactive authentication.
pub fn varlink_dispatch_polkit_only<U>(link: &Link<U>, parameters: &Value) -> Result {
    link.dispatch(
        parameters,
        dispatch_table! { (); "allowInteractiveAuthentication", VariantType::Boolean; },
        &mut (),
    )
}

#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    use sd_basic::id128::Id128;
    use sd_bus::Processed;

    use super::*;
    use crate::{Daemon, application};

    struct App {
        daemon: Daemon<Self>,
    }

    application!(App, daemon);

    /// The other end of a connection, which plays polkit.
    struct Polkit(Bus);

    impl Polkit {
        fn read(&self) -> Message {
            loop {
                match self.0.process().unwrap() {
                    Processed::Message(m) => return m,
                    Processed::Idle => assert!(self.0.wait(1_000_000).unwrap(), "no question"),
                    _ => (),
                }
            }
        }

        fn authorize(&self) {
            let details: &[DictEntry<&str, &str>] = &[];
            self.read()
                .reply_method_return(&((true, false, details),))
                .unwrap();
            self.0.flush().unwrap();
        }
    }

    fn connect() -> (App, Bus, Polkit) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let start = |fd: UnixStream, server: bool| {
            let bus = Bus::new();
            bus.set_fd(OwnedFd::from(fd)).unwrap();
            if server {
                bus.set_server(Id128 { bytes: [1; 16] }).unwrap();
            }
            bus.start().unwrap();
            bus
        };
        let (ours, theirs) = (start(ours, false), start(theirs, true));
        let mut m = App {
            daemon: Daemon::new().unwrap(),
        };
        bus_attach_event(&mut m, &ours, 0).unwrap();
        (m, ours, Polkit(theirs))
    }

    fn question(bus: &Bus) -> Message {
        bus.new_method_call(None, "/", Some("org.example"), "CheckAuthorization")
            .unwrap()
    }

    fn ask(m: &mut App, bus: &Bus, id: Option<u64>, action: &str, call: &Message) {
        let request = || Request::Bus(call.clone());
        async_polkit_ask(
            m,
            bus.clone(),
            true,
            question(bus),
            id,
            Action::new(action, &[]),
            request,
        )
        .unwrap();
    }

    /// Runs until there is nothing left to do, the connection included.
    fn run_until_idle(m: &mut App) {
        while sd_event::run(m, 50_000).unwrap() {}
    }

    /// The same client may call the next method as soon as it has the reply to the first one, which is before the query is
    /// cleaned up.
    #[test]
    fn a_new_question_keeps_the_query_alive() {
        let (mut m, bus, polkit) = connect();
        let call = {
            // Any message that came from somewhere will do.
            let mut call = question(&polkit.0);
            call.append_args(&()).unwrap();
            polkit.0.send(call).unwrap();
            polkit.0.flush().unwrap();
            loop {
                match bus.process().unwrap() {
                    Processed::Message(m) => break m,
                    Processed::Idle => assert!(bus.wait(1_000_000).unwrap()),
                    _ => (),
                }
            }
        };

        ask(&mut m, &bus, None, "first", &call);
        let id = m.bus_event_state().polkit_registry.last_id;
        polkit.authorize();
        while m
            .bus_event_state()
            .polkit_registry
            .get(id)
            .unwrap()
            .pending
            .is_some()
        {
            assert!(sd_event::run(&mut m, 1_000_000).unwrap());
        }

        ask(&mut m, &bus, Some(id), "second", &call);
        run_until_idle(&mut m);
        assert!(
            bus.is_open(),
            "the connection was closed although an answer is pending"
        );
        polkit.authorize();
        while m
            .bus_event_state()
            .polkit_registry
            .get(id)
            .is_some_and(|q| q.pending.is_some())
        {
            assert!(sd_event::run(&mut m, 1_000_000).unwrap());
        }
        let q = m.bus_event_state().polkit_registry.get(id).unwrap();
        for action in ["first", "second"] {
            assert!(
                q.check_action(action, &[], PolkitFlags::empty())
                    .unwrap()
                    .is_some(),
                "{action}"
            );
        }

        // And after the last answer it goes away.
        run_until_idle(&mut m);
        assert!(m.bus_event_state().polkit_registry.is_empty());
        assert!(!bus.is_open());
    }
}
