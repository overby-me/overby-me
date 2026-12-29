//! What happens with a connection: messages, callbacks, and its end.

use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use sd_basic::fd_util::safe_close;
use sd_basic::time::{USEC_INFINITY, now};

use super::call::varlink_handle_upgrade_fds;
use super::server::{Method, varlink_detach_server};
use super::service::{get_info, get_interface_description};
use super::{
    EBUSY, ERROR_DISCONNECTED, ERROR_EXPECTED_MORE, ERROR_EXPECTED_UPGRADE, ERROR_METHOD_NOT_FOUND,
    ERROR_PROTOCOL, ERROR_TIMEOUT, Link, METHOD_MORE, METHOD_ONEWAY, METHOD_UPGRADE,
    REPLY_CONTINUES, REPLY_ERROR, REPLY_LOCAL, Sentinel, State, check_connected, sd_varlink,
    sd_varlink_detach_event, sd_varlink_error, sd_varlink_error_errno,
    sd_varlink_error_invalid_parameter_name, varlink_clear, varlink_clear_current, varlink_error,
    varlink_phase, varlink_reply,
};
use crate::ffi::{assert_return, put};
use crate::sd_event::{SD_EVENT_OFF, SD_EVENT_ON, sd_event_source_set_enabled};
use crate::sd_json::{
    BOOLEAN, CResult, EINVAL, MAGIC_EMPTY_OBJECT, NULL, OBJECT, Ptr, STRING, Variant, code,
    has_type, not_reached, object, sd_json_variant_boolean, sd_json_variant_by_index,
    sd_json_variant_by_key, sd_json_variant_elements, sd_json_variant_sensitive,
    sd_json_variant_set_field, sd_json_variant_string,
};
use crate::sd_varlink_idl::{REQUIRES_UPGRADE, validate_method_call};

/// What a step did: true if the caller shall go on with the first one again.
type Step = CResult<bool>;

unsafe fn varlink_test_disconnect(v: *mut sd_varlink) -> bool {
    let due = (*v).state.is_alive() && (*v).stream.should_disconnect(varlink_phase(v));
    if due {
        (*v).state = State::PendingDisconnect;
    }
    due
}

unsafe fn varlink_read(v: *mut sd_varlink) -> Step {
    match (*v).state {
        State::AwaitingReply
        | State::AwaitingReplyMore
        | State::Calling
        | State::Collecting
        | State::IdleServer
            if (*v).current.is_null() =>
        {
            (*v).stream.read()
        }
        _ => Ok(false),
    }
}

unsafe fn varlink_parse_message(v: *mut sd_varlink) -> Step {
    if !(*v).current.is_null() {
        return Ok(false);
    }
    let current = (*v).current.as_mut_ptr();
    if !(*v).stream.parse(current)? {
        return Ok(false);
    }
    if (*v).stream.input_sensitive {
        sd_json_variant_sensitive(sd_json_variant_by_key(*current, c"parameters".as_ptr()));
    }
    Ok(true)
}

unsafe fn varlink_test_timeout(v: *mut sd_varlink) -> bool {
    let deadline = (*v).stream.deadline(varlink_phase(v));
    let due = deadline != USEC_INFINITY && now(libc::CLOCK_MONOTONIC) >= deadline;
    if due {
        (*v).state = State::PendingTimeout;
    }
    due
}

unsafe fn dispatch_local_error(v: *mut sd_varlink, error: &CStr) {
    if let Some(callback) = (*v).reply_callback {
        callback(
            v,
            MAGIC_EMPTY_OBJECT,
            error.as_ptr(),
            REPLY_ERROR | REPLY_LOCAL,
            (*v).userdata,
        );
    }
}

/// Tells the callback why this is the end.
unsafe fn fail(v: *mut sd_varlink, state: State, error: &CStr) {
    (*v).state = state;
    dispatch_local_error(v, error);
    sd_varlink_close(v);
}

unsafe fn varlink_dispatch_timeout(v: *mut sd_varlink) -> bool {
    let due = (*v).state == State::PendingTimeout;
    if due {
        fail(v, State::ProcessingTimeout, ERROR_TIMEOUT);
    }
    due
}

