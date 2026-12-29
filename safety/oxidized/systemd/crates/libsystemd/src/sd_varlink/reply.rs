//! What a server sends, usually from the callback of a method.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use sd_basic::errno::errno_from_name;

use super::call::{parameters_pair, varlink_enqueue, varlink_handle_upgrade_fds};
use super::process::varlink_flush_stream;
use super::{
    EBUSY, ERROR_DISCONNECTED, ERROR_EXPECTED_MORE, ERROR_EXPECTED_UPGRADE,
    ERROR_INTERFACE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_METHOD_NOT_FOUND,
    ERROR_METHOD_NOT_IMPLEMENTED, ERROR_PERMISSION_DENIED, ERROR_PROTOCOL, ERROR_SYSTEM,
    ERROR_TIMEOUT, State, check_connected, close_many, sd_varlink, sd_varlink_close,
    sd_varlink_detach_event, varlink_clear_current,
};
use crate::ffi::assert_return;
use crate::sd_json::{
    CResult, EINVAL, INTEGER, MAGIC_NULL, MAGIC_TRUE, OBJECT, Ptr, STRING, Variant, build, code,
    has_type, new_integer, object, sd_json_dispatch_field, sd_json_dispatch_full,
    sd_json_variant_by_index, sd_json_variant_by_key, sd_json_variant_elements,
    sd_json_variant_integer, sd_json_variant_set_field, sd_json_variant_string,
};

