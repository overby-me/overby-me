//! `bus-match.c`: the matches of a bus as a tree, so that a message is not compared with each of them.
//!
//! ```text
//! A: type=signal,sender=foo,interface=bar      Root
//! B: type=signal,member=test                   ` MessageType
//! C: type=signal                                 ` Value: signal
//!                                                  + Sender
//!                                                  | ` Value: foo
//!                                                  |   ` Interface
//!                                                  |     ` Value: bar
//!                                                  |       ` Leaf: A
//!                                                  + Member
//!                                                  | ` Value: test
//!                                                  |   ` Leaf: B
//!                                                  ` Leaf: C
//! ```

use std::collections::HashMap;
use std::ffi::{c_char, c_int};
use std::ptr;

use super::creds::SD_BUS_CREDS_WELL_KNOWN_NAMES;
use super::internal::*;
use super::message::{bus_message_get_arg, bus_message_get_arg_strv, sd_bus_message_rewind};
use super::slot::{sd_bus_slot_ref, sd_bus_slot_unref};
use super::types::*;
use super::util::*;

use BusMatchNodeType as T;

impl BusMatchNode {
    pub(super) fn new(type_: T, parent: *mut Self) -> Self {
        Self {
            type_,
            parent,
            next: ptr::null_mut(),
            prev: ptr::null_mut(),
            child: ptr::null_mut(),
            str: ptr::null_mut(),
            u8: 0,
            callback: ptr::null_mut(),
            children: HashMap::new(),
        }
    }
}

const fn can_hash(t: T) -> bool {
    matches!(
        t,
        T::MessageType
            | T::Destination
            | T::Interface
            | T::Member
            | T::Path
            | T::Arg(_)
            | T::ArgHas(_)
    )
}

/// The key of a value in the table of its parent.
unsafe fn key_of(s: *const c_char, type_: u8) -> MatchValue {
    if s.is_null() {
        MatchValue::Type(type_)
    } else {
        MatchValue::String(boxed(s))
    }
}

unsafe fn prepend_child(parent: *mut BusMatchNode, node: *mut BusMatchNode) {
    list_prepend!(next, prev, (*parent).child, node);
}

/// It has no children.
unsafe fn bus_match_node_free(node: *mut BusMatchNode) {
    let parent = (*node).parent;
    if !(*parent).child.is_null() {
        list_remove!(next, prev, (*parent).child, node);
    }
    if (*node).type_ == T::Value {
        if can_hash((*parent).type_) {
            (*parent).children.remove(&key_of((*node).str, (*node).u8));
        }
        free((*node).str);
    }
    drop(Box::from_raw(node));
}

/// Whether to go on with the parent.
unsafe fn bus_match_node_maybe_free(node: *mut BusMatchNode) -> bool {
    if (*node).type_ == T::Root || !(*node).child.is_null() {
        return false;
    }
    if (*node).children.is_empty() {
        bus_match_node_free(node);
    }
    true
}

/// Whether the message has this value, for the types that do not just compare strings.
unsafe fn value_node_test(
    node: *mut BusMatchNode,
    parent_type: T,
    value: *const c_char,
    m: *mut sd_bus_message,
) -> bool {
    let s = (*node).str;
    match parent_type {
        T::Sender => {
            if streq_ptr(s, value) {
                return true;
            }
            if (*m).creds.mask & SD_BUS_CREDS_WELL_KNOWN_NAMES != 0 {
                return strv_iter((*m).creds.well_known_names).any(|name| streq(s, name));
            }
            // Nobody says which names a sender has. If this is one of a service, trust that the bus only sends what was asked for.
            *s as u8 != b':' && !value.is_null() && *value as u8 == b':'
        }
        T::PathNamespace => path_simple_pattern(s, value),
        T::ArgNamespace(_) => !value.is_null() && namespace_simple_pattern(s, value),
        T::ArgPath(_) => !value.is_null() && path_complex_pattern(s, value),
        _ => false,
    }
}

/// Calls whoever asked for a message like this. Stops if a callback returns something else than 0, and if one changes the matches, in which
/// case the caller has to start again: each one is only called once in an iteration.
pub(super) unsafe fn bus_match_run(
    bus: *mut sd_bus,
    mut node: *mut BusMatchNode,
    m: *mut sd_bus_message,
) -> c_int {
    // Where C calls itself for the next sibling this goes on.
    while !node.is_null() && !(*bus).match_callbacks_modified {
        let r = match (*node).type_ {
            // They have no siblings, or the caller takes care of them.
            T::Root | T::Value => return bus_match_run(bus, (*node).child, m),
            T::Leaf => run_leaf(bus, (*node).callback, m),
            _ => run_compare(bus, node, m),
        };
        if r != 0 {
            return r;
        }
        if (*bus).match_callbacks_modified {
            return 0;
        }
        node = (*node).next;
    }
    0
}

