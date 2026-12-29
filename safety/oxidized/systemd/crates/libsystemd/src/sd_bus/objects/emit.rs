//! Signals about objects.

use std::collections::BTreeSet;
use std::ffi::{CStr, VaList, c_char, c_int};
use std::ptr;

use super::*;

/// The strings of a variadic call, up to a NULL.
unsafe fn strings(first: *const c_char, mut rest: VaList<'_>) -> Owned<*mut c_char> {
    let mut l = Vec::new();
    let mut s = first;
    while !s.is_null() {
        l.push(cs(s));
        s = rest.next_arg::<*const c_char>();
    }
    Owned(crate::ffi::strv(&l).unwrap_or(ptr::null_mut()))
}

/// The names of the properties of a vtable that are part of `PropertiesChanged`: those that the caller names, or all that say so. An error
/// if one that the caller names is not there, or does not say so.
unsafe fn changed_properties(
    bus: *mut sd_bus,
    prefix: *const c_char,
    interface: *const c_char,
    slot: *mut sd_bus_slot,
    names: *mut *mut c_char,
) -> Result<Vec<*const sd_bus_vtable>, c_int> {
    let emits = SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION;
    if names.is_null() {
        return Ok(vtable_elements((*slot).node_callback.vtable)
            .filter(|v| {
                let flags = sd_bus_vtable::flags(*v);
                is_property(*v) && flags & SD_BUS_VTABLE_HIDDEN == 0 && flags & emits != 0
            })
            .collect());
    }
    let mut properties = Vec::new();
    for name in strv_iter(names) {
        assert_return!(member_name_is_valid(name), Err(-EINVAL));
        let key = MemberKey {
            path: prefix,
            interface,
            member: name,
        };
        let table = members(bus, false);
        let Some(c) = (*table).get(&key).copied() else {
            return Err(-ENOENT);
        };
        // It is in another vtable for the same interface.
        if c.parent != slot {
            continue;
        }
        let flags = sd_bus_vtable::flags(c.vtable);
        assert_return!(flags & emits != 0, Err(-libc::EDOM));
        assert_return!(flags & SD_BUS_VTABLE_HIDDEN == 0, Err(-libc::EDOM));
        properties.push(c.vtable);
    }
    Ok(properties)
}

