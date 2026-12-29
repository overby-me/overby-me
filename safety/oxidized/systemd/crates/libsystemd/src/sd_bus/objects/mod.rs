//! `bus-objects.c`: the objects of a program. [`dispatch`] handles calls to them, [`emit`] sends signals about them.
//!
//! Everything that is registered for a path is a slot in one of the lists of the node of this path. A callback may add and remove slots,
//! and with them nodes. Then `nodes_modified` is set, and whoever goes through a list has to stop at once and start over.

mod dispatch;
mod emit;

pub(super) use dispatch::bus_process_object;
pub use emit::*;

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;

use super::bus::*;
use super::error::{sd_bus_error_get_errno, sd_bus_error_is_set};
use super::internal::*;
use super::message::*;
use super::process::sd_bus_send;
use super::signature::*;
use super::slot::*;
use super::types::*;
use super::util::*;

const ELEMENT_SIZE_221: usize = size_of::<u64>() + size_of::<VtableProperty>();
/// From here on there are names of arguments, and the first element says what else the elements have.
const ELEMENT_SIZE_242: usize = size_of::<sd_bus_vtable>();

/// A reference to this in a vtable makes the linker look for a library that knows the format.
#[unsafe(no_mangle)]
pub static sd_bus_object_vtable_format: c_uint = 242;

/// All elements but the first and the last. They are as long as the first one says.
pub(super) unsafe fn vtable_elements(
    vtable: *const sd_bus_vtable,
) -> impl Iterator<Item = *const sd_bus_vtable> {
    let size = (*vtable).x.start.element_size;
    let mut v = vtable;
    std::iter::from_fn(move || {
        // SAFETY: there is one that says that it is the last.
        unsafe {
            v = v.byte_add(size);
            (sd_bus_vtable::type_(v) != SD_BUS_VTABLE_END).then_some(v)
        }
    })
}

pub(super) unsafe fn bus_vtable_has_names(vtable: *const sd_bus_vtable) -> bool {
    let start = (*vtable).x.start;
    start.element_size >= ELEMENT_SIZE_242
        && !start.vtable_format_reference.is_null()
        && start.features & SD_BUS_VTABLE_PARAM_NAMES != 0
}

unsafe fn find_node(bus: *mut sd_bus, path: *const c_char) -> *mut BusNode {
    let nodes = &(*bus).nodes;
    nodes
        .get(CStr::from_ptr(path))
        .copied()
        .unwrap_or(ptr::null_mut())
}

/// The node of a path, which is made if there is none, with all its parents.
unsafe fn bus_node_allocate(bus: *mut sd_bus, path: *const c_char) -> *mut BusNode {
    let n = find_node(bus, path);
    if !n.is_null() {
        return n;
    }
    let parent = match object_path_prefixes(path).next() {
        Some(parent) => bus_node_allocate(bus, parent.as_ptr()),
        None => ptr::null_mut(),
    };
    let n = Box::into_raw(Box::new(BusNode {
        path: strdup(path),
        parent,
        child: ptr::null_mut(),
        siblings_next: ptr::null_mut(),
        siblings_prev: ptr::null_mut(),
        callbacks: ptr::null_mut(),
        vtables: ptr::null_mut(),
        enumerators: ptr::null_mut(),
        object_managers: ptr::null_mut(),
    }));
    (*bus).nodes.insert(boxed(path), n);
    if !parent.is_null() {
        list_prepend!(siblings_next, siblings_prev, (*parent).child, n);
    }
    n
}

/// Frees the node if nothing is left of it, and then maybe its parents.
pub(super) unsafe fn bus_node_gc(b: *mut sd_bus, n: *mut BusNode) {
    if n.is_null()
        || !(*n).child.is_null()
        || !(*n).callbacks.is_null()
        || !(*n).vtables.is_null()
        || !(*n).enumerators.is_null()
        || !(*n).object_managers.is_null()
    {
        return;
    }
    (*b).nodes.remove(CStr::from_ptr((*n).path));
    let parent = (*n).parent;
    if !parent.is_null() {
        list_remove!(siblings_next, siblings_prev, (*parent).child, n);
    }
    free((*n).path);
    drop(Box::from_raw(n));
    bus_node_gc(b, parent);
}

