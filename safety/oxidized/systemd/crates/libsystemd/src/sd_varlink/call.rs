//! What a client sends.

use std::ffi::{CStr, VaList, c_char, c_int};
use std::ptr;

use sd_basic::fd_util::fd_nonblock;
use sd_basic::fd_util::{borrow_fd, safe_close};
use sd_basic::time::USEC_INFINITY;

use super::{
    EBUSY, REPLY_CONTINUES, State, check_connected, sd_varlink, sd_varlink_error_to_errno,
    sd_varlink_process, sd_varlink_reply_flags_t, sd_varlink_wait, varlink_clear_current,
    varlink_phase,
};
use crate::ffi::{assert_return, neg, put};
use crate::sd_json::{
    CResult, EINVAL, MAGIC_TRUE, OBJECT, Ptr, Variant, append_array, build, code, is_blank,
    not_reached, object, sd_json_variant_by_key, sd_json_variant_elements, sd_json_variant_string,
};

/// So many replies are collected.
const COLLECT_MAX: usize = 1024;

/// The parameters, unless there are none.
pub(super) unsafe fn parameters_pair(parameters: Ptr) -> Option<(&'static CStr, Ptr)> {
    (!is_blank(parameters, OBJECT)).then_some((c"parameters", parameters))
}

unsafe fn request(
    method: *const c_char,
    parameters: Ptr,
    flag: Option<&'static CStr>,
) -> CResult<Variant> {
    let method = Variant::string(CStr::from_ptr(method))?;
    let mut pairs = vec![(c"method", method.as_ptr())];
    pairs.extend(parameters_pair(parameters));
    pairs.extend(flag.map(|flag| (flag, MAGIC_TRUE)));
    object(&pairs)
}

pub(super) unsafe fn varlink_enqueue(v: *mut sd_varlink, m: &Variant) -> CResult {
    let v = &mut *v;
    v.stream.enqueue(m.as_ptr(), &mut v.pushed_fds)
}

/// Sends a call that something will come back for.
unsafe fn start(v: *mut sd_varlink, m: &Variant, state: State) -> CResult {
    varlink_enqueue(v, m)?;
    (*v).state = state;
    (*v).n_pending += 1;
    (*v).stream.mark_activity(varlink_phase(v));
    Ok(())
}

/// Several calls can be on their way.
unsafe fn check_can_enqueue(v: *mut sd_varlink) -> CResult {
    check_connected(v)?;
    match (*v).state {
        State::IdleClient | State::AwaitingReply => Ok(()),
        _ => Err(EBUSY),
    }
}

unsafe fn check_idle(v: *mut sd_varlink) -> CResult {
    check_connected(v)?;
    if (*v).state == State::IdleClient {
        Ok(())
    } else {
        Err(EBUSY)
    }
}

unsafe fn varlink_send(v: *mut sd_varlink, method: *const c_char, parameters: Ptr) -> CResult {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!method.is_null(), Err(EINVAL));
    check_can_enqueue(v)?;
    varlink_enqueue(v, &request(method, parameters, Some(c"oneway"))?)?;
    (*v).stream.mark_activity(varlink_phase(v));
    Ok(())
}

unsafe fn varlink_invoke(v: *mut sd_varlink, method: *const c_char, parameters: Ptr) -> CResult {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!method.is_null(), Err(EINVAL));
    check_can_enqueue(v)?;
    start(v, &request(method, parameters, None)?, State::AwaitingReply)
}

unsafe fn varlink_observe(v: *mut sd_varlink, method: *const c_char, parameters: Ptr) -> CResult {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!method.is_null(), Err(EINVAL));
    // Nobody could tell which call one of several replies is for.
    check_idle(v)?;
    let m = request(method, parameters, Some(c"more"))?;
    start(v, &m, State::AwaitingReplyMore)
}

macro_rules! enqueue_functions {
    ($($name:ident $name_b:ident $f:ident;)*) => {
        $(
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(
                v: *mut sd_varlink,
                method: *const c_char,
                parameters: Ptr,
            ) -> c_int {
                code($f(v, method, parameters).map(|()| 0))
            }

            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name_b(
                v: *mut sd_varlink,
                method: *const c_char,
                mut args: ...
            ) -> c_int {
                assert_return!(!v.is_null(), EINVAL);
                code(build(&mut args).and_then(|p| $f(v, method, p.as_ptr())).map(|()| 0))
            }
        )*
    };
}

enqueue_functions! {
    sd_varlink_send sd_varlink_sendb varlink_send;
    sd_varlink_invoke sd_varlink_invokeb varlink_invoke;
    sd_varlink_observe sd_varlink_observeb varlink_observe;
}

/// Works on the connection until it is in another state.
unsafe fn run_while(v: *mut sd_varlink, state: State) -> CResult {
    loop {
        if (*v).state != state {
            return Ok(());
        }
        let mut r = sd_varlink_process(v);
        if r == 0 {
            r = sd_varlink_wait(v, USEC_INFINITY);
        }
        if r < 0 {
            return Err(r);
        }
    }
}

