//! Objects that can be called (bus-objects.c): tables of methods, properties and signals, and what
//! the standard interfaces do with them.
//!
//! An `ObjectServer` is independent of connections, one can serve several. It hands the state of the
//! application to the handlers, hence has to live outside of it, in an `Rc` for example. Objects may
//! be added and removed at any time, even by handlers.

use crate::bus_internal::*;
use crate::bus_introspect::Introspect;
use crate::bus_message::{Message, MessageType};
use crate::bus_signature::*;
use crate::bus_type::*;
use crate::codec::ObjectPath;
use crate::error::{BusResult, Error};
use crate::names;
use crate::sd_bus::Bus;
use indexmap::IndexSet;
use sd_basic::{Errno, Result, log_debug_errno};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

pub const SD_BUS_VTABLE_DEPRECATED: u64 = 1 << 0;
/// Works, but does not show up in introspection data and lists of properties.
pub const SD_BUS_VTABLE_HIDDEN: u64 = 1 << 1;
/// Anybody may call the method or set the property. Without this it takes a capability.
pub const SD_BUS_VTABLE_UNPRIVILEGED: u64 = 1 << 2;
pub const SD_BUS_VTABLE_METHOD_NO_REPLY: u64 = 1 << 3;
/// Never changes.
pub const SD_BUS_VTABLE_PROPERTY_CONST: u64 = 1 << 4;
/// Changes are announced with the new value.
pub const SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE: u64 = 1 << 5;
/// Changes are announced, but not the new value.
pub const SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION: u64 = 1 << 6;
/// Too expensive for GetAll(), only sent when asked for by name.
pub const SD_BUS_VTABLE_PROPERTY_EXPLICIT: u64 = 1 << 7;
/// Erases call and reply from memory.
pub const SD_BUS_VTABLE_SENSITIVE: u64 = 1 << 8;

const CAPABILITY_SHIFT: u32 = 40;
const CAP_SYS_ADMIN: u32 = 21;

/// The capability that replaces `UNPRIVILEGED`, CAP_SYS_ADMIN by default. Of a table it applies to all
/// members that have none of their own.
#[allow(non_snake_case)]
pub const fn SD_BUS_VTABLE_CAPABILITY(cap: u32) -> u64 {
    ((cap as u64 + 1) & 0xFFFF) << CAPABILITY_SHIFT
}

fn flags_capability(flags: u64) -> Option<u32> {
    (((flags >> CAPABILITY_SHIFT) & 0xFFFF) as u32).checked_sub(1)
}

/// Signature and name of an argument. The name may be empty if all of them are.
pub type Arg = (&'static str, &'static str);

/// Handles a call. With `Ok` it is the handler that replies, right away with
/// `Message::reply_method_return()` or any time later with a clone of the message. An error is sent as
/// the reply.
pub type MethodHandler<M, O> = fn(&mut M, &O, &Message) -> BusResult;

/// Appends the value to the reply or signal, not wrapped into a variant.
pub type PropertyGet<M, O> = fn(&mut M, &O, &mut Message) -> BusResult;

/// Reads the value from the message, not wrapped into a variant.
pub type PropertySet<M, O> = fn(&mut M, &O, &Message) -> BusResult;

/// Where a request comes from, for looking up its object.
pub struct ObjectContext<'a> {
    pub bus: &'a Bus,
    pub path: &'a str,
    /// Empty when looking for enumerated objects.
    pub interface: &'a str,
    /// The call, `None` while a signal is being built.
    pub message: Option<&'a Message>,
}