/// The userdata of a vtable for a path: a fallback has a callback that finds it. 0 if there is no such object.
unsafe fn node_vtable_get_userdata(
    bus: *mut sd_bus,
    path: *const c_char,
    slot: *mut sd_bus_slot,
    userdata: &mut *mut c_void,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let u = (*slot).userdata;
    let Some(find) = (*slot).node_callback.find else {
        *userdata = u;
        return 1;
    };
    let mut found = ptr::null_mut();
    (*bus).current_slot = sd_bus_slot_ref(slot);
    (*bus).current_userdata = u;
    let r = find(
        bus,
        path,
        (*slot).node_callback.interface,
        u,
        &raw mut found,
        reterr_error,
    );
    (*bus).current_userdata = ptr::null_mut();
    (*bus).current_slot = sd_bus_slot_unref(slot);
    check!(error_of_callback(r, reterr_error));
    if r == 0 {
        return 0;
    }
    *userdata = found;
    1
}

/// A callback may return an error, or set one, or both.
unsafe fn error_of_callback(r: c_int, error: *mut sd_bus_error) -> c_int {
    if r >= 0 && sd_bus_error_is_set(error) != 0 {
        return -sd_bus_error_get_errno(error);
    }
    r
}

/// Where the element of a vtable has its data. NULL is not a place to add an offset to.
unsafe fn convert_userdata(v: *const sd_bus_vtable, u: *mut c_void, offset: usize) -> *mut c_void {
    if u.is_null() || sd_bus_vtable::flags(v) & SD_BUS_VTABLE_ABSOLUTE_OFFSET != 0 {
        ptr::with_exposed_provenance_mut(offset)
    } else {
        u.wrapping_byte_add(offset)
    }
}

/// The value of a property at the end of a message.
unsafe fn invoke_property_get(
    bus: *mut sd_bus,
    slot: *mut sd_bus_slot,
    v: *const sd_bus_vtable,
    path: *const c_char,
    reply: *mut sd_bus_message,
    userdata: *mut c_void,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let property = (*v).x.property;
    if let Some(get) = property.get {
        let interface = (*slot).node_callback.interface;
        (*bus).current_slot = sd_bus_slot_ref(slot);
        (*bus).current_userdata = userdata;
        let r = get(
            bus,
            path,
            interface,
            property.member,
            reply,
            userdata,
            reterr_error,
        );
        (*bus).current_userdata = ptr::null_mut();
        (*bus).current_slot = sd_bus_slot_unref(slot);
        return error_of_callback(r, reterr_error);
    }

    // Without a callback the value itself is there.
    if is(property.signature, c"as") {
        return sd_bus_message_append_strv(reply, *userdata.cast::<*mut *mut c_char>());
    }
    let type_ = *property.signature;
    let p = match type_ as u8 {
        SD_BUS_TYPE_STRING | SD_BUS_TYPE_SIGNATURE => {
            strempty(*userdata.cast::<*const c_char>()).cast()
        }
        SD_BUS_TYPE_OBJECT_PATH => (*userdata.cast::<*const c_char>()).cast(),
        _ => userdata.cast_const(),
    };
    sd_bus_message_append_basic(reply, type_, p)
}

/// An entry of a dictionary with the name and the value of a property.
unsafe fn vtable_append_one_property(
    bus: *mut sd_bus,
    reply: *mut sd_bus_message,
    path: *const c_char,
    slot: *mut sd_bus_slot,
    v: *const sd_bus_vtable,
    userdata: *mut c_void,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    if sd_bus_vtable::flags((*slot).node_callback.vtable) & SD_BUS_VTABLE_SENSITIVE != 0 {
        check!(sd_bus_message_sensitive(reply));
    }
    let property = (*v).x.property;
    check!(open_container(reply, SD_BUS_TYPE_DICT_ENTRY, c"sv"));
    check!(sd_bus_message_append(reply, c"s".as_ptr(), property.member));
    check!(sd_bus_message_open_container(
        reply,
        SD_BUS_TYPE_VARIANT as c_char,
        property.signature
    ));
    let u = convert_userdata(v, userdata, property.offset);
    check!(invoke_property_get(
        bus,
        slot,
        v,
        path,
        reply,
        u,
        reterr_error
    ));
    if (*bus).nodes_modified {
        return 0;
    }
    check!(sd_bus_message_close_container(reply));
    check!(sd_bus_message_close_container(reply));
    0
}