unsafe fn varlink_dispatch_disconnect(v: *mut sd_varlink) -> bool {
    let due = (*v).state == State::PendingDisconnect;
    if due {
        fail(v, State::ProcessingDisconnect, ERROR_DISCONNECTED);
    }
    due
}

/// Keys and values of the current message, or nothing if it is no object.
unsafe fn members<'a>(message: Ptr) -> Option<Vec<(&'a CStr, Ptr)>> {
    has_type(message, OBJECT).then(|| {
        (0..sd_json_variant_elements(message))
            .step_by(2)
            .map(|i| {
                let key = sd_json_variant_string(sd_json_variant_by_index(message, i));
                (
                    CStr::from_ptr(key),
                    sd_json_variant_by_index(message, i + 1),
                )
            })
            .collect()
    })
}

/// Takes the field if it is there for the first time, and is an object or null.
unsafe fn take_parameters(parameters: &mut Variant, e: Ptr) -> Option<()> {
    let valid = parameters.is_null() && (has_type(e, OBJECT) || has_type(e, NULL));
    valid.then(|| *parameters = Variant::new_ref(e))
}

/// To the receiver it is all the same whether there are none, `null`, or an empty object.
unsafe fn normalize_parameters(parameters: &mut Variant) -> bool {
    let none = parameters.is_null() || has_type(parameters.as_ptr(), NULL);
    if none {
        *parameters = Variant::new_ref(MAGIC_EMPTY_OBJECT);
    }
    none
}

struct IncomingReply {
    parameters: Variant,
    error: Variant,
    flags: i64,
}

unsafe fn parse_reply(message: Ptr) -> Option<IncomingReply> {
    let mut reply = IncomingReply {
        parameters: Variant::NULL,
        error: Variant::NULL,
        flags: 0,
    };
    for (k, e) in members(message)? {
        match k.to_bytes() {
            b"error" if reply.error.is_null() && has_type(e, STRING) => {
                reply.error = Variant::new_ref(e);
                reply.flags |= REPLY_ERROR;
            }
            b"parameters" => take_parameters(&mut reply.parameters, e)?,
            b"continues" if reply.flags & REPLY_CONTINUES == 0 && has_type(e, BOOLEAN) => {
                if sd_json_variant_boolean(e) != 0 {
                    reply.flags |= REPLY_CONTINUES;
                }
            }
            _ => return None,
        }
    }
    Some(reply)
}

unsafe fn varlink_dispatch_reply(v: *mut sd_varlink) -> Step {
    let state = (*v).state;
    let more_expected = matches!(state, State::AwaitingReplyMore | State::Collecting);
    if !(more_expected || matches!(state, State::AwaitingReply | State::Calling))
        || (*v).current.is_null()
    {
        return Ok(false);
    }
    assert!((*v).n_pending > 0, "a reply without a call");

    let reply = parse_reply((*v).current.as_ptr()).filter(|reply| {
        // Only if we asked for it, and an error is the last one.
        reply.flags & REPLY_CONTINUES == 0 || (more_expected && reply.error.is_null())
    });
    let Some(mut reply) = reply else {
        fail(v, State::ProcessingFailure, ERROR_PROTOCOL);
        return Ok(true);
    };
    if normalize_parameters(&mut reply.parameters) {
        let r = sd_json_variant_set_field(
            (*v).current.as_mut_ptr(),
            c"parameters".as_ptr(),
            reply.parameters.as_ptr(),
        );
        if r < 0 {
            fail(v, State::ProcessingFailure, ERROR_PROTOCOL);
            return Ok(true);
        }
    }
    (*v).current_reply_flags = reply.flags;

    match state {
        State::Collecting => (*v).state = State::CollectingReply,
        State::Calling => (*v).state = State::Called,
        _ => {
            (*v).state = State::ProcessingReply;
            if let Some(callback) = (*v).reply_callback {
                callback(
                    v,
                    reply.parameters.as_ptr(),
                    sd_json_variant_string(reply.error.as_ptr()),
                    reply.flags,
                    (*v).userdata,
                );
            }
            varlink_clear_current(v);
            if (*v).state == State::ProcessingReply {
                assert!((*v).n_pending > 0, "a reply without a call");
                if reply.flags & REPLY_CONTINUES != 0 {
                    (*v).state = State::AwaitingReplyMore;
                } else {
                    (*v).n_pending -= 1;
                    (*v).state = if (*v).n_pending == 0 {
                        State::IdleClient
                    } else {
                        State::AwaitingReply
                    };
                }
            }
        }
    }
    Ok(true)
}