/// `None` if there is no such object, or if it does not have the interface.
pub type ObjectFind<M, O> = fn(&mut M, &ObjectContext<'_>) -> BusResult<Option<O>>;

/// The paths of the objects below the registered path.
pub type NodeEnumerator<M> = fn(&mut M, &ObjectContext<'_>) -> BusResult<Vec<String>>;

pub struct Method<M: 'static, O: 'static> {
    pub member: &'static str,
    pub args: &'static [Arg],
    pub result: &'static [Arg],
    /// `None` replies with success and does nothing.
    pub handler: Option<MethodHandler<M, O>>,
    pub flags: u64,
}

pub struct Property<M: 'static, O: 'static> {
    pub member: &'static str,
    pub signature: &'static str,
    pub get: PropertyGet<M, O>,
    pub set: Option<PropertySet<M, O>>,
    pub flags: u64,
}

/// Only for introspection data, nothing checks what is emitted.
pub struct Signal {
    pub member: &'static str,
    pub args: &'static [Arg],
    pub flags: u64,
}

pub enum VtableEntry<M: 'static, O: 'static> {
    Method(Method<M, O>),
    Property(Property<M, O>),
    Signal(Signal),
}

/// What an interface consists of, in the order in which it is shown.
pub struct Vtable<M: 'static, O: 'static> {
    pub flags: u64,
    pub entries: &'static [VtableEntry<M, O>],
}

impl<M: 'static, O: 'static> VtableEntry<M, O> {
    pub(crate) fn flags(&self) -> u64 {
        match self {
            Self::Method(m) => m.flags,
            Self::Property(p) => p.flags,
            Self::Signal(s) => s.flags,
        }
    }
}

impl<M: 'static, O: 'static> Vtable<M, O> {
    pub const fn new(flags: u64, entries: &'static [VtableEntry<M, O>]) -> Self {
        Self { flags, entries }
    }

    pub const fn method(
        member: &'static str,
        args: &'static [Arg],
        result: &'static [Arg],
        handler: MethodHandler<M, O>,
        flags: u64,
    ) -> VtableEntry<M, O> {
        VtableEntry::Method(Method {
            member,
            args,
            result,
            handler: Some(handler),
            flags,
        })
    }

    pub const fn nop_method(member: &'static str, flags: u64) -> VtableEntry<M, O> {
        VtableEntry::Method(Method {
            member,
            args: &[],
            result: &[],
            handler: None,
            flags,
        })
    }

    pub const fn property(
        member: &'static str,
        signature: &'static str,
        get: PropertyGet<M, O>,
        flags: u64,
    ) -> VtableEntry<M, O> {
        VtableEntry::Property(Property {
            member,
            signature,
            get,
            set: None,
            flags,
        })
    }

    pub const fn writable_property(
        member: &'static str,
        signature: &'static str,
        get: PropertyGet<M, O>,
        set: PropertySet<M, O>,
        flags: u64,
    ) -> VtableEntry<M, O> {
        VtableEntry::Property(Property {
            member,
            signature,
            get,
            set: Some(set),
            flags,
        })
    }

    pub const fn signal(
        member: &'static str,
        args: &'static [Arg],
        flags: u64,
    ) -> VtableEntry<M, O> {
        VtableEntry::Signal(Signal {
            member,
            args,
            flags,
        })
    }

    fn properties(&self) -> impl Iterator<Item = &Property<M, O>> {
        self.entries.iter().filter_map(|e| match e {
            VtableEntry::Property(p) => Some(p),
            _ => None,
        })
    }

    fn find_method(&self, member: &str) -> Option<&Method<M, O>> {
        self.entries.iter().find_map(|e| match e {
            VtableEntry::Method(m) if m.member == member => Some(m),
            _ => None,
        })
    }

    fn is_valid(&self) -> bool {
        fn args_are_valid(lists: &[&[Arg]]) -> bool {
            let all = || lists.iter().flat_map(|l| l.iter());
            let named = all().any(|(_, n)| !n.is_empty());
            all().all(|(s, n)| {
                if named {
                    signature_is_single(s, false) && member_name_is_valid(n)
                } else {
                    signature_is_valid(s, false)
                }
            })
        }

        let count = |flags: u64| {
            (flags
                & (SD_BUS_VTABLE_PROPERTY_CONST
                    | SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE
                    | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION))
                .count_ones()
        };

        self.entries.iter().all(|e| match e {
            VtableEntry::Method(m) => {
                member_name_is_valid(m.member)
                    && args_are_valid(&[m.args, m.result])
                    && count(m.flags) == 0
            }
            VtableEntry::Property(p) => {
                member_name_is_valid(p.member)
                    && signature_is_single(p.signature, false)
                    && p.flags & SD_BUS_VTABLE_METHOD_NO_REPLY == 0
                    && count(p.flags) <= 1
                    && !(p.flags & SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE != 0
                        && p.flags & SD_BUS_VTABLE_PROPERTY_EXPLICIT != 0)
                    && if p.set.is_some() {
                        p.flags & SD_BUS_VTABLE_PROPERTY_CONST == 0
                    } else {
                        p.flags & SD_BUS_VTABLE_UNPRIVILEGED == 0
                    }
            }
            VtableEntry::Signal(s) => {
                member_name_is_valid(s.member)
                    && args_are_valid(&[s.args])
                    && s.flags & SD_BUS_VTABLE_UNPRIVILEGED == 0
            }
        })
    }
}

fn join_signature(args: &[Arg]) -> String {
    args.iter().map(|(s, _)| *s).collect()
}

enum Locator<M, O> {
    Object(O),
    Find(ObjectFind<M, O>),
}

/// The tables of one interface of an object, each with what it is about.
type ObjectTables<M, O> = Vec<(O, Rc<NodeVtable<M, O>>)>;

struct NodeVtable<M: 'static, O: 'static> {
    slot: u64,
    is_fallback: bool,
    interface: String,
    vtable: &'static Vtable<M, O>,
    locator: Locator<M, O>,
}

struct Node<M: 'static, O: 'static> {
    /// The last one added comes first.
    children: Vec<String>,
    vtables: Vec<Rc<NodeVtable<M, O>>>,
    enumerators: Vec<(u64, NodeEnumerator<M>)>,
    object_managers: Vec<u64>,
}

impl<M, O> Node<M, O> {
    fn is_unused(&self) -> bool {
        self.children.is_empty()
            && self.vtables.is_empty()
            && self.enumerators.is_empty()
            && self.object_managers.is_empty()
    }
}

/// What was added, for removing it again.
#[derive(Debug, PartialEq, Eq)]
pub struct Slot {
    path: String,
    id: u64,
}

/// Registered objects. `M` is the state of the application, `O` whatever it uses to tell its objects
/// apart: an index, a key, an `Rc`.
pub struct ObjectServer<M: 'static, O: Clone + 'static> {
    nodes: RefCell<HashMap<String, Node<M, O>>>,
    next_slot: Cell<u64>,
}

impl<M: 'static, O: Clone + 'static> Default for ObjectServer<M, O> {
    fn default() -> Self {
        Self::new()
    }
}

/// How a request for one path on one connection is dealt with.
struct Request<'a, M> {
    state: &'a mut M,
    bus: &'a Bus,
    message: Option<&'a Message>,
}

impl<M: 'static, O: Clone + 'static> ObjectServer<M, O> {
    pub fn new() -> Self {
        Self {
            nodes: RefCell::new(HashMap::new()),
            next_slot: Cell::new(1),
        }
    }

    // Registration

    fn allocate(&self, path: &str, add: impl FnOnce(&mut Node<M, O>, u64)) -> Slot {
        fn node<'a, M, O>(
            nodes: &'a mut HashMap<String, Node<M, O>>,
            path: &str,
        ) -> &'a mut Node<M, O> {
            if !nodes.contains_key(path)
                && let Some(parent) = object_path_prefixes(path).next()
            {
                node(nodes, parent).children.insert(0, path.into());
            }
            nodes.entry(path.into()).or_insert_with(|| Node {
                children: Vec::new(),
                vtables: Vec::new(),
                enumerators: Vec::new(),
                object_managers: Vec::new(),
            })
        }

        let id = self.next_slot.get();
        self.next_slot.set(id + 1);
        add(node(&mut self.nodes.borrow_mut(), path), id);
        Slot {
            path: path.into(),
            id,
        }
    }

    fn add_vtable_internal(
        &self,
        path: &str,
        interface: &str,
        vtable: &'static Vtable<M, O>,
        is_fallback: bool,
        locator: Locator<M, O>,
    ) -> Result<Slot> {
        if !object_path_is_valid(path)
            || !interface_name_is_valid(interface)
            || matches!(
                interface,
                "org.freedesktop.DBus.Properties"
                    | "org.freedesktop.DBus.Introspectable"
                    | "org.freedesktop.DBus.Peer"
                    | "org.freedesktop.DBus.ObjectManager"
            )
            || !vtable.is_valid()
        {
            return Err(Errno::EINVAL);
        }

        let mut position = None;
        if let Some(n) = self.nodes.borrow().get(path) {
            for (i, c) in n.vtables.iter().enumerate() {
                if c.is_fallback != is_fallback {
                    return Err(Errno::EPROTOTYPE);
                }
                if c.interface == interface {
                    let clash = std::ptr::eq(c.vtable, vtable)
                        || vtable.entries.iter().any(|e| match e {
                            VtableEntry::Method(m) => c.vtable.find_method(m.member).is_some(),
                            VtableEntry::Property(p) => {
                                c.vtable.properties().any(|q| q.member == p.member)
                            }
                            VtableEntry::Signal(_) => false,
                        });
                    if clash {
                        return Err(Errno::EEXIST);
                    }
                    // Tables of the same interface stay together.
                    position = Some(i + 1);
                }
            }
        }

        Ok(self.allocate(path, |n, slot| {
            let position = position.unwrap_or(n.vtables.len());
            n.vtables.insert(
                position,
                Rc::new(NodeVtable {
                    slot,
                    is_fallback,
                    interface: interface.into(),
                    vtable,
                    locator,
                }),
            );
        }))
    }

    /// `sd_bus_add_object_vtable()`: gives the object at `path` an interface.
    pub fn add_object_vtable(
        &self,
        path: &str,
        interface: &str,
        vtable: &'static Vtable<M, O>,
        object: O,
    ) -> Result<Slot> {
        self.add_vtable_internal(path, interface, vtable, false, Locator::Object(object))
    }

    /// `sd_bus_add_fallback_vtable()`: the same for all objects at or below `prefix` that `find`
    /// knows.
    pub fn add_fallback_vtable(
        &self,
        prefix: &str,
        interface: &str,
        vtable: &'static Vtable<M, O>,
        find: ObjectFind<M, O>,
    ) -> Result<Slot> {
        self.add_vtable_internal(prefix, interface, vtable, true, Locator::Find(find))
    }

    /// `sd_bus_add_node_enumerator()`: lists what is below `path`, in introspection data and for
    /// object managers.
    pub fn add_node_enumerator(&self, path: &str, enumerator: NodeEnumerator<M>) -> Result<Slot> {
        if !object_path_is_valid(path) {
            return Err(Errno::EINVAL);
        }
        Ok(self.allocate(path, |n, slot| n.enumerators.insert(0, (slot, enumerator))))
    }

    /// `sd_bus_add_object_manager()`: gives the object the ObjectManager interface.
    pub fn add_object_manager(&self, path: &str) -> Result<Slot> {
        if !object_path_is_valid(path) {
            return Err(Errno::EINVAL);
        }
        Ok(self.allocate(path, |n, slot| n.object_managers.insert(0, slot)))
    }

    pub fn remove(&self, Slot { path, id: slot }: Slot) {
        let mut nodes = self.nodes.borrow_mut();
        let Some(n) = nodes.get_mut(&path) else {
            return;
        };
        n.vtables.retain(|v| v.slot != slot);
        n.enumerators.retain(|(id, _)| *id != slot);
        n.object_managers.retain(|id| *id != slot);

        // Drop nodes that have no use anymore, upwards.
        let mut path = path.as_str();
        while nodes.get(path).is_some_and(Node::is_unused) {
            nodes.remove(path);
            let Some(parent) = object_path_prefixes(path).next() else {
                break;
            };
            if let Some(p) = nodes.get_mut(parent) {
                p.children.retain(|c| c != path);
            }
            path = parent;
        }
    }

    // Lookup

    /// The tables that apply to objects at `node`, or with `require_fallback` to those below it.
    fn vtables(&self, node: &str, require_fallback: bool) -> Vec<Rc<NodeVtable<M, O>>> {
        self.nodes.borrow().get(node).map_or_else(Vec::new, |n| {
            n.vtables
                .iter()
                .filter(|v| !require_fallback || v.is_fallback)
                .cloned()
                .collect()
        })
    }

    fn has_object_manager(&self, node: &str) -> bool {
        self.nodes
            .borrow()
            .get(node)
            .is_some_and(|n| !n.object_managers.is_empty())
    }

    /// `node_vtable_get_userdata()`
    fn find_object(
        &self,
        req: &mut Request<'_, M>,
        path: &str,
        c: &NodeVtable<M, O>,
    ) -> BusResult<Option<O>> {
        match &c.locator {
            Locator::Object(o) => Ok(Some(o.clone())),
            Locator::Find(find) => find(
                req.state,
                &ObjectContext {
                    bus: req.bus,
                    path,
                    interface: &c.interface,
                    message: req.message,
                },
            ),
        }
    }

    /// `add_subtree_to_set()`
    fn add_subtree(
        &self,
        req: &mut Request<'_, M>,
        prefix: &str,
        node: &str,
        recursive: bool,
        set: &mut IndexSet<String>,
    ) -> BusResult {
        let (enumerators, children) = match self.nodes.borrow().get(node) {
            Some(n) => (n.enumerators.clone(), n.children.clone()),
            None => return Ok(()),
        };

        for (_, enumerator) in enumerators {
            let mut l = enumerator(
                req.state,
                &ObjectContext {
                    bus: req.bus,
                    path: prefix,
                    interface: "",
                    message: req.message,
                },
            )?;
            l.sort();
            for k in l {
                if !object_path_is_valid(&k) {
                    return Err(Errno::EINVAL.into());
                }
                if object_path_startswith(&k, prefix).is_some() {
                    set.insert(k);
                }
            }
        }

        for i in children {
            if object_path_startswith(&i, prefix).is_none() {
                continue;
            }
            set.insert(i.clone());
            // Another object manager takes care of what is below it.
            if recursive && !self.has_object_manager(&i) {
                self.add_subtree(req, prefix, &i, recursive, set)?;
            }
        }
        Ok(())
    }

    /// Whether anything is attached to this node for the path.
    fn node_exists(
        &self,
        req: &mut Request<'_, M>,
        node: &str,
        path: &str,
        require_fallback: bool,
    ) -> BusResult<bool> {
        if !require_fallback
            && self
                .nodes
                .borrow()
                .get(node)
                .is_some_and(|n| !n.enumerators.is_empty() || !n.object_managers.is_empty())
        {
            return Ok(true);
        }
        for c in self.vtables(node, require_fallback) {
            if self.find_object(req, path, &c)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Dispatching

    /// Deals with a message `process()` returned, unless it is a reply or signal. A call is always
    /// answered, if need be with an error. This may have to ask the bus who the caller is, and then
    /// blocks.
    pub fn dispatch(&self, state: &mut M, bus: &Bus, m: &Message) -> Result<bool> {
        if m.type_() != MessageType::MethodCall || bus.is_monitor() {
            return Ok(false);
        }
        if bus.process_builtin(m)? {
            return Ok(true);
        }

        let mut req = Request {
            state,
            bus,
            message: Some(m),
        };
        match self.process_object(&mut req, m) {
            Ok(true) => (),
            Ok(false) => m.reply_unknown_object()?,
            Err(e) => {
                // If that cannot be sent, because the text is not valid for example, this is no reason
                // to give up the connection.
                if let Err(r) = m.reply_method_error(&e) {
                    log_debug_errno!(r, "Failed to send error reply, ignoring");
                }
                m.log_debug(
                    "Failed to process",
                    "",
                    &format!(": {}", e.bus_error_message()),
                );
            }
        }
        Ok(true)
    }

    /// `bus_process_object()`: returns whether the call was handled.
    fn process_object(&self, req: &mut Request<'_, M>, m: &Message) -> BusResult<bool> {
        // Never respond to a call that is not for us in particular.
        if req.bus.is_bus_client() && m.destination().is_none() {
            return Ok(false);
        }
        let path = m.path().ok_or(Errno::EINVAL)?;

        let mut found_object = false;
        let prefixes =
            std::iter::once((path, false)).chain(object_path_prefixes(path).map(|p| (p, true)));
        for (node, require_fallback) in prefixes {
            if self.object_find_and_run(req, m, node, require_fallback, &mut found_object)? {
                return Ok(true);
            }
        }
        if !found_object {
            return Ok(false);
        }

        let e = if m.is_method_call(Some("org.freedesktop.DBus.Properties"), Some("Get"))
            || m.is_method_call(Some("org.freedesktop.DBus.Properties"), Some("Set"))
        {
            m.rewind(true)?;
            let interface = m.read::<&str>().unwrap_or("(null)");
            let property = m.read::<&str>().unwrap_or("(null)");
            Error::new(
                names::SD_BUS_ERROR_UNKNOWN_PROPERTY,
                format!("Unknown interface {interface} or property {property}."),
            )
        } else {
            Error::new(
                names::SD_BUS_ERROR_UNKNOWN_METHOD,
                format!(
                    "Unknown method {} or interface {}.",
                    m.member().unwrap_or("(null)"),
                    m.interface().unwrap_or("(null)")
                ),
            )
        };
        Err(e)
    }

    fn object_find_and_run(
        &self,
        req: &mut Request<'_, M>,
        m: &Message,
        node: &str,
        require_fallback: bool,
        found_object: &mut bool,
    ) -> BusResult<bool> {
        if !self.nodes.borrow().contains_key(node) {
            return Ok(false);
        }
        let (Some(path), Some(interface), Some(member)) = (m.path(), m.interface(), m.member())
        else {
            return Ok(false);
        };
        let invalid_args = |s: &str| Error::new(names::SD_BUS_ERROR_INVALID_ARGS, s);

        for c in self.vtables(node, require_fallback) {
            if c.interface == interface
                && let Some(v) = c.vtable.find_method(member)
                && self.method_run(req, m, path, &c, v, found_object)?
            {
                return Ok(true);
            }
        }

        match (interface, member) {
            ("org.freedesktop.DBus.Properties", "Get" | "Set") => {
                m.rewind(true)?;
                let Ok((interface, member)) = m.read_args::<(&str, &str)>() else {
                    return Err(invalid_args("Expected interface and member parameters"));
                };
                for c in self.vtables(node, require_fallback) {
                    if c.interface != interface {
                        continue;
                    }
                    if let Some(p) = c.vtable.properties().find(|p| p.member == member)
                        && self.property_get_set(req, m, path, &c, p, found_object)?
                    {
                        return Ok(true);
                    }
                }
            }
            ("org.freedesktop.DBus.Properties", "GetAll") => {
                m.rewind(true)?;
                let Ok(interface) = m.read::<&str>() else {
                    return Err(invalid_args("Expected interface parameter"));
                };
                if self.property_get_all(
                    req,
                    m,
                    path,
                    node,
                    require_fallback,
                    interface,
                    found_object,
                )? {
                    return Ok(true);
                }
            }
            ("org.freedesktop.DBus.Introspectable", "Introspect") => {
                if !m.is_empty() {
                    return Err(invalid_args("Expected no parameters"));
                }
                if let Some(s) = self.introspect_node(req, path, node, require_fallback)? {
                    *found_object = true;
                    m.reply_method_return(&(s,))?;
                    return Ok(true);
                }
            }
            ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
                if !m.is_empty() {
                    return Err(invalid_args("Expected no parameters"));
                }
                // Only on the exact path a manager is registered for.
                if !require_fallback && self.has_object_manager(node) {
                    self.get_managed_objects(req, m, path)?;
                    return Ok(true);
                }
            }
            _ => (),
        }

        if !*found_object {
            *found_object = self.node_exists(req, node, path, require_fallback)?;
        }
        Ok(false)
    }

    fn method_run(
        &self,
        req: &mut Request<'_, M>,
        m: &Message,
        path: &str,
        c: &NodeVtable<M, O>,
        v: &Method<M, O>,
        found_object: &mut bool,
    ) -> BusResult<bool> {
        if v.flags & SD_BUS_VTABLE_SENSITIVE != 0 {
            m.sensitive();
        }
        check_access(m, req.bus, c, v.member, v.flags)?;

        let Some(object) = self.find_object(req, path, c)? else {
            return Ok(false);
        };
        *found_object = true;

        m.rewind(true)?;
        let expected = join_signature(v.args);
        if !m.has_signature(&expected) {
            return Err(Error::new(
                names::SD_BUS_ERROR_INVALID_ARGS,
                format!(
                    "Invalid arguments '{}' to call {}.{}(), expecting '{expected}'.",
                    m.signature(true),
                    c.interface,
                    v.member
                ),
            ));
        }

        m.enforce_reply_signature(join_signature(v.result));
        match v.handler {
            Some(handler) => handler(req.state, &object, m)?,
            None => m.reply_method_return(&())?,
        }
        Ok(true)
    }

    fn property_get_set(
        &self,
        req: &mut Request<'_, M>,
        m: &Message,
        path: &str,
        c: &NodeVtable<M, O>,
        p: &Property<M, O>,
        found_object: &mut bool,
    ) -> BusResult<bool> {
        if p.flags & SD_BUS_VTABLE_SENSITIVE != 0 {
            m.sensitive();
        }
        let Some(object) = self.find_object(req, path, c)? else {
            return Ok(false);
        };
        *found_object = true;

        if m.member() == Some("Get") {
            // Without a check of access: signals tell everybody about changes anyway.
            let mut reply = m.new_method_return()?;
            reply.with_container(SD_BUS_TYPE_VARIANT, p.signature, |reply| {
                (p.get)(req.state, &object, reply)
            })?;
            send_reply(req.bus, m, reply)?;
            return Ok(true);
        }

        let Some(set) = p.set else {
            return Err(Error::new(
                names::SD_BUS_ERROR_PROPERTY_READ_ONLY,
                format!("Property '{}' is not writable.", p.member),
            ));
        };
        let (type_, contents) = m.peek_type()?.unwrap_or((0, None));
        if type_ != SD_BUS_TYPE_VARIANT {
            return Err(Error::new(
                names::SD_BUS_ERROR_INVALID_SIGNATURE,
                format!(
                    "Incorrect signature when setting property '{}', expected 'v', got '{}'.",
                    p.member, type_ as char
                ),
            ));
        }
        let contents = contents.unwrap_or_default();
        if contents != p.signature {
            return Err(Error::new(
                names::SD_BUS_ERROR_INVALID_ARGS,
                format!(
                    "Incorrect parameters for property '{}', expected '{}', got '{contents}'.",
                    p.member, p.signature
                ),
            ));
        }
        m.enter_container(SD_BUS_TYPE_VARIANT, Some(p.signature))?;

        check_access(m, req.bus, c, p.member, p.flags)?;
        set(req.state, &object, m)?;
        m.exit_container()?;
        m.reply_method_return(&())?;
        Ok(true)
    }

    fn append_one_property(
        &self,
        state: &mut M,
        out: &mut Message,
        object: &O,
        p: &Property<M, O>,
    ) -> BusResult {
        out.with_container(SD_BUS_TYPE_DICT_ENTRY, "sv", |out| {
            out.append(p.member)?;
            out.with_container(SD_BUS_TYPE_VARIANT, p.signature, |out| {
                (p.get)(state, object, out)
            })
        })
    }

    fn append_all_properties(
        &self,
        state: &mut M,
        out: &mut Message,
        object: &O,
        vtable: &Vtable<M, O>,
    ) -> BusResult {
        if vtable.flags & SD_BUS_VTABLE_HIDDEN != 0 {
            return Ok(());
        }
        // Signals about new objects do not contain what no signal about a change would.
        let mut skip = SD_BUS_VTABLE_HIDDEN | SD_BUS_VTABLE_PROPERTY_EXPLICIT;
        if out.type_() != MessageType::MethodReturn {
            skip |= SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION;
        }
        for p in vtable.properties().filter(|p| p.flags & skip == 0) {
            if vtable.flags & SD_BUS_VTABLE_SENSITIVE != 0 {
                out.sensitive();
            }
            self.append_one_property(state, out, object, p)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn property_get_all(
        &self,
        req: &mut Request<'_, M>,
        m: &Message,
        path: &str,
        node: &str,
        require_fallback: bool,
        interface: &str,
        found_object: &mut bool,
    ) -> BusResult<bool> {
        let mut found_interface = matches!(
            interface,
            "" | "org.freedesktop.DBus.Properties"
                | "org.freedesktop.DBus.Peer"
                | "org.freedesktop.DBus.Introspectable"
        );

        let mut reply = m.new_method_return()?;
        reply.open_container(SD_BUS_TYPE_ARRAY, "{sv}")?;
        for c in self.vtables(node, require_fallback) {
            let Some(object) = self.find_object(req, path, &c)? else {
                continue;
            };
            *found_object = true;
            if !interface.is_empty() && c.interface != interface {
                continue;
            }
            found_interface = true;
            self.append_all_properties(req.state, &mut reply, &object, c.vtable)?;
        }
        if !*found_object {
            return Ok(false);
        }
        if !found_interface {
            return Err(Error::new(
                names::SD_BUS_ERROR_UNKNOWN_INTERFACE,
                format!("Unknown interface '{interface}'."),
            ));
        }
        reply.close_container()?;
        send_reply(req.bus, m, reply)?;
        Ok(true)
    }

    fn introspect_node(
        &self,
        req: &mut Request<'_, M>,
        path: &str,
        node: &str,
        require_fallback: bool,
    ) -> BusResult<Option<String>> {
        let mut children = IndexSet::new();
        self.add_subtree(req, path, node, false, &mut children)?;

        let mut intro = Introspect::new(req.bus.is_trusted());
        intro.write_default_interfaces(!require_fallback && self.has_object_manager(node));

        let mut empty = children.is_empty();
        for c in self.vtables(node, require_fallback) {
            if self.find_object(req, path, &c)?.is_none() {
                continue;
            }
            empty = false;
            if c.vtable.flags & SD_BUS_VTABLE_HIDDEN == 0 {
                intro.write_interface(&c.interface, c.vtable);
            }
        }
        if empty && !self.node_exists(req, node, path, require_fallback)? {
            return Ok(None);
        }

        intro.write_child_nodes(children.iter().map(String::as_str), path);
        Ok(Some(intro.finish()))
    }

    /// `introspect_path()`: the introspection data of an object as a client would get it, `None` if
    /// there is no such object.
    pub fn introspect_path(
        &self,
        state: &mut M,
        bus: &Bus,
        path: &str,
    ) -> BusResult<Option<String>> {
        let mut req = Request {
            state,
            bus,
            message: None,
        };
        let prefixes =
            std::iter::once((path, false)).chain(object_path_prefixes(path).map(|p| (p, true)));
        for (node, require_fallback) in prefixes {
            if self.nodes.borrow().contains_key(node)
                && let Some(s) = self.introspect_node(&mut req, path, node, require_fallback)?
            {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    // ObjectManager

    fn serialize_path(
        &self,
        req: &mut Request<'_, M>,
        reply: &mut Message,
        node: &str,
        path: &str,
        require_fallback: bool,
        found_object_manager: &mut bool,
    ) -> BusResult {
        if !require_fallback && self.has_object_manager(node) {
            *found_object_manager = true;
        }

        let mut found_something = false;
        let mut previous_interface: Option<String> = None;
        for c in self.vtables(node, require_fallback) {
            let Some(object) = self.find_object(req, path, &c)? else {
                continue;
            };

            if !found_something {
                reply.open_container(SD_BUS_TYPE_DICT_ENTRY, "oa{sa{sv}}")?;
                reply.append(&ObjectPath::new(path))?;
                reply.open_container(SD_BUS_TYPE_ARRAY, "{sa{sv}}")?;
                append_builtin_interfaces(reply, *found_object_manager)?;
                found_something = true;
            }

            if previous_interface.as_deref() != Some(c.interface.as_str()) {
                if previous_interface.is_some() {
                    close_interface(reply)?;
                }
                open_interface(reply, &c.interface)?;
            }
            self.append_all_properties(req.state, reply, &object, c.vtable)?;
            previous_interface = Some(c.interface.clone());
        }

        if previous_interface.is_some() {
            close_interface(reply)?;
        }
        if found_something {
            reply.close_container()?;
            reply.close_container()?;
        }
        Ok(())
    }

    fn get_managed_objects(&self, req: &mut Request<'_, M>, m: &Message, path: &str) -> BusResult {
        let mut set = IndexSet::new();
        self.add_subtree(req, path, path, true, &mut set)?;

        let mut reply = m.new_method_return()?;
        reply.open_container(SD_BUS_TYPE_ARRAY, "{oa{sa{sv}}}")?;
        for p in &set {
            let mut found_object_manager = false;
            self.serialize_path(req, &mut reply, p, p, false, &mut found_object_manager)?;
            for prefix in object_path_prefixes(p) {
                self.serialize_path(req, &mut reply, prefix, p, true, &mut found_object_manager)?;
            }
        }
        reply.close_container()?;
        send_reply(req.bus, m, reply)?;
        Ok(())
    }

    /// The object manager that is responsible for `path`: its own or the nearest above it.
    fn find_object_manager(&self, path: &str) -> Result<String> {
        std::iter::once(path)
            .chain(object_path_prefixes(path))
            .find(|p| self.has_object_manager(p))
            .map(Into::into)
            .ok_or(Errno::ESRCH)
    }

    // Signals

    fn signal_request<'a>(state: &'a mut M, bus: &'a Bus, path: &str) -> Result<Request<'a, M>> {
        if !object_path_is_valid(path) {
            return Err(Errno::EINVAL);
        }
        if !bus.is_open() {
            return Err(Errno::ENOTCONN);
        }
        Ok(Request {
            state,
            bus,
            message: None,
        })
    }

    /// `sd_bus_emit_properties_changed_strv()`: announces that these properties changed, or all that
    /// can be announced with `None`. ENOENT if there is no such object or property, EDOM if changes of
    /// a property are not to be announced.
    pub fn emit_properties_changed(
        &self,
        state: &mut M,
        bus: &Bus,
        path: &str,
        interface: &str,
        names: Option<&[&str]>,
    ) -> BusResult {
        if !interface_name_is_valid(interface)
            || names.is_some_and(|n| n.iter().any(|n| !member_name_is_valid(n)))
        {
            return Err(Errno::EINVAL.into());
        }
        let mut req = Self::signal_request(state, bus, path)?;
        if names.is_some_and(<[_]>::is_empty) {
            return Ok(());
        }

        let mut found_interface = false;
        let prefixes =
            std::iter::once((path, false)).chain(object_path_prefixes(path).map(|p| (p, true)));
        for (node, require_fallback) in prefixes {
            if self.emit_properties_changed_on_interface(
                &mut req,
                node,
                path,
                interface,
                require_fallback,
                &mut found_interface,
                names,
            )? {
                return Ok(());
            }
        }
        if !found_interface {
            return Err(Errno::ENOENT.into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_properties_changed_on_interface(
        &self,
        req: &mut Request<'_, M>,
        node: &str,
        path: &str,
        interface: &str,
        require_fallback: bool,
        found_interface: &mut bool,
        names: Option<&[&str]>,
    ) -> BusResult<bool> {
        let mut vtables = self.vtables(node, require_fallback);
        vtables.retain(|c| c.interface == interface);

        let mut m =
            req.bus
                .new_signal(path, "org.freedesktop.DBus.Properties", "PropertiesChanged")?;
        m.append(interface)?;
        m.open_container(SD_BUS_TYPE_ARRAY, "{sv}")?;

        const EMITS: u64 =
            SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION;
        let mut has_changing = false;
        let mut invalidated = Vec::new();
        for c in &vtables {
            let Some(object) = self.find_object(req, path, c)? else {
                continue;
            };
            *found_interface = true;

            let mut selected = Vec::new();
            if let Some(names) = names {
                for name in names {
                    // If the interface has several tables, another one may know it.
                    let known = vtables
                        .iter()
                        .any(|c| c.vtable.properties().any(|p| p.member == *name));
                    if !known {
                        return Err(Errno::ENOENT.into());
                    }
                    selected.extend(c.vtable.properties().filter(|p| p.member == *name));
                }
                if selected
                    .iter()
                    .any(|p| p.flags & EMITS == 0 || p.flags & SD_BUS_VTABLE_HIDDEN != 0)
                {
                    return Err(Errno::EDOM.into());
                }
            } else {
                selected.extend(
                    c.vtable
                        .properties()
                        .filter(|p| p.flags & EMITS != 0 && p.flags & SD_BUS_VTABLE_HIDDEN == 0),
                );
            }

            for p in selected {
                if p.flags & SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION != 0 {
                    invalidated.push(p.member);
                } else {
                    has_changing = true;
                    self.append_one_property(req.state, &mut m, &object, p)?;
                }
            }
        }
        if invalidated.is_empty() && !has_changing {
            return Ok(false);
        }

        m.close_container()?;
        m.append(&invalidated)?;
        req.bus.send(m)?;
        Ok(true)
    }

    /// The tables of all interfaces of an object. Those registered nearer to it override those of the
    /// same interface further up.
    fn object_interfaces(
        &self,
        req: &mut Request<'_, M>,
        path: &str,
    ) -> BusResult<Vec<(String, ObjectTables<M, O>)>> {
        let mut interfaces: Vec<(String, Vec<_>)> = Vec::new();
        let prefixes =
            std::iter::once((path, false)).chain(object_path_prefixes(path).map(|p| (p, true)));
        for (node, require_fallback) in prefixes {
            let handled = interfaces.len();
            for c in self.vtables(node, require_fallback) {
                if interfaces[..handled].iter().any(|(i, _)| *i == c.interface) {
                    continue;
                }
                let Some(object) = self.find_object(req, path, &c)? else {
                    continue;
                };
                match interfaces.last_mut() {
                    Some((i, l)) if *i == c.interface => l.push((object, c)),
                    _ => interfaces.push((c.interface.clone(), vec![(object, c)])),
                }
            }
        }
        Ok(interfaces)
    }

    fn object_manager_signal(&self, bus: &Bus, path: &str, member: &str) -> Result<Message> {
        let mut m = bus.new_signal(
            &self.find_object_manager(path)?,
            "org.freedesktop.DBus.ObjectManager",
            member,
        )?;
        m.append(&ObjectPath::new(path))?;
        Ok(m)
    }

    /// `sd_bus_emit_object_added()`: announces an object with all its interfaces. ESRCH if no object
    /// manager is responsible for it.
    pub fn emit_object_added(&self, state: &mut M, bus: &Bus, path: &str) -> BusResult {
        let mut req = Self::signal_request(state, bus, path)?;
        let mut m = self.object_manager_signal(bus, path, "InterfacesAdded")?;

        let interfaces = self.object_interfaces(&mut req, path)?;
        m.open_container(SD_BUS_TYPE_ARRAY, "{sa{sv}}")?;
        append_builtin_interfaces(&mut m, self.has_object_manager(path))?;
        for (interface, tables) in &interfaces {
            open_interface(&mut m, interface)?;
            for (object, c) in tables {
                self.append_all_properties(req.state, &mut m, object, c.vtable)?;
            }
            close_interface(&mut m)?;
        }
        m.close_container()?;
        bus.send(m)?;
        Ok(())
    }

    /// `sd_bus_emit_object_removed()`: has to be called while the object can still be found.
    pub fn emit_object_removed(&self, state: &mut M, bus: &Bus, path: &str) -> BusResult {
        let mut req = Self::signal_request(state, bus, path)?;
        let mut m = self.object_manager_signal(bus, path, "InterfacesRemoved")?;

        let mut l = BUILTIN_INTERFACES.to_vec();
        if self.has_object_manager(path) {
            l.push("org.freedesktop.DBus.ObjectManager");
        }
        let interfaces = self.object_interfaces(&mut req, path)?;
        l.extend(interfaces.iter().map(|(i, _)| i.as_str()));
        m.append(&l)?;
        bus.send(m)?;
        Ok(())
    }

    /// `sd_bus_emit_interfaces_added_strv()`: announces that the object has these interfaces now.
    /// ENOENT if it does not.
    pub fn emit_interfaces_added(
        &self,
        state: &mut M,
        bus: &Bus,
        path: &str,
        interfaces: &[&str],
    ) -> BusResult {
        let mut req = Self::signal_request(state, bus, path)?;
        if interfaces.is_empty() {
            return Ok(());
        }
        if interfaces.iter().any(|i| !interface_name_is_valid(i)) {
            return Err(Errno::EINVAL.into());
        }
        let mut m = self.object_manager_signal(bus, path, "InterfacesAdded")?;

        let all = self.object_interfaces(&mut req, path)?;
        m.open_container(SD_BUS_TYPE_ARRAY, "{sa{sv}}")?;
        for interface in interfaces {
            let (_, tables) = all
                .iter()
                .find(|(i, _)| i == interface)
                .ok_or(Errno::ENOENT)?;
            open_interface(&mut m, interface)?;
            for (object, c) in tables {
                self.append_all_properties(req.state, &mut m, object, c.vtable)?;
            }
            close_interface(&mut m)?;
        }
        m.close_container()?;
        bus.send(m)?;
        Ok(())
    }

    /// `sd_bus_emit_interfaces_removed_strv()`
    pub fn emit_interfaces_removed(&self, bus: &Bus, path: &str, interfaces: &[&str]) -> BusResult {
        if !object_path_is_valid(path) {
            return Err(Errno::EINVAL.into());
        }
        if !bus.is_open() {
            return Err(Errno::ENOTCONN.into());
        }
        if interfaces.is_empty() {
            return Ok(());
        }
        let mut m = self.object_manager_signal(bus, path, "InterfacesRemoved")?;
        m.append(interfaces)?;
        bus.send(m)?;
        Ok(())
    }
}

const BUILTIN_INTERFACES: [&str; 3] = [
    "org.freedesktop.DBus.Peer",
    "org.freedesktop.DBus.Introspectable",
    "org.freedesktop.DBus.Properties",
];

fn open_interface(m: &mut Message, interface: &str) -> Result {
    m.open_container(SD_BUS_TYPE_DICT_ENTRY, "sa{sv}")?;
    m.append(interface)?;
    m.open_container(SD_BUS_TYPE_ARRAY, "{sv}")
}

fn close_interface(m: &mut Message) -> Result {
    m.close_container()?;
    m.close_container()
}

fn append_builtin_interfaces(m: &mut Message, object_manager: bool) -> Result {
    let object_manager = object_manager.then_some("org.freedesktop.DBus.ObjectManager");
    for i in BUILTIN_INTERFACES.into_iter().chain(object_manager) {
        open_interface(m, i)?;
        close_interface(m)?;
    }
    Ok(())
}

fn send_reply(bus: &Bus, call: &Message, reply: Message) -> Result {
    if call.expect_reply() {
        bus.send(reply)?;
    }
    Ok(())
}

fn check_access<M, O>(
    m: &Message,
    bus: &Bus,
    c: &NodeVtable<M, O>,
    member: &str,
    flags: u64,
) -> BusResult {
    if bus.is_trusted() || flags & SD_BUS_VTABLE_UNPRIVILEGED != 0 {
        return Ok(());
    }
    let cap = flags_capability(flags)
        .or_else(|| flags_capability(c.vtable.flags))
        .unwrap_or(CAP_SYS_ADMIN);
    if m.query_sender_privilege(Some(cap))? {
        return Ok(());
    }
    Err(Error::new(
        names::SD_BUS_ERROR_ACCESS_DENIED,
        format!("Access to {}.{member}() not permitted.", c.interface),
    ))
}
