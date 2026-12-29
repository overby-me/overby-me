//! Calls to objects.

use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use indexmap::IndexSet;

use super::super::convenience::{sd_bus_query_sender_privilege, sd_bus_reply_method_return};
use super::super::error::*;
use super::super::introspect::Introspect;
use super::super::process::reply_error;
use super::*;

const CAP_SYS_ADMIN: c_int = 21;

/// Paths in the order in which they were found.
type Paths = IndexSet<Box<CStr>>;

/// The error of a callback, sent as the reply.
macro_rules! check_or_reply {
    ($m:expr, $error:expr, $call:expr) => {{
        let r = $call;
        if r < 0 {
            return bus_maybe_reply_error($m, r, $error.out());
        }
        r
    }};
}

/// What the callbacks say that there is below `prefix`.
unsafe fn add_enumerated_to_set(
    bus: *mut sd_bus,
    prefix: *const c_char,
    first: *mut sd_bus_slot,
    s: &mut Paths,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    list_foreach!(callbacks_next, slot, first, {
        let Some(callback) = (*slot).node_callback.enumerator else {
            continue;
        };
        let mut children = ptr::null_mut();
        (*bus).current_slot = sd_bus_slot_ref(slot);
        (*bus).current_userdata = (*slot).userdata;
        let r = callback(
            bus,
            prefix,
            (*slot).userdata,
            &raw mut children,
            reterr_error,
        );
        (*bus).current_userdata = ptr::null_mut();
        (*bus).current_slot = sd_bus_slot_unref(slot);
        check!(error_of_callback(r, reterr_error));

        let children = Owned(children);
        let mut children: Vec<_> = strv_iter(children.0).map(|k| boxed(k)).collect();
        children.sort();
        for k in children {
            if !object_path_is_valid(k.as_ptr()) {
                return -EINVAL;
            }
            if !object_path_startswith(k.as_ptr(), prefix).is_null() {
                s.insert(k);
            }
        }
        if (*bus).nodes_modified {
            return 0;
        }
    });
    0
}

/// If `recursive`, then all below as well, except for what is below another object manager.
unsafe fn add_subtree_to_set(
    bus: *mut sd_bus,
    prefix: *const c_char,
    n: *mut BusNode,
    recursive: bool,
    s: &mut Paths,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    check!(add_enumerated_to_set(
        bus,
        prefix,
        (*n).enumerators,
        s,
        reterr_error
    ));
    if (*bus).nodes_modified {
        return 0;
    }
    list_foreach!(siblings_next, i, (*n).child, {
        if object_path_startswith((*i).path, prefix).is_null() {
            continue;
        }
        s.insert(boxed((*i).path));
        if recursive && (*i).object_managers.is_null() {
            check!(add_subtree_to_set(bus, prefix, i, true, s, reterr_error));
            if (*bus).nodes_modified {
                return 0;
            }
        }
    });
    0
}

/// The handlers that are for any call to an object.
unsafe fn node_callbacks_run(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    first: *mut sd_bus_slot,
    require_fallback: bool,
    found_object: &mut bool,
) -> c_int {
    list_foreach!(callbacks_next, slot, first, {
        if !applies(slot, require_fallback) {
            continue;
        }
        *found_object = true;
        let c = &raw mut (*slot).node_callback;
        // Those that were called before the nodes were changed.
        if (*c).last_iteration == (*bus).iteration_counter {
            continue;
        }
        (*c).last_iteration = (*bus).iteration_counter;
        check!(sd_bus_message_rewind(m, 1));
        let r = call_handler(bus, slot, (*c).callback, m, (*slot).userdata);
        if r != 0 || (*bus).nodes_modified {
            return r;
        }
    });
    0
}