/// The callback set a sentinel and returned.
unsafe fn dispatch_sentinel(v: *mut sd_varlink) -> CResult {
    if !(*v).previous.is_null() {
        // So this was the last one.
        let p = &mut *v;
        p.stream.enqueue(p.previous.as_ptr(), &mut p.previous_fds)?;
        p.previous = Variant::NULL;
        p.state = State::ProcessedMethod;
        return Ok(());
    }
    match std::mem::replace(&mut (*v).sentinel, Sentinel::None) {
        Sentinel::Error(id) => {
            // This returns the errno for the ID in any case. Whether it was sent shows in the state.
            let r = sd_varlink_error(v, id.as_ptr(), ptr::null_mut());
            if (*v).state == State::ProcessedMethod || r >= 0 {
                Ok(())
            } else {
                Err(r)
            }
        }
        _ => varlink_reply(v, ptr::null_mut()).map(drop),
    }
}

struct IncomingCall {
    /// A part of the message
    method: *const c_char,
    parameters: Variant,
    flags: i64,
}

unsafe fn parse_call(message: Ptr) -> Option<IncomingCall> {
    let mut call = IncomingCall {
        method: ptr::null(),
        parameters: Variant::NULL,
        flags: 0,
    };
    for (k, e) in members(message)? {
        let flag = match k.to_bytes() {
            b"method" if call.method.is_null() && has_type(e, STRING) => {
                call.method = sd_json_variant_string(e);
                continue;
            }
            b"parameters" => {
                take_parameters(&mut call.parameters, e)?;
                continue;
            }
            b"oneway" => METHOD_ONEWAY,
            b"more" => METHOD_MORE,
            b"upgrade" => METHOD_UPGRADE,
            _ => return None,
        };
        // Only one of them can be set, and only last.
        if call.flags != 0 || !has_type(e, BOOLEAN) {
            return None;
        }
        if sd_json_variant_boolean(e) != 0 {
            call.flags = flag;
        }
    }
    normalize_parameters(&mut call.parameters);
    (!call.method.is_null()).then_some(call)
}

/// Whether the call is as the interface says. If not, the client was told.
unsafe fn check_call(v: *mut sd_varlink, call: &IncomingCall) -> CResult<bool> {
    let Some(symbol) = (*(*v).server).symbol(CStr::from_ptr(call.method)) else {
        return Ok(true);
    };
    let upgrade = call.flags & METHOD_UPGRADE != 0;
    let Err(invalid) = validate_method_call(
        symbol,
        call.parameters.as_ptr(),
        call.flags & METHOD_MORE != 0,
        upgrade,
    ) else {
        return Ok(true);
    };
    let mut r = 0;
    if invalid.error == -libc::EBADE {
        if (*v).state == State::ProcessingMethod {
            let id = if (*symbol).symbol_flags & REQUIRES_UPGRADE != 0 && !upgrade {
                ERROR_EXPECTED_UPGRADE
            } else {
                ERROR_EXPECTED_MORE
            };
            r = sd_varlink_error(v, id.as_ptr(), ptr::null_mut());
        }
    } else if (*v).state.wants_reply() {
        r = sd_varlink_error_invalid_parameter_name(v, invalid.field);
    }
    // They return an errno for the ID also if they worked.
    if r < 0 && (*v).state.wants_reply() {
        return Err(r);
    }
    Ok(false)
}