/// Positive if the signal was sent, and 0 if there is nothing to say or the nodes changed.
unsafe fn emit_properties_changed_on_interface(
    bus: *mut sd_bus,
    prefix: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    require_fallback: bool,
    found_interface: &mut bool,
    names: *mut *mut c_char,
) -> c_int {
    let n = find_node(bus, prefix);
    if n.is_null() {
        return 0;
    }
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_signal(
        bus,
        m.out(),
        path,
        PROPERTIES.as_ptr(),
        c"PropertiesChanged".as_ptr()
    ));
    check!(sd_bus_message_append(m.0, c"s".as_ptr(), interface));
    check!(open_container(m.0, SD_BUS_TYPE_ARRAY, c"{sv}"));

    let mut has_changing = false;
    let mut invalidated = Vec::new();
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        if !applies(slot, require_fallback) || !streq((*slot).node_callback.interface, interface) {
            continue;
        }
        let mut error = ErrorBuf::new();
        let mut u = ptr::null_mut();
        let r = check!(node_vtable_get_userdata(
            bus,
            path,
            slot,
            &mut u,
            error.out()
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        if r == 0 {
            continue;
        }
        *found_interface = true;
        let properties = match changed_properties(bus, prefix, interface, slot, names) {
            Ok(properties) => properties,
            Err(r) => return r,
        };
        for v in properties {
            // For these only the name is sent, so whoever wants the value has to ask.
            if sd_bus_vtable::flags(v) & SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION != 0 {
                invalidated.push((*v).x.property.member);
                continue;
            }
            has_changing = true;
            check!(vtable_append_one_property(
                bus,
                m.0,
                (*m.0).path,
                slot,
                v,
                u,
                error.out()
            ));
            if (*bus).nodes_modified {
                return 0;
            }
        }
    });
    if invalidated.is_empty() && !has_changing {
        return 0;
    }
    check!(sd_bus_message_close_container(m.0));
    check!(open_container(m.0, SD_BUS_TYPE_ARRAY, c"s"));
    for name in invalidated {
        check!(sd_bus_message_append(m.0, c"s".as_ptr(), name));
    }
    check!(sd_bus_message_close_container(m.0));
    check!(sd_bus_send(bus, m.0, ptr::null_mut()));
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_properties_changed_strv(
    bus: *mut sd_bus,
    path: *const c_char,
    interface: *const c_char,
    names: *mut *mut c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(interface_name_is_valid(interface), -EINVAL);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    // No list is for all properties, and an empty one for none.
    if !names.is_null() && (*names).is_null() {
        return 0;
    }
    let _dont_destroy = Owned(sd_bus_ref(bus));
    let mut found_interface = false;
    loop {
        (*bus).nodes_modified = false;
        let mut emit = |prefix, require_fallback| {
            emit_properties_changed_on_interface(
                bus,
                prefix,
                path,
                interface,
                require_fallback,
                &mut found_interface,
                names,
            )
        };
        let mut r = emit(path, false);
        for prefix in object_path_prefixes(path) {
            if r != 0 || (*bus).nodes_modified {
                break;
            }
            r = emit(prefix.as_ptr(), true);
        }
        if r != 0 {
            return r;
        }
        if !(*bus).nodes_modified {
            return if found_interface { 0 } else { -ENOENT };
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_properties_changed(
    bus: *mut sd_bus,
    path: *const c_char,
    interface: *const c_char,
    name: *const c_char,
    args: ...
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(interface_name_is_valid(interface), -EINVAL);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if name.is_null() {
        return 0;
    }
    let names = strings(name, args);
    sd_bus_emit_properties_changed_strv(bus, path, interface, names.0)
}

/// The path of the object manager that is responsible for a path, and whether that is the path itself.
unsafe fn find_parent_object_manager(
    bus: *mut sd_bus,
    path: *const c_char,
) -> Option<(Box<CStr>, bool)> {
    let mut n = find_node(bus, path);
    let path_has_object_manager = !n.is_null() && !(*n).object_managers.is_null();
    if n.is_null() {
        n = object_path_prefixes(path)
            .map(|prefix| find_node(bus, prefix.as_ptr()))
            .find(|n| !n.is_null())
            .unwrap_or(ptr::null_mut());
    }
    while !n.is_null() && (*n).object_managers.is_null() {
        n = (*n).parent;
    }
    // A copy, since the node may go away while the signal is made.
    (!n.is_null()).then(|| (boxed((*n).path), path_has_object_manager))
}

/// Interfaces that a child has are not taken from its parents as well.
type Seen = BTreeSet<Box<CStr>>;

/// For each vtable of the node `prefix` that has the object. Returns whether there was one.
unsafe fn interfaces_added_append(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    seen: &mut Seen,
    prefix: *const c_char,
    path: *const c_char,
    require_fallback: bool,
) -> c_int {
    let n = find_node(bus, prefix);
    if n.is_null() {
        return 0;
    }
    let mut previous_interface: *const c_char = ptr::null();
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        if !applies(slot, require_fallback) {
            continue;
        }
        let mut error = ErrorBuf::new();
        let mut u = ptr::null_mut();
        let r = check!(node_vtable_get_userdata(
            bus,
            path,
            slot,
            &mut u,
            error.out()
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        if r == 0 {
            continue;
        }
        let interface = (*slot).node_callback.interface;
        if !streq_ptr(interface, previous_interface) {
            if !seen.insert(boxed(interface)) {
                continue;
            }
            if !previous_interface.is_null() {
                check!(sd_bus_message_close_container(m));
                check!(sd_bus_message_close_container(m));
            }
            check!(open_container(m, SD_BUS_TYPE_DICT_ENTRY, c"sa{sv}"));
            check!(sd_bus_message_append(m, c"s".as_ptr(), interface));
            check!(open_container(m, SD_BUS_TYPE_ARRAY, c"{sv}"));
            previous_interface = interface;
        }
        check!(vtable_append_all_properties(
            bus,
            m,
            path,
            slot,
            u,
            error.out()
        ));
        if (*bus).nodes_modified {
            return 0;
        }
    });
    if !previous_interface.is_null() {
        check!(sd_bus_message_close_container(m));
        check!(sd_bus_message_close_container(m));
    }
    0
}

unsafe fn interfaces_removed_append(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    seen: &mut Seen,
    prefix: *const c_char,
    path: *const c_char,
    require_fallback: bool,
) -> c_int {
    let n = find_node(bus, prefix);
    if n.is_null() {
        return 0;
    }
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        let interface = (*slot).node_callback.interface;
        if !applies(slot, require_fallback) || seen.contains(CStr::from_ptr(interface)) {
            continue;
        }
        let mut error = ErrorBuf::new();
        let mut u = ptr::null_mut();
        let r = check!(node_vtable_get_userdata(
            bus,
            path,
            slot,
            &mut u,
            error.out()
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        if r > 0 {
            seen.insert(boxed(interface));
            check!(sd_bus_message_append(m, c"s".as_ptr(), interface));
        }
    });
    0
}

type Append = unsafe fn(
    *mut sd_bus,
    *mut sd_bus_message,
    &mut Seen,
    *const c_char,
    *const c_char,
    bool,
) -> c_int;

/// All interfaces of an object: those that every object has, those of the object, and those that its parents have for it.
unsafe fn append_all(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    path: *const c_char,
    append: Append,
) -> c_int {
    let mut seen = Seen::new();
    check!(append(bus, m, &mut seen, path, path, false));
    for prefix in object_path_prefixes(path) {
        if (*bus).nodes_modified {
            break;
        }
        check!(append(bus, m, &mut seen, prefix.as_ptr(), path, true));
    }
    0
}

/// A signal of the object manager about `path`, which `append` completes. It is made anew as long as the nodes change meanwhile.
unsafe fn emit_object_manager_signal(
    bus: *mut sd_bus,
    path: *const c_char,
    member: &CStr,
    contents: &CStr,
    append: impl Fn(*mut sd_bus, *mut sd_bus_message, bool) -> c_int,
) -> c_int {
    let Some((object_manager, path_has_object_manager)) = find_parent_object_manager(bus, path)
    else {
        return -ESRCH;
    };
    let _dont_destroy = Owned(sd_bus_ref(bus));
    loop {
        (*bus).nodes_modified = false;
        let mut m = Owned::NULL;
        check!(sd_bus_message_new_signal(
            bus,
            m.out(),
            object_manager.as_ptr(),
            OBJECT_MANAGER.as_ptr(),
            member.as_ptr()
        ));
        check!(sd_bus_message_append_basic(
            m.0,
            SD_BUS_TYPE_OBJECT_PATH as c_char,
            path.cast()
        ));
        check!(open_container(m.0, SD_BUS_TYPE_ARRAY, contents));
        check!(append(bus, m.0, path_has_object_manager));
        if (*bus).nodes_modified {
            continue;
        }
        check!(sd_bus_message_close_container(m.0));
        return sd_bus_send(bus, m.0, ptr::null_mut());
    }
}

macro_rules! resolve_for_signal {
    ($bus:ident, $path:ident) => {{
        let bus = resolve!($bus);
        assert_return!(object_path_is_valid($path), -EINVAL);
        same_origin!(bus);
        if !(*bus).state.is_open() {
            return -ENOTCONN;
        }
        bus
    }};
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_object_added(bus: *mut sd_bus, path: *const c_char) -> c_int {
    let bus = resolve_for_signal!(bus, path);
    emit_object_manager_signal(
        bus,
        path,
        c"InterfacesAdded",
        c"{sa{sv}}",
        |bus, m, path_has_object_manager| {
            check!(append_builtin_interfaces(m, path_has_object_manager));
            append_all(bus, m, path, interfaces_added_append)
        },
    )
}

/// The object still has to be found, but nobody asks for its properties.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_object_removed(
    bus: *mut sd_bus,
    path: *const c_char,
) -> c_int {
    let bus = resolve_for_signal!(bus, path);
    emit_object_manager_signal(
        bus,
        path,
        c"InterfacesRemoved",
        c"s",
        |bus, m, path_has_object_manager| {
            for interface in [PEER, INTROSPECTABLE, PROPERTIES] {
                check!(sd_bus_message_append(m, c"s".as_ptr(), interface.as_ptr()));
            }
            if path_has_object_manager {
                check!(sd_bus_message_append(
                    m,
                    c"s".as_ptr(),
                    OBJECT_MANAGER.as_ptr()
                ));
            }
            append_all(bus, m, path, interfaces_removed_append)
        },
    )
}

/// The name and the properties of one interface. 0 if the node does not have it for this path.
unsafe fn interfaces_added_append_one_prefix(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    prefix: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    require_fallback: bool,
) -> c_int {
    let n = find_node(bus, prefix);
    if n.is_null() {
        return 0;
    }
    let mut error = ErrorBuf::new();
    let mut found_interface = false;
    list_foreach!(callbacks_next, slot, (*n).vtables, {
        if !applies(slot, require_fallback) || !streq((*slot).node_callback.interface, interface) {
            continue;
        }
        let mut u = ptr::null_mut();
        let r = check!(node_vtable_get_userdata(
            bus,
            path,
            slot,
            &mut u,
            error.out()
        ));
        if (*bus).nodes_modified {
            return 0;
        }
        if r == 0 {
            continue;
        }
        if !found_interface {
            check!(sd_bus_message_append(m, c"s".as_ptr(), interface));
            check!(open_container(m, SD_BUS_TYPE_ARRAY, c"{sv}"));
            found_interface = true;
        }
        check!(vtable_append_all_properties(
            bus,
            m,
            path,
            slot,
            u,
            error.out()
        ));
        if (*bus).nodes_modified {
            return 0;
        }
    });
    if found_interface {
        check!(sd_bus_message_close_container(m));
    }
    found_interface.into()
}

unsafe fn interfaces_added_append_one(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    path: *const c_char,
    interface: *const c_char,
) -> c_int {
    let mut r = interfaces_added_append_one_prefix(bus, m, path, path, interface, false);
    for prefix in object_path_prefixes(path) {
        if r != 0 || (*bus).nodes_modified {
            break;
        }
        r = interfaces_added_append_one_prefix(bus, m, prefix.as_ptr(), path, interface, true);
    }
    if r == 0 && !(*bus).nodes_modified {
        return -ENOENT;
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_interfaces_added_strv(
    bus: *mut sd_bus,
    path: *const c_char,
    interfaces: *mut *mut c_char,
) -> c_int {
    let bus = resolve_for_signal!(bus, path);
    if interfaces.is_null() || (*interfaces).is_null() {
        return 0;
    }
    emit_object_manager_signal(bus, path, c"InterfacesAdded", c"{sa{sv}}", |bus, m, _| {
        for interface in strv_iter(interfaces) {
            assert_return!(interface_name_is_valid(interface), -EINVAL);
            check!(open_container(m, SD_BUS_TYPE_DICT_ENTRY, c"sa{sv}"));
            check!(interfaces_added_append_one(bus, m, path, interface));
            if (*bus).nodes_modified {
                break;
            }
            check!(sd_bus_message_close_container(m));
        }
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_interfaces_added(
    bus: *mut sd_bus,
    path: *const c_char,
    interface: *const c_char,
    args: ...
) -> c_int {
    let bus = resolve_for_signal!(bus, path);
    let interfaces = strings(interface, args);
    sd_bus_emit_interfaces_added_strv(bus, path, interfaces.0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_interfaces_removed_strv(
    bus: *mut sd_bus,
    path: *const c_char,
    interfaces: *mut *mut c_char,
) -> c_int {
    let bus = resolve_for_signal!(bus, path);
    if interfaces.is_null() || (*interfaces).is_null() {
        return 0;
    }
    emit_object_manager_signal(bus, path, c"InterfacesRemoved", c"s", |_, m, _| {
        for interface in strv_iter(interfaces) {
            check!(sd_bus_message_append(m, c"s".as_ptr(), interface));
        }
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_interfaces_removed(
    bus: *mut sd_bus,
    path: *const c_char,
    interface: *const c_char,
    args: ...
) -> c_int {
    let bus = resolve_for_signal!(bus, path);
    let interfaces = strings(interface, args);
    sd_bus_emit_interfaces_removed_strv(bus, path, interfaces.0)
}