unsafe fn call_handler(
    bus: *mut sd_bus,
    slot: *mut sd_bus_slot,
    handler: sd_bus_message_handler_t,
    m: *mut sd_bus_message,
    userdata: *mut c_void,
) -> c_int {
    let Some(callback) = handler else {
        return 0;
    };
    let mut error = ErrorBuf::new();
    (*bus).current_slot = sd_bus_slot_ref(slot);
    (*bus).current_handler = handler;
    (*bus).current_userdata = userdata;
    let r = callback(m, userdata, error.out());
    (*bus).current_userdata = ptr::null_mut();
    (*bus).current_handler = None;
    (*bus).current_slot = sd_bus_slot_unref(slot);
    bus_maybe_reply_error(m, r, error.out())
}

/// A method or property that a call is for. The strings are the ones of the slot.
struct Member {
    key: MemberKey,
    slot: *mut sd_bus_slot,
    vtable: *const sd_bus_vtable,
    methods: bool,
}

impl Member {
    unsafe fn find(bus: *mut sd_bus, methods: bool, key: &MemberKey) -> Option<Self> {
        let table = members(bus, methods);
        (*table).get_key_value(key).map(|(key, member)| Self {
            key: *key,
            slot: member.parent,
            vtable: member.vtable,
            methods,
        })
    }

    /// Whether this did not happen yet for the current message.
    unsafe fn first_time(&self, bus: *mut sd_bus) -> bool {
        let table = members(bus, self.methods);
        let iteration = (*bus).iteration_counter;
        (*table)
            .get_mut(&self.key)
            .is_some_and(|m| std::mem::replace(&mut m.last_iteration, iteration) != iteration)
    }

    unsafe fn is_sensitive(&self) -> bool {
        sd_bus_vtable::flags(self.vtable) & SD_BUS_VTABLE_SENSITIVE != 0
    }

    unsafe fn interface(&self) -> &str {
        text(self.key.interface)
    }

    unsafe fn member(&self) -> &str {
        text(self.key.member)
    }
}

unsafe fn check_access(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    c: &Member,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let flags = sd_bus_vtable::flags(c.vtable);
    if (*bus).trusted || flags & SD_BUS_VTABLE_UNPRIVILEGED != 0 {
        return 0;
    }
    // The number plus one, since 0 is for the default: the one of the vtable, or else the one that root has.
    let capability = |flags: u64| {
        let c = (flags & SD_BUS_VTABLE_CAPABILITY_MASK)
            >> SD_BUS_VTABLE_CAPABILITY_MASK.trailing_zeros();
        (c > 0).then(|| c as c_int - 1)
    };
    let of_vtable = sd_bus_vtable::flags((*c.slot).node_callback.vtable);
    let capability = capability(flags)
        .or_else(|| capability(of_vtable))
        .unwrap_or(CAP_SYS_ADMIN);
    if check!(sd_bus_query_sender_privilege(m, capability)) > 0 {
        return 0;
    }
    bus_error_set(
        reterr_error,
        SD_BUS_ERROR_ACCESS_DENIED,
        &format!(
            "Access to {}.{}() not permitted.",
            c.interface(),
            c.member()
        ),
    )
}

unsafe fn method_callbacks_run(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    c: &Member,
    require_fallback: bool,
    found_object: &mut bool,
) -> c_int {
    if !applies(c.slot, require_fallback) {
        return 0;
    }
    if c.is_sensitive() {
        check!(sd_bus_message_sensitive(m));
    }
    let mut error = ErrorBuf::new();
    check_or_reply!(m, error, check_access(bus, m, c, error.out()));
    let mut u = ptr::null_mut();
    let r = node_vtable_get_userdata(bus, (*m).path, c.slot, &mut u, error.out());
    if r <= 0 {
        return bus_maybe_reply_error(m, r, error.out());
    }
    if (*bus).nodes_modified {
        return 0;
    }
    let method = (*c.vtable).x.method;
    let u = convert_userdata(c.vtable, u, method.offset);
    *found_object = true;
    if !c.first_time(bus) {
        return 0;
    }
    check!(sd_bus_message_rewind(m, 1));

    let signature = sd_bus_message_get_signature(m, 1);
    let expected = strempty(method.signature);
    if !streq(expected, signature) {
        return reply_error(
            m,
            SD_BUS_ERROR_INVALID_ARGS,
            &format!(
                "Invalid arguments '{}' to call {}.{}(), expecting '{}'.",
                text(signature),
                c.interface(),
                c.member(),
                text(expected)
            ),
        );
    }
    // Checked when the reply is sealed.
    (*m).enforced_reply_signature = strempty(method.result);
    if method.handler.is_some() {
        return call_handler(bus, c.slot, method.handler, m, u);
    }
    // A method that does nothing.
    check!(sd_bus_reply_method_return(m, ptr::null()));
    1
}