/// Calls the callback, and makes up for what it did not do.
unsafe fn run_callback(v: *mut sd_varlink, call: &IncomingCall, method: Method) -> CResult {
    let r = method(v, call.parameters.as_ptr(), call.flags, (*v).userdata);
    if !(*v).state.wants_reply() {
        assert!((*v).previous.is_null(), "a reply was held back");
        return Ok(());
    }
    let r = if r < 0 {
        let r = sd_varlink_error_errno(v, r);
        if r < 0 { Err(r) } else { Ok(()) }
    } else if (*v).sentinel.is_set() {
        dispatch_sentinel(v)
    } else {
        assert!((*v).previous.is_null(), "a reply was held back");
        // Only the server and sd_varlink_process() have a reference, so nobody will reply later either.
        if (*v).n_ref <= 2 {
            return Err(-libc::EPROTO);
        }
        Ok(())
    };
    // See check_call().
    r.or_else(|e| {
        if (*v).state.wants_reply() {
            Err(e)
        } else {
            Ok(())
        }
    })
}

unsafe fn run_method(v: *mut sd_varlink, call: &IncomingCall) -> CResult {
    let name = CStr::from_ptr(call.method);
    let method = (*(*v).server)
        .method(name)
        .or_else(|| match name.to_bytes() {
            b"org.varlink.service.GetInfo" => Some(get_info as Method),
            b"org.varlink.service.GetInterfaceDescription" => {
                Some(get_interface_description as Method)
            }
            _ => None,
        });
    if let Some(method) = method {
        if check_call(v, call)? {
            run_callback(v, call, method)?;
        }
        return Ok(());
    }
    if (*v).state.wants_reply() {
        let name = Variant::string(name)?;
        let parameters = object(&[(c"method", name.as_ptr())])?;
        let r = varlink_error(v, ERROR_METHOD_NOT_FOUND, parameters.as_ptr());
        if r < 0 && (*v).state.wants_reply() {
            return Err(r);
        }
    }
    Ok(())
}

unsafe fn varlink_dispatch_method(v: *mut sd_varlink) -> Step {
    if (*v).state != State::IdleServer || (*v).current.is_null() {
        return Ok(false);
    }
    let Some(call) = parse_call((*v).current.as_ptr()) else {
        fail(v, State::ProcessingFailure, ERROR_PROTOCOL);
        return Err(EINVAL);
    };
    (*v).state = match call.flags {
        METHOD_MORE => State::ProcessingMethodMore,
        METHOD_ONEWAY => State::ProcessingMethodOneway,
        METHOD_UPGRADE => State::ProcessingMethodUpgrade,
        _ => State::ProcessingMethod,
    };
    assert!(!(*v).server.is_null(), "a call of a client");
    (*v).stream.bounded_reads = call.flags & METHOD_UPGRADE != 0 || (*(*v).server).is_upgradable();

    if let Err(e) = run_method(v, &call) {
        fail(v, State::ProcessingFailure, ERROR_PROTOCOL);
        return Err(e);
    }

    (*v).state = match (*v).state {
        State::ProcessedMethod | State::ProcessingMethodOneway => {
            varlink_clear_current(v);
            State::IdleServer
        }
        // The reply comes later.
        State::ProcessingMethod => State::PendingMethod,
        State::ProcessingMethodMore => State::PendingMethodMore,
        State::ProcessingMethodUpgrade => State::PendingMethodUpgrade,
        // As soon as everything is sent.
        State::ProcessedMethodUpgrade => {
            varlink_clear_current(v);
            State::Upgrading
        }
        State::Disconnected => State::Disconnected,
        _ => not_reached(),
    };
    Ok(true)
}

unsafe fn varlink_dispatch_upgrade(v: *mut sd_varlink) -> Step {
    if (*v).state != State::Upgrading || (*v).stream.has_buffered_output()? {
        return Ok(false);
    }
    // The loop must not watch them anymore.
    sd_varlink_detach_event(v);
    let (mut input_fd, mut output_fd) = (-libc::EBADF, -libc::EBADF);
    let r = varlink_handle_upgrade_fds(v, &raw mut input_fd, &raw mut output_fd);
    sd_varlink_close(v);
    let callback = r.and_then(|()| (*v).upgrade_callback.ok_or(-libc::ENOPKG));
    match callback {
        Ok(callback) => {
            let r = callback(v, input_fd, output_fd, (*v).userdata);
            if r < 0 { Err(r) } else { Ok(true) }
        }
        Err(e) => {
            safe_close(input_fd);
            safe_close(output_fd);
            Err(e)
        }
    }
}