unsafe fn run_leaf(bus: *mut sd_bus, slot: *mut sd_bus_slot, m: *mut sd_bus_message) -> c_int {
    let c = &raw mut (*slot).match_callback;
    if !(*c).install_slot.is_null()
        || (*m).read_counter <= (*c).after
        || (*c).last_iteration == (*bus).iteration_counter
    {
        return 0;
    }
    (*c).last_iteration = (*bus).iteration_counter;
    check!(sd_bus_message_rewind(m, 1));
    let Some(callback) = (*c).callback else {
        return 0;
    };

    let mut error = ErrorBuf::new();
    (*bus).current_slot = sd_bus_slot_ref(slot);
    (*bus).current_handler = Some(callback);
    (*bus).current_userdata = (*slot).userdata;
    let r = callback(m, (*slot).userdata, error.out());
    (*bus).current_userdata = ptr::null_mut();
    (*bus).current_handler = None;
    (*bus).current_slot = sd_bus_slot_unref(slot);
    bus_maybe_reply_error(m, r, error.out())
}

unsafe fn run_compare(bus: *mut sd_bus, node: *mut BusMatchNode, m: *mut sd_bus_message) -> c_int {
    let arg = |i: u8| bus_message_get_arg(m, i.into()).unwrap_or(ptr::null());
    let type_ = (*node).type_;
    let value = match type_ {
        T::Sender => (*m).sender,
        T::Destination => (*m).destination,
        T::Interface => (*m).interface,
        T::Member => (*m).member,
        T::Path | T::PathNamespace => (*m).path,
        T::Arg(i) | T::ArgPath(i) | T::ArgNamespace(i) => arg(i),
        _ => ptr::null(),
    };

    if let T::ArgHas(i) = type_ {
        let mut l = Owned::NULL;
        bus_message_get_arg_strv(m, i.into(), l.out());
        for s in strv_iter(l.0) {
            if let Some(found) = (*node).children.get(&key_of(s, 0)).copied() {
                let r = bus_match_run(bus, found, m);
                if r != 0 || (*bus).match_callbacks_modified {
                    return r;
                }
            }
        }
        return 0;
    }

    if can_hash(type_) {
        if value.is_null() && type_ != T::MessageType {
            return 0;
        }
        let found = (*node)
            .children
            .get(&key_of(value, (*(*m).header).type_))
            .copied();
        return found.map_or(0, |found| bus_match_run(bus, found, m));
    }

    let mut c = (*node).child;
    while !c.is_null() {
        if value_node_test(c, type_, value, m) {
            let r = bus_match_run(bus, c, m);
            if r != 0 || (*bus).match_callbacks_modified {
                return r;
            }
        }
        c = (*c).next;
    }
    0
}

/// The node for this value below `where_`, which is made if there is none.
unsafe fn bus_match_add_compare_value(
    where_: *mut BusMatchNode,
    component: &BusMatchComponent,
) -> *mut BusMatchNode {
    let t = component.type_;
    let mut c = (*where_).child;
    while !c.is_null() && (*c).type_ != t {
        c = (*c).next;
    }
    if c.is_null() {
        c = Box::into_raw(Box::new(BusMatchNode::new(t, where_)));
        prepend_child(where_, c);
    }

    let key = key_of(component.value_str.0, component.value_u8);
    if can_hash(t) {
        if let Some(n) = (*c).children.get(&key) {
            return *n;
        }
    } else {
        let mut n = (*c).child;
        while !n.is_null() {
            if streq((*n).str, component.value_str.0) {
                return n;
            }
            n = (*n).next;
        }
    }

    let n = Box::into_raw(Box::new(BusMatchNode::new(T::Value, c)));
    (*n).u8 = component.value_u8;
    (*n).str = strdup(component.value_str.0);
    if can_hash(t) {
        (*c).children.insert(key, n);
    } else {
        prepend_child(c, n);
    }
    n
}

pub(super) unsafe fn bus_match_add(
    root: *mut BusMatchNode,
    components: &[BusMatchComponent],
    slot: *mut sd_bus_slot,
) {
    let mut node = root;
    for component in components {
        node = bus_match_add_compare_value(node, component);
    }
    let leaf = Box::into_raw(Box::new(BusMatchNode::new(T::Leaf, node)));
    (*leaf).callback = slot;
    (*slot).match_callback.match_node = leaf;
    prepend_child(node, leaf);
}