unsafe fn is_property(v: *const sd_bus_vtable) -> bool {
    matches!(
        sd_bus_vtable::type_(v),
        SD_BUS_VTABLE_PROPERTY | SD_BUS_VTABLE_WRITABLE_PROPERTY
    )
}

unsafe fn vtable_append_all_properties(
    bus: *mut sd_bus,
    reply: *mut sd_bus_message,
    path: *const c_char,
    slot: *mut sd_bus_slot,
    userdata: *mut c_void,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let vtable = (*slot).node_callback.vtable;
    if sd_bus_vtable::flags(vtable) & SD_BUS_VTABLE_HIDDEN != 0 {
        return 1;
    }
    // Some only come if somebody asks for them by name, and some are not in signals, where the other properties are.
    let mut hidden = SD_BUS_VTABLE_HIDDEN | SD_BUS_VTABLE_PROPERTY_EXPLICIT;
    if (*(*reply).header).type_ != SD_BUS_MESSAGE_METHOD_RETURN {
        hidden |= SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION;
    }
    for v in vtable_elements(vtable) {
        if !is_property(v) || sd_bus_vtable::flags(v) & hidden != 0 {
            continue;
        }
        check!(vtable_append_one_property(
            bus,
            reply,
            path,
            slot,
            v,
            userdata,
            reterr_error
        ));
        if (*bus).nodes_modified {
            return 0;
        }
    }
    1
}

unsafe fn open_container(m: *mut sd_bus_message, type_: u8, contents: &CStr) -> c_int {
    sd_bus_message_open_container(m, type_ as c_char, contents.as_ptr())
}

const PEER: &CStr = c"org.freedesktop.DBus.Peer";
const INTROSPECTABLE: &CStr = c"org.freedesktop.DBus.Introspectable";
const PROPERTIES: &CStr = c"org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &CStr = c"org.freedesktop.DBus.ObjectManager";

/// The interfaces that every object has. Their properties are none.
unsafe fn append_builtin_interfaces(m: *mut sd_bus_message, object_manager: bool) -> c_int {
    let interfaces = [PEER, INTROSPECTABLE, PROPERTIES, OBJECT_MANAGER];
    let n = if object_manager { 4 } else { 3 };
    for interface in &interfaces[..n] {
        check!(sd_bus_message_append(
            m,
            c"{sa{sv}}".as_ptr(),
            interface.as_ptr(),
            0
        ));
    }
    0
}

/// Whether a list of nodes or slots has a fallback, or only things for exactly this path.
unsafe fn applies(slot: *mut sd_bus_slot, require_fallback: bool) -> bool {
    !require_fallback || (*slot).node_callback.is_fallback
}

// Registering

/// A slot of this type in the node of a path. `init` fills it.
unsafe fn add_to_path(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    type_: BusSlotType,
    path: *const c_char,
    userdata: *mut c_void,
    init: impl Fn(&mut BusNodeCallback),
) -> c_int {
    let n = bus_node_allocate(bus, path);
    let s = bus_slot_allocate(bus, ret_slot.is_null(), type_, userdata);
    init(&mut (*s).node_callback);
    bus_slot_add_to_node(s, n);
    (*bus).nodes_modified = true;
    crate::ffi::put(ret_slot, s);
    0
}