/// Stores the value of a property.
unsafe fn invoke_property_set(
    bus: *mut sd_bus,
    c: &Member,
    m: *mut sd_bus_message,
    userdata: *mut c_void,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let property = (*c.vtable).x.property;
    if let Some(set) = property.set {
        (*bus).current_slot = sd_bus_slot_ref(c.slot);
        (*bus).current_userdata = userdata;
        let r = set(
            bus,
            (*m).path,
            c.key.interface,
            c.key.member,
            m,
            userdata,
            reterr_error,
        );
        (*bus).current_userdata = ptr::null_mut();
        (*bus).current_slot = sd_bus_slot_unref(c.slot);
        return error_of_callback(r, reterr_error);
    }
    let type_ = *property.signature;
    match type_ as u8 {
        SD_BUS_TYPE_STRING | SD_BUS_TYPE_OBJECT_PATH | SD_BUS_TYPE_SIGNATURE => {
            let mut p: *const c_char = ptr::null();
            check!(sd_bus_message_read_basic(m, type_, (&raw mut p).cast()));
            let n = strdup(p);
            if n.is_null() {
                return -ENOMEM;
            }
            replace(userdata.cast(), n);
        }
        _ => {
            check!(sd_bus_message_read_basic(m, type_, userdata));
        }
    }
    1
}

unsafe fn property_set(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    c: &Member,
    u: *mut c_void,
    reply: *mut sd_bus_message,
    error: &mut ErrorBuf,
) -> c_int {
    let property = (*c.vtable).x.property;
    if sd_bus_vtable::type_(c.vtable) != SD_BUS_VTABLE_WRITABLE_PROPERTY {
        return reply_error(
            m,
            SD_BUS_ERROR_PROPERTY_READ_ONLY,
            &format!("Property '{}' is not writable.", c.member()),
        );
    }
    if !c.first_time(bus) {
        return 0;
    }
    let (mut type_, mut signature) = (0, ptr::null());
    check!(sd_bus_message_peek_type(
        m,
        &raw mut type_,
        &raw mut signature
    ));
    if type_ as u8 != SD_BUS_TYPE_VARIANT {
        return reply_error(
            m,
            SD_BUS_ERROR_INVALID_SIGNATURE,
            &format!(
                "Incorrect signature when setting property '{}', expected 'v', got '{}'.",
                c.member(),
                char::from(type_ as u8)
            ),
        );
    }
    let expected = strempty(property.signature);
    if !streq(strempty(signature), expected) {
        return reply_error(
            m,
            SD_BUS_ERROR_INVALID_ARGS,
            &format!(
                "Incorrect parameters for property '{}', expected '{}', got '{}'.",
                c.member(),
                text(expected),
                text(strempty(signature))
            ),
        );
    }
    check!(sd_bus_message_enter_container(
        m,
        SD_BUS_TYPE_VARIANT as c_char,
        property.signature
    ));
    check_or_reply!(m, error, check_access(bus, m, c, error.out()));
    check_or_reply!(m, error, invoke_property_set(bus, c, m, u, error.out()));
    if (*bus).nodes_modified {
        return 0;
    }
    check!(sd_bus_message_exit_container(m));
    check!(sd_bus_send(bus, reply, ptr::null_mut()));
    1
}

