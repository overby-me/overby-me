//! `bus-convenience.c`

use std::ffi::{CStr, VaList, c_char, c_int, c_void};
use std::ptr;

use super::bus::*;
use super::control::{sd_bus_get_name_creds, sd_bus_get_owner_creds};
use super::creds::*;
use super::error::*;
use super::internal::*;
use super::message::*;
use super::process::*;
use super::signature::*;
use super::types::*;
use super::util::*;

const PROPERTIES: &CStr = c"org.freedesktop.DBus.Properties";

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_send(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).bus.is_null(), -EINVAL);
    same_origin!((*m).bus);
    sd_bus_send((*m).bus, m, ptr::null_mut())
}

/// Without types there are no arguments.
unsafe fn append(m: *mut sd_bus_message, types: *const c_char, ap: VaList<'_>) -> c_int {
    if types.is_null() {
        0
    } else {
        sd_bus_message_appendv(m, types, ap)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_signal_tov(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    types: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_signal_to(
        bus,
        m.out(),
        destination,
        path,
        interface,
        member
    ));
    check!(append(m.0, types, ap));
    sd_bus_send(bus, m.0, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_signal_to(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_emit_signal_tov(bus, destination, path, interface, member, types, args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_signalv(
    bus: *mut sd_bus,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    types: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    sd_bus_emit_signal_tov(bus, ptr::null(), path, interface, member, types, ap)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_emit_signal(
    bus: *mut sd_bus,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_emit_signalv(bus, path, interface, member, types, args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_call_method_asyncv(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
    types: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_method_call(
        bus,
        m.out(),
        destination,
        path,
        interface,
        member
    ));
    check!(append(m.0, types, ap));
    sd_bus_call_async(bus, ret_slot, m.0, callback, userdata, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_call_method_async(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_call_method_asyncv(
        bus,
        ret_slot,
        destination,
        path,
        interface,
        member,
        callback,
        userdata,
        types,
        args,
    )
}

/// What functions with a `sd_bus_error` begin with.
macro_rules! resolve_or_set_error {
    ($bus:ident, $error:expr) => {{
        bus_assert_return!(!$bus.is_null(), -EINVAL, $error);
        let bus = bus_resolve($bus);
        bus_assert_return!(!bus.is_null(), -ENOPKG, $error);
        bus
    }};
}

/// Returns from the function if the result is negative, after the error was set.
macro_rules! check_or_set {
    ($error:expr, $call:expr) => {{
        let r = $call;
        if r < 0 {
            return sd_bus_error_set_errno($error, r);
        }
        r
    }};
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_call_methodv(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    ret_reply: *mut *mut sd_bus_message,
    types: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let bus = resolve_or_set_error!(bus, reterr_error);
    bus_assert_return!(!bus_origin_changed(bus), -ECHILD, reterr_error);
    if !(*bus).state.is_open() {
        return sd_bus_error_set_errno(reterr_error, -ENOTCONN);
    }
    let mut m = Owned::NULL;
    check_or_set!(
        reterr_error,
        sd_bus_message_new_method_call(bus, m.out(), destination, path, interface, member)
    );
    check_or_set!(reterr_error, append(m.0, types, ap));
    sd_bus_call(bus, m.0, 0, reterr_error, ret_reply)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_call_method(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    ret_reply: *mut *mut sd_bus_message,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_call_methodv(
        bus,
        destination,
        path,
        interface,
        member,
        reterr_error,
        ret_reply,
        types,
        args,
    )
}

/// What replies begin with: 0 if nobody waits for one.
macro_rules! check_call {
    ($call:expr) => {
        check_call!($call, true)
    };
    ($call:expr, $more:expr) => {
        assert_return!(!$call.is_null(), -EINVAL);
        assert_return!((*$call).sealed, -EPERM);
        assert_return!(
            (*(*$call).header).type_ == SD_BUS_MESSAGE_METHOD_CALL,
            -EINVAL
        );
        assert_return!($more, -EINVAL);
        assert_return!(!(*$call).bus.is_null(), -EINVAL);
        same_origin!((*$call).bus);
        if !(*(*$call).bus).state.is_open() {
            return -ENOTCONN;
        }
        if (*(*$call).header).flags & BUS_MESSAGE_NO_REPLY_EXPECTED != 0 {
            return 0;
        }
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_returnv(
    call: *mut sd_bus_message,
    types: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    check_call!(call);
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_method_return(call, m.out()));
    check!(append(m.0, types, ap));
    sd_bus_message_send(m.0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_return(
    call: *mut sd_bus_message,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_reply_method_returnv(call, types, args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_error(
    call: *mut sd_bus_message,
    e: *const sd_bus_error,
) -> c_int {
    check_call!(call, sd_bus_error_is_set(e) != 0);
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_method_error(call, m.out(), e));
    sd_bus_message_send(m.0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_errorfv(
    call: *mut sd_bus_message,
    name: *const c_char,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    check_call!(call);
    let mut error = ErrorBuf::new();
    sd_bus_error_setfv(error.out(), name, format, ap);
    sd_bus_reply_method_error(call, error.out())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_errorf(
    call: *mut sd_bus_message,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> c_int {
    sd_bus_reply_method_errorfv(call, name, format, args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_errno(
    call: *mut sd_bus_message,
    error: c_int,
    e: *const sd_bus_error,
) -> c_int {
    check_call!(call);
    if sd_bus_error_is_set(e) != 0 {
        return sd_bus_reply_method_error(call, e);
    }
    let mut berror = ErrorBuf::new();
    sd_bus_error_set_errno(berror.out(), error);
    sd_bus_reply_method_error(call, berror.out())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_errnofv(
    call: *mut sd_bus_message,
    error: c_int,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    check_call!(call);
    let mut berror = ErrorBuf::new();
    sd_bus_error_set_errnofv(berror.out(), error, format, ap);
    sd_bus_reply_method_error(call, berror.out())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_reply_method_errnof(
    call: *mut sd_bus_message,
    error: c_int,
    format: *const c_char,
    args: ...
) -> c_int {
    sd_bus_reply_method_errnofv(call, error, format, args)
}

/// Checks the arguments that all functions for properties have, and asks for the property. `more` are checks that come in between.
macro_rules! get_property {
    (
        $bus:ident, $destination:expr, $path:expr, $interface:expr, $member:expr, $error:expr, $reply:expr, $($more:expr),+
    ) => {{
        let bus = resolve_or_set_error!($bus, $error);
        bus_assert_return!(
            isempty($interface) || interface_name_is_valid($interface),
            -EINVAL,
            $error
        );
        bus_assert_return!(member_name_is_valid($member), -EINVAL, $error);
        $(bus_assert_return!($more, -EINVAL, $error);)+
        bus_assert_return!(!bus_origin_changed(bus), -ECHILD, $error);
        if !(*bus).state.is_open() {
            return sd_bus_error_set_errno($error, -ENOTCONN);
        }
        check!(sd_bus_call_method(
            bus,
            $destination,
            $path,
            PROPERTIES.as_ptr(),
            c"Get".as_ptr(),
            $error,
            $reply.out(),
            c"ss".as_ptr(),
            strempty($interface),
            $member
        ));
    }};
}

const VARIANT: c_char = SD_BUS_TYPE_VARIANT as c_char;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_property(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    ret_reply: *mut *mut sd_bus_message,
    type_: *const c_char,
) -> c_int {
    let mut reply = Owned::NULL;
    get_property!(
        bus,
        destination,
        path,
        interface,
        member,
        reterr_error,
        reply,
        !ret_reply.is_null(),
        signature_is_single(type_, false)
    );
    check_or_set!(
        reterr_error,
        sd_bus_message_enter_container(reply.0, VARIANT, type_)
    );
    *ret_reply = reply.take();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_property_trivial(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    type_: c_char,
    ret: *mut c_void,
) -> c_int {
    let mut reply = Owned::NULL;
    get_property!(
        bus,
        destination,
        path,
        interface,
        member,
        reterr_error,
        reply,
        bus_type_is_trivial(type_ as u8),
        !ret.is_null()
    );
    let contents = [type_, 0];
    check_or_set!(
        reterr_error,
        sd_bus_message_enter_container(reply.0, VARIANT, contents.as_ptr())
    );
    check_or_set!(reterr_error, sd_bus_message_read_basic(reply.0, type_, ret));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_property_string(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    ret: *mut *mut c_char,
) -> c_int {
    let mut reply = Owned::NULL;
    get_property!(
        bus,
        destination,
        path,
        interface,
        member,
        reterr_error,
        reply,
        !ret.is_null()
    );
    check_or_set!(
        reterr_error,
        sd_bus_message_enter_container(reply.0, VARIANT, c"s".as_ptr())
    );
    let mut s: *const c_char = ptr::null();
    check_or_set!(
        reterr_error,
        sd_bus_message_read_basic(reply.0, SD_BUS_TYPE_STRING as c_char, (&raw mut s).cast())
    );
    let n = strdup(s);
    if n.is_null() {
        return sd_bus_error_set_errno(reterr_error, -ENOMEM);
    }
    *ret = n;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_property_strv(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    ret: *mut *mut *mut c_char,
) -> c_int {
    let mut reply = Owned::NULL;
    get_property!(
        bus,
        destination,
        path,
        interface,
        member,
        reterr_error,
        reply,
        !ret.is_null()
    );
    check_or_set!(
        reterr_error,
        sd_bus_message_enter_container(reply.0, VARIANT, ptr::null())
    );
    check_or_set!(reterr_error, sd_bus_message_read_strv(reply.0, ret));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_propertyv(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    type_: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let bus = resolve_or_set_error!(bus, reterr_error);
    bus_assert_return!(
        isempty(interface) || interface_name_is_valid(interface),
        -EINVAL,
        reterr_error
    );
    bus_assert_return!(member_name_is_valid(member), -EINVAL, reterr_error);
    bus_assert_return!(signature_is_single(type_, false), -EINVAL, reterr_error);
    bus_assert_return!(!bus_origin_changed(bus), -ECHILD, reterr_error);
    if !(*bus).state.is_open() {
        return sd_bus_error_set_errno(reterr_error, -ENOTCONN);
    }
    let mut m = Owned::NULL;
    check_or_set!(
        reterr_error,
        sd_bus_message_new_method_call(
            bus,
            m.out(),
            destination,
            path,
            PROPERTIES.as_ptr(),
            c"Set".as_ptr()
        )
    );
    check_or_set!(
        reterr_error,
        sd_bus_message_append(m.0, c"ss".as_ptr(), strempty(interface), member)
    );
    check_or_set!(
        reterr_error,
        sd_bus_message_open_container(m.0, VARIANT, type_)
    );
    check_or_set!(reterr_error, sd_bus_message_appendv(m.0, type_, ap));
    check_or_set!(reterr_error, sd_bus_message_close_container(m.0));
    sd_bus_call(bus, m.0, 0, reterr_error, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_property(
    bus: *mut sd_bus,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    reterr_error: *mut sd_bus_error,
    type_: *const c_char,
    args: ...
) -> c_int {
    sd_bus_set_propertyv(
        bus,
        destination,
        path,
        interface,
        member,
        reterr_error,
        type_,
        args,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_query_sender_creds(
    m: *mut sd_bus_message,
    mask: u64,
    ret: *mut *mut sd_bus_creds,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(!(*m).bus.is_null(), -EINVAL);
    same_origin!((*m).bus);
    assert_return!(!ret.is_null(), -EINVAL);
    let bus = (*m).bus;
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    let c = sd_bus_message_get_creds(m);
    let known = if c.is_null() { 0 } else { (*c).mask };
    if mask & !SD_BUS_CREDS_AUGMENT & !known == 0 {
        *ret = sd_bus_creds_ref(c);
        return 0;
    }
    if !(*m).sender.is_null() && (*bus).bus_client {
        return sd_bus_get_name_creds(bus, (*m).sender, mask, ret);
    }
    // Without a bus in between it is the other end of the socket.
    sd_bus_get_owner_creds(bus, mask, ret)
}

/// Whether the sender is as privileged as we are, or has the capability if it is not negative.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_query_sender_privilege(
    m: *mut sd_bus_message,
    capability: c_int,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(!(*m).bus.is_null(), -EINVAL);
    same_origin!((*m).bus);
    if !(*(*m).bus).state.is_open() {
        return -ENOTCONN;
    }
    let mut mask = SD_BUS_CREDS_UID | SD_BUS_CREDS_EUID;
    if capability >= 0 {
        mask |= SD_BUS_CREDS_EFFECTIVE_CAPS;
    }
    let mut creds = Owned::NULL;
    check!(sd_bus_query_sender_creds(m, mask, creds.out()));
    // What comes from /proc may already be about another process. We never ask for it here, but this is where it would matter.
    let augmented = sd_bus_creds_get_augmented_mask(creds.0);

    let mut know_caps = false;
    if capability >= 0 {
        assert_return!(augmented & SD_BUS_CREDS_EFFECTIVE_CAPS == 0, -EPERM);
        match sd_bus_creds_has_effective_cap(creds.0, capability) {
            0 => know_caps = true,
            1.. => return 1,
            _ => {}
        }
    }

    let our_uid = libc::getuid();
    if our_uid != 0 || !know_caps {
        assert_return!(
            augmented & (SD_BUS_CREDS_UID | SD_BUS_CREDS_EUID) == 0,
            -EPERM
        );
        let mut sender_uid = libc::uid_t::MAX;
        let mut r = sd_bus_creds_get_euid(creds.0, &raw mut sender_uid);
        if r < 0 {
            r = sd_bus_creds_get_uid(creds.0, &raw mut sender_uid);
        }
        if r >= 0 && (sender_uid == our_uid || sender_uid == 0) {
            return 1;
        }
    }
    0
}

/// A match for signals with whatever is not NULL. An error if one of them is not valid.
unsafe fn make_expression(
    sender: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
) -> Result<Owned<c_char>, c_int> {
    assert_return!(
        sender.is_null() || service_name_is_valid(sender),
        Err(-EINVAL)
    );
    assert_return!(path.is_null() || object_path_is_valid(path), Err(-EINVAL));
    assert_return!(
        interface.is_null() || interface_name_is_valid(interface),
        Err(-EINVAL)
    );
    assert_return!(
        member.is_null() || member_name_is_valid(member),
        Err(-EINVAL)
    );
    let mut expression = String::from("type='signal'");
    for (key, value) in [
        ("sender", sender),
        ("path", path),
        ("interface", interface),
        ("member", member),
    ] {
        if !value.is_null() {
            expression += &format!(",{key}='{}'", text(value));
        }
    }
    let expression = to_c(expression);
    if expression.is_null() {
        return Err(-ENOMEM);
    }
    Ok(Owned(expression))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_match_signal(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_slot,
    sender: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    match make_expression(sender, path, interface, member) {
        Ok(expression) => sd_bus_add_match(bus, ret, expression.0, callback, userdata),
        Err(r) => r,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_match_signal_async(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_slot,
    sender: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
    match_callback: sd_bus_message_handler_t,
    install_callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    match make_expression(sender, path, interface, member) {
        Ok(expression) => sd_bus_add_match_async(
            bus,
            ret,
            expression.0,
            match_callback,
            install_callback,
            userdata,
        ),
        Err(r) => r,
    }
}