/// Why there is no reply.
unsafe fn ended(v: *mut sd_varlink) -> c_int {
    match (*v).state {
        State::PendingDisconnect | State::Disconnected => -libc::ECONNRESET,
        State::PendingTimeout => -libc::ETIME,
        _ => not_reached(),
    }
}

/// After this the reply is the current message, and the state is that of a call that was replied to.
unsafe fn varlink_call_internal(v: *mut sd_varlink, m: &Variant) -> CResult {
    check_idle(v)?;
    assert!((*v).n_pending == 0, "a call without a reply");
    // The reply to the call before, which the caller could look at until now.
    varlink_clear_current(v);
    start(v, m, State::Calling)?;
    run_while(v, State::Calling)?;
    if (*v).state != State::Called {
        return Err(ended(v));
    }
    Ok(())
}

unsafe fn reply_received(v: *mut sd_varlink) {
    assert!((*v).n_pending == 1, "not exactly one call");
    (*v).n_pending = 0;
}

/// The error, or NULL, and the parameters of the reply.
unsafe fn current_reply(v: *mut sd_varlink) -> (Ptr, Ptr) {
    let current = (*v).current.as_ptr();
    (
        sd_json_variant_by_key(current, c"error".as_ptr()),
        sd_json_variant_by_key(current, c"parameters".as_ptr()),
    )
}

/// An error is one for callers that do not ask for the text.
unsafe fn put_reply(
    v: *mut sd_varlink,
    (error, parameters): (Ptr, Ptr),
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
) -> CResult<c_int> {
    if ret_error_id.is_null() && !error.is_null() {
        return Err(sd_varlink_error_to_errno(
            sd_json_variant_string(error),
            parameters,
        ));
    }
    put(ret_parameters, parameters);
    put(ret_error_id, sd_json_variant_string(error));
    put(ret_flags, (*v).current_reply_flags);
    Ok(1)
}