unsafe fn property_get_set_callbacks_run(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    c: &Member,
    require_fallback: bool,
    is_get: bool,
    found_object: &mut bool,
) -> c_int {
    if !applies(c.slot, require_fallback) {
        return 0;
    }
    if c.is_sensitive() {
        check!(sd_bus_message_sensitive(m));
    }
    let mut error = ErrorBuf::new();
    let mut u = ptr::null_mut();
    let r = node_vtable_get_userdata(bus, (*m).path, c.slot, &mut u, error.out());
    if r <= 0 {
        return bus_maybe_reply_error(m, r, error.out());
    }
    if (*bus).nodes_modified {
        return 0;
    }
    let property = (*c.vtable).x.property;
    let u = convert_userdata(c.vtable, u, property.offset);
    *found_object = true;

    let mut reply = Owned::NULL;
    check!(sd_bus_message_new_method_return(m, reply.out()));
    if c.is_sensitive() {
        check!(sd_bus_message_sensitive(reply.0));
    }
    if !is_get {
        return property_set(bus, m, c, u, reply.0, &mut error);
    }
    // This may be called again if the nodes change, since to read a property should do nothing else. And everybody may, since the signal
    // about changes has the value as well.
    check!(sd_bus_message_open_container(
        reply.0,
        SD_BUS_TYPE_VARIANT as c_char,
        property.signature
    ));
    check_or_reply!(
        m,
        error,
        invoke_property_get(bus, c.slot, c.vtable, (*m).path, reply.0, u, error.out())
    );
    if (*bus).nodes_modified {
        return 0;
    }
    check!(sd_bus_message_close_container(reply.0));
    check!(sd_bus_send(bus, reply.0, ptr::null_mut()));
    1
}

unsafe fn property_get_all_callbacks_run(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    first: *mut sd_bus_slot,
    require_fallback: bool,
    interface: *const c_char,
    found_object: &mut bool,
) -> c_int {
    let mut reply = Owned::NULL;
    check!(sd_bus_message_new_method_return(m, reply.out()));
    check!(open_container(reply.0, SD_BUS_TYPE_ARRAY, c"{sv}"));
    // These have no properties, but every object has them.
    let mut found_interface = interface.is_null()
        || [PROPERTIES, PEER, INTROSPECTABLE]
            .into_iter()
            .any(|name| is(interface, name));

    list_foreach!(callbacks_next, slot, first, {
        if !applies(slot, require_fallback) {
            continue;
        }
        let mut error = ErrorBuf::new();
        let mut u = ptr::null_mut();
        let r = check_or_reply!(
            m,
            error,
            node_vtable_get_userdata(bus, (*m).path, slot, &mut u, error.out())
        );
        if (*bus).nodes_modified {
            return 0;
        }
        if r == 0 {
            continue;
        }
        *found_object = true;
        if !interface.is_null() && !streq((*slot).node_callback.interface, interface) {
            continue;
        }
        found_interface = true;
        check_or_reply!(
            m,
            error,
            vtable_append_all_properties(bus, reply.0, (*m).path, slot, u, error.out())
        );
        if (*bus).nodes_modified {
            return 0;
        }
    });

    if !*found_object {
        return 0;
    }
    if !found_interface {
        check!(reply_error(
            m,
            SD_BUS_ERROR_UNKNOWN_INTERFACE,
            &format!("Unknown interface '{}'.", Na(interface))
        ));
        return 1;
    }
    check!(sd_bus_message_close_container(reply.0));
    check!(sd_bus_send(bus, reply.0, ptr::null_mut()));
    1
}

/// Whether something is registered for this path itself, and not only for something below.
unsafe fn bus_node_exists(
    bus: *mut sd_bus,
    n: *mut BusNode,
    path: *const c_char,
    require_fallback: bool,
) -> c_int {
    if !require_fallback && (!(*n).enumerators.is_null() || !(*n).object_managers.is_null()) {
        return 1;
    }
    list_foreach!(callbacks_next, slot, (*n).callbacks, {
        if applies(slot, require_fallback) {
            return 1;
        }
    });
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        if !applies(slot, require_fallback) {
            continue;
        }
        let mut error = ErrorBuf::new();
        let mut u = ptr::null_mut();
        let r = node_vtable_get_userdata(bus, path, slot, &mut u, error.out());
        if r != 0 || (*bus).nodes_modified {
            return r;
        }
    });
    0
}