pub(super) unsafe fn bus_match_remove(slot: *mut sd_bus_slot) {
    let node = (*slot).match_callback.match_node;
    if node.is_null() {
        return;
    }
    (*slot).match_callback.match_node = ptr::null_mut();
    let mut parent = (*node).parent;
    bus_match_node_free(node);
    while !parent.is_null() {
        let node = parent;
        parent = (*node).parent;
        if !bus_match_node_maybe_free(node) {
            break;
        }
    }
}

fn node_type_from_string(k: &[u8]) -> Option<T> {
    Some(match k {
        b"type" => T::MessageType,
        b"sender" => T::Sender,
        b"destination" => T::Destination,
        b"interface" => T::Interface,
        b"member" => T::Member,
        b"path" => T::Path,
        b"path_namespace" => T::PathNamespace,
        _ => {
            let rest = k.strip_prefix(b"arg")?;
            let digits = rest.iter().take(2).take_while(|c| c.is_ascii_digit());
            let (n, i) = digits.fold((0, 0), |(n, i), c| (n + 1, i * 10 + c - b'0'));
            // Two digits do not begin with 0, and there are 64 arguments.
            if n == 0 || n == 2 && i < 10 || i > 63 {
                return None;
            }
            match &rest[n..] {
                b"" => T::Arg(i),
                b"path" => T::ArgPath(i),
                b"namespace" => T::ArgNamespace(i),
                b"has" => T::ArgHas(i),
                _ => return None,
            }
        }
    })
}

/// The value at the begin of `s`, unescaped, and what comes after it.
fn parse_value(s: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let (end, mut rest) = match s.strip_prefix(b"'") {
        Some(rest) => (b'\'', rest),
        None => (b',', s),
    };
    let mut value = Vec::new();
    let mut escaped = false;
    loop {
        let Some((c, after)) = rest.split_first() else {
            // Only a value in quotes has to have an end.
            return (end == b',').then_some((value, rest));
        };
        match c {
            b'\\' if !escaped => escaped = true,
            c if !escaped && *c == end => {
                return Some((value, if end == b'\'' { after } else { rest }));
            }
            c => {
                value.push(*c);
                escaped = false;
            }
        }
        rest = after;
    }
}

/// Always in the same order, so that equal parts of matches have the same place in the tree.
pub(super) fn bus_match_parse(rule: &[u8]) -> Result<Vec<BusMatchComponent>, c_int> {
    let mut components = Vec::new();
    let mut rest = rule;
    while !rest.is_empty() {
        // Avahi has whitespace in its rules.
        let spaces = rest.iter().take_while(|c| **c == b' ').count();
        rest = &rest[spaces..];
        let eq = rest.iter().position(|c| *c == b'=').ok_or(-EINVAL)?;
        let type_ = node_type_from_string(&rest[..eq]).ok_or(-EINVAL)?;
        let (value, after) = parse_value(&rest[eq + 1..]).ok_or(-EINVAL)?;
        let mut component = BusMatchComponent {
            type_,
            value_u8: 0,
            value_str: Owned::NULL,
        };
        if type_ == T::MessageType {
            component.value_u8 = bus_message_type_from_string(&value).ok_or(-EINVAL)?;
        } else {
            component.value_str.0 = to_c(value);
            if component.value_str.0.is_null() {
                return Err(-ENOMEM);
            }
        }
        components.push(component);
        rest = match after.split_first() {
            None => break,
            Some((b',', rest)) => rest,
            Some(_) => return Err(-EINVAL),
        };
    }
    components.sort_by_key(|c| c.type_);
    if components.windows(2).any(|c| c[0].type_ == c[1].type_) {
        return Err(-EINVAL);
    }
    Ok(components)
}

/// Whether nobody but this library can send such messages, or only the bus itself.
pub(super) unsafe fn bus_match_get_scope(components: &[BusMatchComponent]) -> BusMatchScope {
    let has = |type_, value| {
        components
            .iter()
            .any(|c| c.type_ == type_ && is(c.value_str.0, value))
    };
    if has(T::Sender, c"org.freedesktop.DBus.Local")
        || has(T::Interface, c"org.freedesktop.DBus.Local")
        || has(T::Path, c"/org/freedesktop/DBus/Local")
    {
        BusMatchScope::Local
    } else if has(T::Sender, c"org.freedesktop.DBus") {
        BusMatchScope::Driver
    } else {
        BusMatchScope::Generic
    }
}