unsafe fn bus_add_object(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    fallback: bool,
    path: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(callback.is_some(), -EINVAL);
    same_origin!(bus);
    add_to_path(
        bus,
        ret_slot,
        BusSlotType::NodeCallback,
        path,
        userdata,
        |c| {
            c.callback = callback;
            c.is_fallback = fallback;
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_object(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    path: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    bus_add_object(bus, ret_slot, false, path, callback, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_fallback(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    prefix: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    bus_add_object(bus, ret_slot, true, prefix, callback, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_node_enumerator(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    path: *const c_char,
    callback: sd_bus_node_enumerator_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(callback.is_some(), -EINVAL);
    same_origin!(bus);
    add_to_path(
        bus,
        ret_slot,
        BusSlotType::NodeEnumerator,
        path,
        userdata,
        |c| c.enumerator = callback,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_object_manager(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    path: *const c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(object_path_is_valid(path), -EINVAL);
    same_origin!(bus);
    add_to_path(
        bus,
        ret_slot,
        BusSlotType::NodeObjectManager,
        path,
        ptr::null_mut(),
        |_| {},
    )
}

/// The names of arguments: one string after the other, and an empty one at the end. If there are any, then for each argument.
struct Names {
    next: *const c_char,
    present: bool,
}

impl Names {
    unsafe fn new(vtable: *const sd_bus_vtable, names: *const c_char) -> Self {
        let next = if bus_vtable_has_names(vtable) {
            strempty(names)
        } else {
            c"".as_ptr()
        };
        Self {
            next,
            present: *next != 0,
        }
    }

    /// Whether there is one for each type of the signature, and what follows them if this is the last one.
    unsafe fn are_valid(&mut self, signature: *const c_char, last: bool) -> bool {
        if !self.present {
            return true;
        }
        let mut signature = strempty(signature);
        while *signature != 0 {
            let mut l = 0;
            if signature_element_length(signature, &mut l) < 0 || !member_name_is_valid(self.next) {
                return false;
            }
            self.next = self.next.add(libc::strlen(self.next) + 1);
            signature = signature.add(l);
        }
        !last || *self.next == 0
    }
}

unsafe fn method_is_valid(vtable: *const sd_bus_vtable, v: *const sd_bus_vtable) -> bool {
    let method = (*v).x.method;
    let names = if bus_vtable_has_names(vtable) {
        method.names
    } else {
        // Elements were shorter then, so there is nothing to read.
        ptr::null()
    };
    let mut names = Names::new(vtable, names);
    let not_for_methods = SD_BUS_VTABLE_PROPERTY_CONST
        | SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE
        | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION;
    member_name_is_valid(method.member)
        && signature_is_valid(strempty(method.signature), false)
        && signature_is_valid(strempty(method.result), false)
        && names.are_valid(method.signature, false)
        && names.are_valid(method.result, true)
        && (method.handler.is_some() || isempty(method.signature) && isempty(method.result))
        && sd_bus_vtable::flags(v) & not_for_methods == 0
}

unsafe fn property_is_valid(v: *const sd_bus_vtable) -> bool {
    let property = (*v).x.property;
    let (type_, flags) = (sd_bus_vtable::type_(v), sd_bus_vtable::flags(v));
    let has = |flag| flags & flag != 0;
    let writable = type_ == SD_BUS_VTABLE_WRITABLE_PROPERTY;
    // C reads the signature of a writable one before it looks whether there is one.
    if property.signature.is_null() {
        return false;
    }
    let basic = bus_type_is_basic(*property.signature as u8);
    if writable && (property.set.is_none() && !basic || has(SD_BUS_VTABLE_PROPERTY_CONST)) {
        return false;
    }
    let emits = [
        SD_BUS_VTABLE_PROPERTY_CONST,
        SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE,
        SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION,
    ];
    member_name_is_valid(property.member)
        && signature_is_single(property.signature, false)
        && (property.get.is_some() || basic || is(property.signature, c"as"))
        && !has(SD_BUS_VTABLE_METHOD_NO_REPLY)
        && emits.into_iter().filter(|flag| has(*flag)).count() <= 1
        && !(has(SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE) && has(SD_BUS_VTABLE_PROPERTY_EXPLICIT))
        && (writable || !has(SD_BUS_VTABLE_UNPRIVILEGED))
}

unsafe fn signal_is_valid(vtable: *const sd_bus_vtable, v: *const sd_bus_vtable) -> bool {
    let signal = (*v).x.signal;
    let names = if bus_vtable_has_names(vtable) {
        signal.names
    } else {
        ptr::null()
    };
    member_name_is_valid(signal.member)
        && signature_is_valid(strempty(signal.signature), false)
        && Names::new(vtable, names).are_valid(signal.signature, true)
        && sd_bus_vtable::flags(v) & SD_BUS_VTABLE_UNPRIVILEGED == 0
}

/// Puts the methods and properties into the tables of the bus. `added` are those that have to go again if there is an error.
unsafe fn add_members(
    bus: *mut sd_bus,
    s: *mut sd_bus_slot,
    path: *const c_char,
    added: &mut Vec<(bool, MemberKey)>,
) -> c_int {
    let c = &raw const (*s).node_callback;
    let vtable = (*c).vtable;
    for v in vtable_elements(vtable) {
        let is_method = match sd_bus_vtable::type_(v) {
            SD_BUS_VTABLE_METHOD if method_is_valid(vtable, v) => true,
            SD_BUS_VTABLE_PROPERTY | SD_BUS_VTABLE_WRITABLE_PROPERTY if property_is_valid(v) => {
                false
            }
            SD_BUS_VTABLE_SIGNAL if signal_is_valid(vtable, v) => continue,
            _ => return -EINVAL,
        };
        let key = MemberKey {
            path,
            interface: (*c).interface,
            // In the same place for both.
            member: (*v).x.method.member,
        };
        let table = members(bus, is_method);
        if (*table).contains_key(&key) {
            return -EEXIST;
        }
        (*table).insert(
            key,
            BusVTableMember {
                parent: s,
                last_iteration: 0,
                vtable: v,
            },
        );
        added.push((is_method, key));
    }
    0
}

unsafe fn members(
    bus: *mut sd_bus,
    methods: bool,
) -> *mut std::collections::HashMap<MemberKey, BusVTableMember> {
    if methods {
        &raw mut (*bus).vtable_methods
    } else {
        &raw mut (*bus).vtable_properties
    }
}

unsafe fn add_object_vtable_internal(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    path: *const c_char,
    interface: *const c_char,
    vtable: *const sd_bus_vtable,
    fallback: bool,
    find: sd_bus_object_find_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(interface_name_is_valid(interface), -EINVAL);
    assert_return!(!vtable.is_null(), -EINVAL);
    assert_return!(sd_bus_vtable::type_(vtable) == SD_BUS_VTABLE_START, -EINVAL);
    let element_size = (*vtable).x.start.element_size;
    assert_return!(
        element_size == ELEMENT_SIZE_221 || element_size >= ELEMENT_SIZE_242,
        -EINVAL
    );
    same_origin!(bus);
    assert_return!(
        ![PROPERTIES, INTROSPECTABLE, PEER, OBJECT_MANAGER]
            .into_iter()
            .any(|name| is(interface, name)),
        -EINVAL
    );

    let n = bus_node_allocate(bus, path);
    // All vtables of an interface are next to each other, behind those that were there before.
    let mut after = ptr::null_mut();
    let mut last = ptr::null_mut();
    list_foreach!(callbacks_next, i, (*n).vtables, {
        let c = &raw const (*i).node_callback;
        if (*c).is_fallback != fallback {
            return -libc::EPROTOTYPE;
        }
        if streq((*c).interface, interface) {
            if ptr::eq((*c).vtable, vtable) {
                return -EEXIST;
            }
            after = i;
        }
        last = i;
    });
    if after.is_null() {
        after = last;
    }

    let mut s = Owned(bus_slot_allocate(
        bus,
        ret_slot.is_null(),
        BusSlotType::NodeVtable,
        userdata,
    ));
    let c = &raw mut (*s.0).node_callback;
    (*c).is_fallback = fallback;
    (*c).vtable = vtable;
    (*c).find = find;
    (*c).interface = strdup(interface);

    let mut added = Vec::new();
    let r = add_members(bus, s.0, (*n).path, &mut added);
    if r < 0 {
        for (is_method, key) in added {
            (*members(bus, is_method)).remove(&key);
        }
        drop(s);
        bus_node_gc(bus, n);
        return r;
    }

    let s = s.take();
    bus_slot_insert_after(s, n, after);
    (*bus).nodes_modified = true;
    crate::ffi::put(ret_slot, s);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_object_vtable(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    path: *const c_char,
    interface: *const c_char,
    vtable: *const sd_bus_vtable,
    userdata: *mut c_void,
) -> c_int {
    add_object_vtable_internal(
        bus, ret_slot, path, interface, vtable, false, None, userdata,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_fallback_vtable(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    prefix: *const c_char,
    interface: *const c_char,
    vtable: *const sd_bus_vtable,
    find: sd_bus_object_find_t,
    userdata: *mut c_void,
) -> c_int {
    add_object_vtable_internal(
        bus, ret_slot, prefix, interface, vtable, true, find, userdata,
    )
}