/// 0 if there is nothing, or the nodes changed.
unsafe fn introspect_path(
    bus: *mut sd_bus,
    path: *const c_char,
    n: *mut BusNode,
    require_fallback: bool,
    found_object: &mut bool,
    ret: &mut Vec<u8>,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let mut nodes = Paths::new();
    check!(add_subtree_to_set(
        bus,
        path,
        n,
        false,
        &mut nodes,
        reterr_error
    ));
    if (*bus).nodes_modified {
        return 0;
    }
    let object_manager = !require_fallback && !(*n).object_managers.is_null();
    let mut intro = Introspect::new((*bus).trusted, object_manager);
    let mut empty = nodes.is_empty();
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        if !applies(slot, require_fallback) {
            continue;
        }
        let mut u = ptr::null_mut();
        let r = check!(node_vtable_get_userdata(
            bus,
            path,
            slot,
            &mut u,
            reterr_error
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        if r == 0 {
            continue;
        }
        empty = false;
        let c = &raw const (*slot).node_callback;
        if sd_bus_vtable::flags((*c).vtable) & SD_BUS_VTABLE_HIDDEN == 0 {
            intro.write_interface((*c).interface, (*c).vtable);
        }
    });
    if empty {
        let r = bus_node_exists(bus, n, path, require_fallback);
        if r <= 0 {
            return r;
        }
        if (*bus).nodes_modified {
            return 0;
        }
    }
    *found_object = true;
    intro.write_child_nodes(nodes.iter().map(|node| &**node), path);
    *ret = intro.finish();
    1
}

unsafe fn process_introspect(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    n: *mut BusNode,
    require_fallback: bool,
    found_object: &mut bool,
) -> c_int {
    let mut error = ErrorBuf::new();
    let mut xml = Vec::new();
    let r = check_or_reply!(
        m,
        error,
        introspect_path(
            bus,
            (*m).path,
            n,
            require_fallback,
            found_object,
            &mut xml,
            error.out()
        )
    );
    if r == 0 {
        return 0;
    }
    let xml = Owned::<c_char>(to_c(xml));
    let mut reply = Owned::NULL;
    check!(sd_bus_message_new_method_return(m, reply.out()));
    check!(sd_bus_message_append(reply.0, c"s".as_ptr(), xml.0));
    check!(sd_bus_send(bus, reply.0, ptr::null_mut()));
    1
}