unsafe fn varlink_call(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
) -> CResult<c_int> {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!method.is_null(), Err(EINVAL));
    varlink_call_internal(v, &request(method, parameters, None)?)?;
    (*v).state = State::IdleClient;
    reply_received(v);
    put_reply(v, current_reply(v), ret_parameters, ret_error_id, ret_flags)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_call_full(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
) -> c_int {
    code(varlink_call(
        v,
        method,
        parameters,
        ret_parameters,
        ret_error_id,
        ret_flags,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_call(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
) -> c_int {
    let ret_flags = ptr::null_mut();
    sd_varlink_call_full(
        v,
        method,
        parameters,
        ret_parameters,
        ret_error_id,
        ret_flags,
    )
}

unsafe fn callb(
    v: *mut sd_varlink,
    method: *const c_char,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
    ap: &mut VaList<'_>,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!method.is_null(), EINVAL);
    code(build(ap).and_then(|p| {
        varlink_call(
            v,
            method,
            p.as_ptr(),
            ret_parameters,
            ret_error_id,
            ret_flags,
        )
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_callb_ap(
    v: *mut sd_varlink,
    method: *const c_char,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
    mut ap: VaList<'_>,
) -> c_int {
    callb(v, method, ret_parameters, ret_error_id, ret_flags, &mut ap)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_callb_full(
    v: *mut sd_varlink,
    method: *const c_char,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
    mut args: ...
) -> c_int {
    callb(
        v,
        method,
        ret_parameters,
        ret_error_id,
        ret_flags,
        &mut args,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_callb(
    v: *mut sd_varlink,
    method: *const c_char,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    mut args: ...
) -> c_int {
    let ret_flags = ptr::null_mut();
    callb(
        v,
        method,
        ret_parameters,
        ret_error_id,
        ret_flags,
        &mut args,
    )
}

unsafe fn varlink_collect(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
) -> CResult<c_int> {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!method.is_null(), Err(EINVAL));
    check_idle(v)?;
    assert!((*v).n_pending == 0, "a call without a reply");
    varlink_clear_current(v);
    let m = request(method, parameters, Some(c"more"))?;
    start(v, &m, State::Collecting)?;

    let mut collected = Variant::NULL;
    loop {
        run_while(v, State::Collecting)?;
        if (*v).state != State::CollectingReply {
            return Err(ended(v));
        }
        let continues = (*v).current_reply_flags & REPLY_CONTINUES != 0;
        if !continues {
            (*v).state = State::IdleClient;
            reply_received(v);
        }
        let (error, parameters) = current_reply(v);
        if !error.is_null() {
            return put_reply(
                v,
                (error, parameters),
                ret_parameters,
                ret_error_id,
                ret_flags,
            );
        }
        if sd_json_variant_elements(collected.as_ptr()) >= COLLECT_MAX {
            return Err(-libc::E2BIG);
        }
        append_array(collected.as_mut_ptr(), parameters)?;
        if !continues {
            break;
        }
        varlink_clear_current(v);
        (*v).state = State::Collecting;
    }
    if !ret_parameters.is_null() {
        // Borrowed, like the parameters of other replies.
        (*v).current_collected = collected;
        ret_parameters.write((*v).current_collected.as_ptr());
    }
    put(ret_error_id, ptr::null());
    put(ret_flags, (*v).current_reply_flags);
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_collect_full(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_flags: *mut sd_varlink_reply_flags_t,
) -> c_int {
    code(varlink_collect(
        v,
        method,
        parameters,
        ret_parameters,
        ret_error_id,
        ret_flags,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_collect(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
) -> c_int {
    let ret_flags = ptr::null_mut();
    sd_varlink_collect_full(
        v,
        method,
        parameters,
        ret_parameters,
        ret_error_id,
        ret_flags,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_collectb(
    v: *mut sd_varlink,
    method: *const c_char,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    mut args: ...
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    let ret_flags = ptr::null_mut();
    code(build(&mut args).and_then(|p| {
        varlink_collect(
            v,
            method,
            p.as_ptr(),
            ret_parameters,
            ret_error_id,
            ret_flags,
        )
    }))
}

/// Gives the descriptors away, to block again, and always two of them. Without a place for one, that direction is shut down.
pub(super) unsafe fn varlink_handle_upgrade_fds(
    v: *mut sd_varlink,
    ret_input_fd: *mut c_int,
    ret_output_fd: *mut c_int,
) -> CResult {
    let stream = &mut (*v).stream;
    if stream.has_buffered_input() {
        // This is not Varlink anymore, and would be lost.
        return Err(-libc::EPROTO);
    }
    let mut fds = [stream.input_fd, stream.output_fd];
    stream.input_fd = -libc::EBADF;
    stream.output_fd = -libc::EBADF;

    let r = (|| {
        if fds[0] == fds[1] {
            fds[1] = libc::fcntl(fds[0], libc::F_DUPFD_CLOEXEC, 3);
            if fds[1] < 0 {
                return Err(neg(sd_basic::Errno::last()));
            }
        } else {
            fd_nonblock(borrow_fd(fds[1]), false).map_err(neg)?;
        }
        fd_nonblock(borrow_fd(fds[0]), false).map_err(neg)?;
        for (fd, (ret, how)) in fds.iter_mut().zip([
            (ret_input_fd, libc::SHUT_RD),
            (ret_output_fd, libc::SHUT_WR),
        ]) {
            if ret.is_null() {
                libc::shutdown(*fd, how);
            } else {
                ret.write(std::mem::replace(fd, -libc::EBADF));
            }
        }
        Ok(())
    })();
    fds.into_iter().for_each(|fd| safe_close(fd));
    r
}

unsafe fn varlink_call_and_upgrade(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_input_fd: *mut c_int,
    ret_output_fd: *mut c_int,
) -> CResult<c_int> {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!method.is_null(), Err(EINVAL));
    assert_return!(
        !ret_input_fd.is_null() || !ret_output_fd.is_null(),
        Err(EINVAL)
    );
    let m = request(method, parameters, Some(c"upgrade"))?;
    (*v).stream.bounded_reads = true;
    if let Err(e) = varlink_call_internal(v, &m) {
        (*v).stream.bounded_reads = false;
        return Err(e);
    }
    assert!(
        !(*v).stream.has_buffered_input(),
        "read beyond the end of the reply"
    );
    let (error, p) = current_reply(v);
    if !error.is_null() {
        (*v).state = State::IdleClient;
        (*v).stream.bounded_reads = false;
        reply_received(v);
        let id = sd_json_variant_string(error);
        if ret_error_id.is_null() {
            return Err(sd_varlink_error_to_errno(id, p));
        }
        ret_error_id.write(id);
        put(ret_parameters, p);
        return Ok(0);
    }
    // Also if this fails: the other side does not speak Varlink anymore.
    let r = varlink_handle_upgrade_fds(v, ret_input_fd, ret_output_fd);
    (*v).state = State::Disconnected;
    reply_received(v);
    if let Err(e) = r {
        (*v).stream.bounded_reads = false;
        return Err(e);
    }
    put(ret_parameters, p);
    put(ret_error_id, ptr::null());
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_call_and_upgrade(
    v: *mut sd_varlink,
    method: *const c_char,
    parameters: Ptr,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_input_fd: *mut c_int,
    ret_output_fd: *mut c_int,
) -> c_int {
    code(varlink_call_and_upgrade(
        v,
        method,
        parameters,
        ret_parameters,
        ret_error_id,
        ret_input_fd,
        ret_output_fd,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_call_and_upgradeb(
    v: *mut sd_varlink,
    method: *const c_char,
    ret_parameters: *mut Ptr,
    ret_error_id: *mut *const c_char,
    ret_input_fd: *mut c_int,
    ret_output_fd: *mut c_int,
    mut args: ...
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!method.is_null(), EINVAL);
    code(build(&mut args).and_then(|p| {
        varlink_call_and_upgrade(
            v,
            method,
            p.as_ptr(),
            ret_parameters,
            ret_error_id,
            ret_input_fd,
            ret_output_fd,
        )
    }))
}