unsafe fn message(
    first: Option<(&'static CStr, Ptr)>,
    parameters: Ptr,
    last: Option<(&'static CStr, Ptr)>,
) -> CResult<Variant> {
    let pairs: Vec<_> = first
        .into_iter()
        .chain(parameters_pair(parameters))
        .chain(last)
        .collect();
    object(&pairs)
}

/// The final reply or an error was enqueued.
unsafe fn replied(v: *mut sd_varlink) {
    if (*v).state.is_pending_method() {
        // The callback returned a while ago, so the next message can be read.
        varlink_clear_current(v);
        (*v).state = State::IdleServer;
    } else {
        (*v).state = State::ProcessedMethod;
    }
}

/// Sends the reply that was held back, now that there is another one.
unsafe fn enqueue_previous(v: *mut sd_varlink) -> CResult {
    if (*v).previous.is_null() {
        return Ok(());
    }
    let v = &mut *v;
    let r = sd_json_variant_set_field(v.previous.as_mut_ptr(), c"continues".as_ptr(), MAGIC_TRUE);
    if r < 0 {
        return Err(r);
    }
    v.stream.enqueue(v.previous.as_ptr(), &mut v.previous_fds)?;
    v.previous = Variant::NULL;
    Ok(())
}

unsafe fn check_can_reply(v: *mut sd_varlink) -> CResult {
    check_connected(v)?;
    if (*v).state.can_reply() {
        Ok(())
    } else {
        Err(EBUSY)
    }
}

pub(super) unsafe fn varlink_reply(v: *mut sd_varlink, parameters: Ptr) -> CResult<c_int> {
    check_can_reply(v)?;
    let more = matches!(
        (*v).state,
        State::ProcessingMethodMore | State::PendingMethodMore
    );
    let m = message(None, parameters, None)?;
    if more && (*v).sentinel.is_set() {
        enqueue_previous(v)?;
        (*v).previous = m;
        (*v).previous_fds = std::mem::take(&mut (*v).pushed_fds);
        return Ok(1);
    }
    varlink_enqueue(v, &m)?;
    replied(v);
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_reply(v: *mut sd_varlink, parameters: Ptr) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(varlink_reply(v, parameters))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_replyb(v: *mut sd_varlink, mut args: ...) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(build(&mut args).and_then(|p| varlink_reply(v, p.as_ptr())))
}

unsafe fn respond_and_upgrade(v: *mut sd_varlink, parameters: Ptr) -> CResult<c_int> {
    check_connected(v)?;
    if !(*v).state.can_reply() && (*v).state != State::ProcessingMethodOneway {
        return Err(EBUSY);
    }
    let next = match (*v).state {
        State::PendingMethodUpgrade => State::Upgrading,
        State::ProcessingMethodUpgrade => State::ProcessedMethodUpgrade,
        // Nobody asked for it.
        _ => return Err(-libc::EPROTO),
    };
    if (*v).stream.has_buffered_input() {
        // The client did not wait for the reply. What it sent already would be lost.
        return Err(-libc::EBADMSG);
    }
    varlink_enqueue(v, &message(None, parameters, None)?)?;
    if next == State::Upgrading {
        varlink_clear_current(v);
    }
    (*v).state = next;
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_respond_and_upgrade(
    v: *mut sd_varlink,
    parameters: Ptr,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(respond_and_upgrade(v, parameters))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_respond_and_upgradeb(
    v: *mut sd_varlink,
    mut args: ...
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(build(&mut args).and_then(|p| respond_and_upgrade(v, p.as_ptr())))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_reply_and_upgrade(
    v: *mut sd_varlink,
    parameters: Ptr,
    ret_input_fd: *mut c_int,
    ret_output_fd: *mut c_int,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!ret_input_fd.is_null() || !ret_output_fd.is_null(), EINVAL);
    if let Err(e) = respond_and_upgrade(v, parameters) {
        return e;
    }
    // All of the reply has to be out before something else is spoken.
    let r = varlink_flush_stream(v).and_then(|_| {
        sd_varlink_detach_event(v);
        varlink_handle_upgrade_fds(v, ret_input_fd, ret_output_fd)
    });
    sd_varlink_close(v);
    code(r.map(|()| 1))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_reset_fds(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    close_many(&mut (*v).pushed_fds);
    0
}

unsafe fn enqueue_error(v: *mut sd_varlink, error_id: &CStr, parameters: Ptr) -> CResult {
    check_can_reply(v)?;
    enqueue_previous(v)?;
    // Those are of a reply that did not come about.
    close_many(&mut (*v).pushed_fds);
    let id = Variant::string(error_id)?;
    let m = message(Some((c"error", id.as_ptr())), parameters, None)?;
    varlink_enqueue(v, &m)?;
    replied(v);
    Ok(())
}

/// Returns the errno for the error also if it was sent, so that callbacks can return what this returns.
pub(super) unsafe fn varlink_error(v: *mut sd_varlink, error_id: &CStr, parameters: Ptr) -> c_int {
    match enqueue_error(v, error_id, parameters) {
        Ok(()) => sd_varlink_error_to_errno(error_id.as_ptr(), parameters),
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_error(
    v: *mut sd_varlink,
    error_id: *const c_char,
    parameters: Ptr,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!error_id.is_null(), EINVAL);
    varlink_error(v, CStr::from_ptr(error_id), parameters)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_errorb(
    v: *mut sd_varlink,
    error_id: *const c_char,
    mut args: ...
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!error_id.is_null(), EINVAL);
    code(build(&mut args).map(|p| varlink_error(v, CStr::from_ptr(error_id), p.as_ptr())))
}

/// `name` is a string, or NULL for `null`.
unsafe fn invalid_parameter(v: *mut sd_varlink, name: Ptr) -> c_int {
    code(
        object(&[(c"parameter", name)])
            .map(|p| varlink_error(v, ERROR_INVALID_PARAMETER, p.as_ptr())),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_error_invalid_parameter(
    v: *mut sd_varlink,
    parameters: Ptr,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!parameters.is_null(), EINVAL);
    // The name of one, or the parameters of a method that does not expect any.
    if has_type(parameters, STRING) {
        invalid_parameter(v, parameters)
    } else if has_type(parameters, OBJECT) && sd_json_variant_elements(parameters) > 0 {
        invalid_parameter(v, sd_json_variant_by_index(parameters, 0))
    } else {
        EINVAL
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_error_invalid_parameter_name(
    v: *mut sd_varlink,
    name: *const c_char,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if name.is_null() {
        return invalid_parameter(v, MAGIC_NULL);
    }
    match Variant::string(CStr::from_ptr(name)) {
        Ok(name) => invalid_parameter(v, name.as_ptr()),
        Err(e) => e,
    }
}

unsafe extern "C" {
    fn strerrorname_np(errnum: c_int) -> *const c_char;
}

unsafe fn error_errno(v: *mut sd_varlink, error: c_int) -> CResult<c_int> {
    let error = error.wrapping_abs();
    // The numbers, and some of the names, are those of Linux.
    let origin = Variant::string(c"linux")?;
    let number = new_integer(error.into())?;
    let mut pairs = vec![(c"origin", origin.as_ptr()), (c"errno", number.as_ptr())];
    let name = if error == 0 {
        ptr::null()
    } else {
        strerrorname_np(error)
    };
    let name = if name.is_null() {
        Variant::NULL
    } else {
        Variant::string(CStr::from_ptr(name))?
    };
    if !name.is_null() {
        pairs.push((c"errnoName", name.as_ptr()));
    }
    let parameters = object(&pairs)?;
    Ok(varlink_error(v, ERROR_SYSTEM, parameters.as_ptr()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_error_errno(v: *mut sd_varlink, error: c_int) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(error_errno(v, error))
}

unsafe fn varlink_notify(v: *mut sd_varlink, parameters: Ptr) -> CResult<c_int> {
    if (*v).sentinel.is_set() {
        return Err(EINVAL);
    }
    assert!((*v).previous.is_null(), "a reply was held back");
    check_connected(v)?;
    match (*v).state {
        State::ProcessingMethodMore | State::PendingMethodMore => {}
        State::ProcessingMethod | State::PendingMethod => {
            // The client does not expect more than one.
            return Ok(varlink_error(v, ERROR_EXPECTED_MORE, ptr::null_mut()));
        }
        _ => return Err(EBUSY),
    }
    let m = message(None, parameters, Some((c"continues", MAGIC_TRUE)))?;
    varlink_enqueue(v, &m)?;
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_notify(v: *mut sd_varlink, parameters: Ptr) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(varlink_notify(v, parameters))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_notifyb(v: *mut sd_varlink, mut args: ...) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(build(&mut args).and_then(|p| varlink_notify(v, p.as_ptr())))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_dispatch(
    v: *mut sd_varlink,
    parameters: Ptr,
    dispatch_table: *const sd_json_dispatch_field,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    let mut bad_field = ptr::null();
    let r = sd_json_dispatch_full(
        parameters,
        dispatch_table,
        None,
        0,
        userdata,
        &raw mut bad_field,
    );
    if r >= 0 {
        return 0;
    }
    if bad_field.is_null() {
        return r;
    }
    sd_varlink_error_invalid_parameter_name(v, bad_field)
}

const ERRNOS: [(&CStr, c_int); 10] = [
    (ERROR_DISCONNECTED, libc::ECONNRESET),
    (ERROR_TIMEOUT, libc::ETIMEDOUT),
    (ERROR_PROTOCOL, libc::EPROTO),
    (ERROR_INTERFACE_NOT_FOUND, libc::EADDRNOTAVAIL),
    (ERROR_METHOD_NOT_FOUND, libc::ENXIO),
    (ERROR_METHOD_NOT_IMPLEMENTED, libc::ENOTTY),
    (ERROR_INVALID_PARAMETER, libc::EINVAL),
    (ERROR_PERMISSION_DENIED, libc::EACCES),
    (ERROR_EXPECTED_MORE, libc::EBADE),
    (ERROR_EXPECTED_UPGRADE, libc::EPROTOTYPE),
];

/// The errno in the parameters of [`ERROR_SYSTEM`].
unsafe fn system_errno(parameters: Ptr) -> Option<c_int> {
    const ERRNO_MAX: i64 = 4095;
    let field = |key: &CStr| {
        let e = sd_json_variant_by_key(parameters, key.as_ptr());
        (!e.is_null()).then_some(e)
    };
    let text = |e| has_type(e, STRING).then(|| CStr::from_ptr(sd_json_variant_string(e)));
    if let Some(origin) = field(c"origin")
        && text(origin)? != c"linux"
    {
        return None;
    }
    if let Some(name) = field(c"errnoName") {
        return errno_from_name(text(name)?.to_str().ok()?);
    }
    let number = field(c"errno").filter(|e| has_type(*e, INTEGER))?;
    let number = sd_json_variant_integer(number);
    (1..=ERRNO_MAX).contains(&number).then_some(number as c_int)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_error_to_errno(error: *const c_char, parameters: Ptr) -> c_int {
    if error.is_null() {
        return 0;
    }
    let error = CStr::from_ptr(error);
    if let Some((_, errno)) = ERRNOS.iter().find(|(id, _)| *id == error) {
        return -errno;
    }
    let errno = (error == ERROR_SYSTEM)
        .then(|| system_errno(parameters))
        .flatten();
    -errno.unwrap_or(libc::EBADR)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_error_is_invalid_parameter(
    error: *const c_char,
    parameter: Ptr,
    name: *const c_char,
) -> c_int {
    if error.is_null() || CStr::from_ptr(error) != ERROR_INVALID_PARAMETER {
        return 0;
    }
    if name.is_null() {
        return 1;
    }
    let s = sd_json_variant_string(sd_json_variant_by_key(parameter, c"parameter".as_ptr()));
    (!s.is_null() && libc::strcmp(s, name) == 0).into()
}