/// The interfaces that the node `prefix` has for `path`.
unsafe fn object_manager_serialize_path(
    bus: *mut sd_bus,
    reply: *mut sd_bus_message,
    prefix: *const c_char,
    path: *const c_char,
    require_fallback: bool,
    found_object_manager: &mut bool,
    reterr_error: *mut sd_bus_error,
) -> c_int {
    let n = find_node(bus, prefix);
    if n.is_null() {
        return 0;
    }
    if !require_fallback && !(*n).object_managers.is_null() {
        *found_object_manager = true;
    }
    let mut previous_interface: *const c_char = ptr::null();
    let mut found_something = false;
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        if !applies(slot, require_fallback) {
            continue;
        }
        let mut u = ptr::null_mut();
        let r = check!(node_vtable_get_userdata(
            bus,
            path,
            slot,
            &mut u,
            reterr_error
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        if r == 0 {
            continue;
        }
        if !found_something {
            check!(open_container(reply, SD_BUS_TYPE_DICT_ENTRY, c"oa{sa{sv}}"));
            check!(sd_bus_message_append(reply, c"o".as_ptr(), path));
            check!(open_container(reply, SD_BUS_TYPE_ARRAY, c"{sa{sv}}"));
            check!(append_builtin_interfaces(reply, *found_object_manager));
            found_something = true;
        }
        let interface = (*slot).node_callback.interface;
        if !streq_ptr(previous_interface, interface) {
            if !previous_interface.is_null() {
                check!(sd_bus_message_close_container(reply));
                check!(sd_bus_message_close_container(reply));
            }
            check!(open_container(reply, SD_BUS_TYPE_DICT_ENTRY, c"sa{sv}"));
            check!(sd_bus_message_append(reply, c"s".as_ptr(), interface));
            check!(open_container(reply, SD_BUS_TYPE_ARRAY, c"{sv}"));
        }
        check!(vtable_append_all_properties(
            bus,
            reply,
            path,
            slot,
            u,
            reterr_error
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        previous_interface = interface;
    });
    let still_open =
        if previous_interface.is_null() { 0 } else { 2 } + if found_something { 2 } else { 0 };
    for _ in 0..still_open {
        check!(sd_bus_message_close_container(reply));
    }
    1
}

unsafe fn process_get_managed_objects(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    n: *mut BusNode,
    require_fallback: bool,
) -> c_int {
    // Only the object with the manager has this method.
    if require_fallback || (*n).object_managers.is_null() {
        return 0;
    }
    let mut error = ErrorBuf::new();
    let mut paths = Paths::new();
    check_or_reply!(
        m,
        error,
        add_subtree_to_set(bus, (*m).path, n, true, &mut paths, error.out())
    );
    if (*bus).nodes_modified {
        return 0;
    }
    let mut reply = Owned::NULL;
    check!(sd_bus_message_new_method_return(m, reply.out()));
    check!(open_container(reply.0, SD_BUS_TYPE_ARRAY, c"{oa{sa{sv}}}"));
    for path in &paths {
        let path = path.as_ptr();
        let mut found_object_manager = false;
        let mut serialize = |prefix, require_fallback| {
            object_manager_serialize_path(
                bus,
                reply.0,
                prefix,
                path,
                require_fallback,
                &mut found_object_manager,
                error.out(),
            )
        };
        let mut r = serialize(path, false);
        for prefix in object_path_prefixes(path) {
            if r < 0 || (*bus).nodes_modified {
                break;
            }
            r = serialize(prefix.as_ptr(), true);
        }
        check_or_reply!(m, error, r);
        if (*bus).nodes_modified {
            return 0;
        }
    }
    check!(sd_bus_message_close_container(reply.0));
    check!(sd_bus_send(bus, reply.0, ptr::null_mut()));
    1
}

/// Positive if somebody handled the call, and 0 if the nodes changed or nobody did.
unsafe fn object_find_and_run(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    p: *const c_char,
    require_fallback: bool,
    found_object: &mut bool,
) -> c_int {
    let n = find_node(bus, p);
    if n.is_null() {
        return 0;
    }
    let r = node_callbacks_run(bus, m, (*n).callbacks, require_fallback, found_object);
    if r != 0 || (*bus).nodes_modified {
        return r;
    }
    if (*m).interface.is_null() || (*m).member.is_null() {
        return 0;
    }
    let key = MemberKey {
        path: p,
        interface: (*m).interface,
        member: (*m).member,
    };
    if let Some(c) = Member::find(bus, true, &key) {
        let r = method_callbacks_run(bus, m, &c, require_fallback, found_object);
        if r != 0 || (*bus).nodes_modified {
            return r;
        }
    }
    let r = run_builtin_method(bus, m, p, n, require_fallback, found_object);
    if r != 0 || (*bus).nodes_modified {
        return r;
    }
    if !*found_object {
        let r = bus_node_exists(bus, n, (*m).path, require_fallback);
        if r < 0 {
            return bus_maybe_reply_error(m, r, ptr::null());
        }
        if !(*bus).nodes_modified && r > 0 {
            *found_object = true;
        }
    }
    0
}

/// The methods that every object has.
unsafe fn run_builtin_method(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    p: *const c_char,
    n: *mut BusNode,
    require_fallback: bool,
    found_object: &mut bool,
) -> c_int {
    let is_call =
        |interface: &CStr, member| is((*m).interface, interface) && is((*m).member, member);
    if is((*m).interface, PROPERTIES) {
        let get = is((*m).member, c"Get");
        if get || is((*m).member, c"Set") {
            check!(sd_bus_message_rewind(m, 1));
            let mut key = MemberKey {
                path: p,
                interface: ptr::null(),
                member: ptr::null(),
            };
            if sd_bus_message_read(
                m,
                c"ss".as_ptr(),
                &raw mut key.interface,
                &raw mut key.member,
            ) < 0
            {
                return reply_error(
                    m,
                    SD_BUS_ERROR_INVALID_ARGS,
                    "Expected interface and member parameters",
                );
            }
            return match Member::find(bus, false, &key) {
                Some(c) => {
                    property_get_set_callbacks_run(bus, m, &c, require_fallback, get, found_object)
                }
                None => 0,
            };
        }
        if is((*m).member, c"GetAll") {
            check!(sd_bus_message_rewind(m, 1));
            let mut interface: *const c_char = ptr::null();
            if sd_bus_message_read(m, c"s".as_ptr(), &raw mut interface) < 0 {
                return reply_error(m, SD_BUS_ERROR_INVALID_ARGS, "Expected interface parameter");
            }
            if *interface == 0 {
                interface = ptr::null();
            }
            return property_get_all_callbacks_run(
                bus,
                m,
                (*n).vtables,
                require_fallback,
                interface,
                found_object,
            );
        }
        return 0;
    }

    let introspect = is_call(INTROSPECTABLE, c"Introspect");
    if !introspect && !is_call(OBJECT_MANAGER, c"GetManagedObjects") {
        return 0;
    }
    if sd_bus_message_is_empty(m) == 0 {
        return reply_error(m, SD_BUS_ERROR_INVALID_ARGS, "Expected no parameters");
    }
    if introspect {
        process_introspect(bus, m, n, require_fallback, found_object)
    } else {
        process_get_managed_objects(bus, m, n, require_fallback)
    }
}

pub(in super::super) unsafe fn bus_process_object(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
) -> c_int {
    let nodes = &(*bus).nodes;
    if (*bus).is_monitor
        || (*(*m).header).type_ != SD_BUS_MESSAGE_METHOD_CALL
        || nodes.is_empty()
        // Nobody replies to a broadcast.
        || (*bus).bus_client && (*m).destination.is_null()
    {
        return 0;
    }
    let mut found_object = false;
    loop {
        (*bus).nodes_modified = false;
        let r = object_find_and_run(bus, m, (*m).path, false, &mut found_object);
        if r != 0 {
            return r;
        }
        for prefix in object_path_prefixes((*m).path) {
            if (*bus).nodes_modified {
                break;
            }
            let r = object_find_and_run(bus, m, prefix.as_ptr(), true, &mut found_object);
            if r != 0 {
                return r;
            }
        }
        if !(*bus).nodes_modified {
            break;
        }
    }
    if !found_object {
        return 0;
    }

    let is_call =
        |member: &CStr| sd_bus_message_is_method_call(m, PROPERTIES.as_ptr(), member.as_ptr()) != 0;
    if is_call(c"Get") || is_call(c"Set") {
        let (mut interface, mut property) = (c"(null)".as_ptr(), c"(null)".as_ptr());
        sd_bus_message_rewind(m, 1);
        for p in [&raw mut interface, &raw mut property] {
            sd_bus_message_read_basic(m, SD_BUS_TYPE_STRING as c_char, p.cast());
        }
        check!(reply_error(
            m,
            SD_BUS_ERROR_UNKNOWN_PROPERTY,
            &format!(
                "Unknown interface {} or property {}.",
                Na(interface),
                Na(property)
            )
        ));
    } else {
        let interface = if (*m).interface.is_null() {
            // What printf() makes of NULL.
            c"(null)".as_ptr()
        } else {
            (*m).interface
        };
        check!(reply_error(
            m,
            SD_BUS_ERROR_UNKNOWN_METHOD,
            &format!(
                "Unknown method {} or interface {}.",
                Na((*m).member),
                Na(interface)
            )
        ));
    }
    1
}