unsafe fn varlink_step(v: *mut sd_varlink) -> Step {
    let written = (*v).state.is_alive() && (*v).stream.write(varlink_phase(v))?;
    Ok(written
        || varlink_dispatch_upgrade(v)?
        || varlink_dispatch_reply(v)?
        || varlink_dispatch_method(v)?
        || varlink_parse_message(v)?
        || varlink_read(v)?
        || varlink_test_disconnect(v)
        || varlink_dispatch_disconnect(v)
        || varlink_test_timeout(v)
        || varlink_dispatch_timeout(v))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_process(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if let Err(e) = check_connected(v) {
        return e;
    }
    let _link = Link::new_ref(v);
    let mut r = varlink_step(v);
    if let Ok(progress) = r
        && !(*v).defer_event_source.is_null()
    {
        // If there was something to do there may be more, without another event.
        let enabled = if progress { SD_EVENT_ON } else { SD_EVENT_OFF };
        let q = sd_event_source_set_enabled((*v).defer_event_source, enabled);
        if q < 0 {
            r = Err(q);
        }
    }
    if r.is_err() {
        if (*v).state.is_alive() {
            (*v).state = State::PendingDisconnect;
        } else {
            sd_varlink_close(v);
        }
    }
    code(r.map(c_int::from))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_dispatch_again(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if let Err(e) = check_connected(v) {
        return e;
    }
    if !(*v).state.is_pending_method() {
        return EBUSY;
    }
    (*v).state = State::IdleServer;
    sd_event_source_set_enabled((*v).defer_event_source, SD_EVENT_ON).min(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_wait(v: *mut sd_varlink, timeout: u64) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(
        check_connected(v)
            .and_then(|()| (*v).stream.wait(varlink_phase(v), timeout).map(c_int::from)),
    )
}

/// Whether something was sent.
unsafe fn varlink_flush(v: *mut sd_varlink) -> CResult<bool> {
    check_connected(v)?;
    varlink_flush_stream(v)
}

pub(super) unsafe fn varlink_flush_stream(v: *mut sd_varlink) -> CResult<bool> {
    let mut written = false;
    while (*v).stream.has_buffered_output()? {
        if (*v).stream.write(varlink_phase(v))? {
            written = true;
        } else {
            (*v).stream.wait(varlink_phase(v), USEC_INFINITY)?;
        }
    }
    Ok(written)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_flush(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(varlink_flush(v).map(c_int::from))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_close(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).state == State::Disconnected {
        return 0;
    }
    let connected = (*v).state != State::New;
    (*v).state = State::Disconnected;
    // The server may have had the last reference.
    let _link = Link::new_ref(v);
    varlink_detach_server(v, connected);
    varlink_clear(v);
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_close_unref(v: *mut sd_varlink) -> *mut sd_varlink {
    if v.is_null() {
        return v;
    }
    sd_varlink_close(v);
    super::sd_varlink_unref(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_flush_close_unref(v: *mut sd_varlink) -> *mut sd_varlink {
    if v.is_null() {
        return v;
    }
    sd_varlink_flush(v);
    sd_varlink_close_unref(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_current_method(
    v: *mut sd_varlink,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    let method = sd_json_variant_string(sd_json_variant_by_key(
        (*v).current.as_ptr(),
        c"method".as_ptr(),
    ));
    if method.is_null() {
        return -libc::ENODATA;
    }
    put(ret, method);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_current_parameters(
    v: *mut sd_varlink,
    ret: *mut Ptr,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).current.is_null() {
        return -libc::ENODATA;
    }
    if !ret.is_null() {
        let mut p = Variant::new_ref(sd_json_variant_by_key(
            (*v).current.as_ptr(),
            c"parameters".as_ptr(),
        ));
        normalize_parameters(&mut p);
        ret.write(p.into_raw());
    }
    0
}
