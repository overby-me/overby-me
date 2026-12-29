//! What a connection is like, its descriptors, and its event loop.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use sd_basic::Errno;
use sd_basic::fd_util::safe_close;
use sd_basic::time::USEC_INFINITY;

use super::{
    EBUSY, ENOTCONN, SCM_MAX_FD, Sentinel, State, Stream, TIMEOUT_DEFAULT, c_str_ptr,
    disable_unref, event_result, sd_varlink, sd_varlink_close, sd_varlink_flush,
    sd_varlink_process, sd_varlink_reply_t, sd_varlink_server, sd_varlink_upgrade_t, set_c_string,
    varlink_phase,
};
use crate::ffi::{assert_return, neg, put};
use crate::sd_event::{
    sd_event, sd_event_add_defer, sd_event_add_exit, sd_event_source,
    sd_event_source_set_description, sd_event_source_set_priority,
};
use crate::sd_json::{CResult, EINVAL, code};

const EBADF: c_int = -libc::EBADF;
const EPERM: c_int = -libc::EPERM;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_is_idle(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    matches!(
        (*v).state,
        State::Disconnected | State::IdleClient | State::IdleServer
    )
    .into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_is_connected(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    ((*v).state != State::Disconnected).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_input_fd(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).state == State::Disconnected {
        return ENOTCONN;
    }
    (*v).stream.input_fd.max(EBADF)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_output_fd(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).state == State::Disconnected {
        return ENOTCONN;
    }
    (*v).stream.output_fd.max(EBADF)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_fd(v: *mut sd_varlink) -> c_int {
    let fd = sd_varlink_get_input_fd(v);
    if fd >= 0 && fd != (*v).stream.output_fd {
        return EBADF;
    }
    fd
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_events(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).state == State::Disconnected {
        return ENOTCONN;
    }
    (*v).stream.events(varlink_phase(v))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_timeout(v: *mut sd_varlink, ret: *mut u64) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).state == State::Disconnected {
        return ENOTCONN;
    }
    let deadline = (*v).stream.deadline(varlink_phase(v));
    put(ret, deadline);
    (deadline != USEC_INFINITY).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_relative_timeout(
    v: *mut sd_varlink,
    timeout: u64,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    let timeout = if timeout == 0 {
        TIMEOUT_DEFAULT
    } else {
        timeout
    };
    (*v).stream.set_timeout(varlink_phase(v), timeout);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_bind_reply(
    v: *mut sd_varlink,
    reply: sd_varlink_reply_t,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    super::server::bind(&raw mut (*v).reply_callback, reply, |f| f as usize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_bind_upgrade(
    v: *mut sd_varlink,
    upgrade: sd_varlink_upgrade_t,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    super::server::bind(&raw mut (*v).upgrade_callback, upgrade, |f| f as usize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_userdata(
    v: *mut sd_varlink,
    userdata: *mut c_void,
) -> *mut c_void {
    assert_return!(!v.is_null(), ptr::null_mut());
    std::mem::replace(&mut (*v).userdata, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_userdata(v: *mut sd_varlink) -> *mut c_void {
    assert_return!(!v.is_null(), ptr::null_mut());
    (*v).userdata
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_sentinel(
    v: *mut sd_varlink,
    error_id: *const c_char,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if (*v).state == State::ProcessingMethodOneway {
        // Nobody wants a reply.
        return 0;
    }
    assert_return!(
        matches!(
            (*v).state,
            State::ProcessingMethod
                | State::ProcessingMethodMore
                | State::PendingMethod
                | State::PendingMethodMore
        ),
        neg(Errno::EUCLEAN)
    );
    (*v).sentinel = if error_id.is_null() {
        Sentinel::Empty
    } else {
        Sentinel::Error(CStr::from_ptr(error_id).to_owned())
    };
    0
}

unsafe fn put_id(ret: *mut u32, id: CResult<u32>) -> c_int {
    code(id.map(|id| {
        ret.write(id);
        0
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_peer_uid(
    v: *mut sd_varlink,
    ret: *mut libc::uid_t,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!ret.is_null(), EINVAL);
    put_id(ret, (*v).stream.peer_id(|u| u.uid))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_peer_gid(
    v: *mut sd_varlink,
    ret: *mut libc::gid_t,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!ret.is_null(), EINVAL);
    put_id(ret, (*v).stream.peer_id(|u| u.gid))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_peer_pid(
    v: *mut sd_varlink,
    ret: *mut libc::pid_t,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(!ret.is_null(), EINVAL);
    match (*v).stream.peer_ucred() {
        Ok(ucred) if ucred.pid > 0 => {
            ret.write(ucred.pid);
            0
        }
        Ok(_) => -libc::ENODATA,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_peer_pidfd(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code((*v).stream.peer_pidfd())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_server(v: *mut sd_varlink) -> *mut sd_varlink_server {
    assert_return!(!v.is_null(), ptr::null_mut());
    (*v).server
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_description(
    v: *mut sd_varlink,
    description: *const c_char,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    set_c_string(&raw mut (*v).stream.description, description)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_description(v: *mut sd_varlink) -> *const c_char {
    assert_return!(!v.is_null(), ptr::null());
    c_str_ptr((*v).stream.description.as_ref())
}

unsafe extern "C" fn defer_callback(_s: *mut sd_event_source, userdata: *mut c_void) -> c_int {
    sd_varlink_process(userdata.cast());
    1
}

unsafe extern "C" fn quit_callback(_s: *mut sd_event_source, userdata: *mut c_void) -> c_int {
    let v = userdata.cast();
    sd_varlink_flush(v);
    sd_varlink_close(v);
    1
}

pub(super) unsafe fn varlink_attach_event(
    v: *mut sd_varlink,
    e: *mut sd_event,
    priority: i64,
) -> CResult {
    Stream::attach_event(&raw mut (*v).stream, v, e, priority)?;
    let r = (|| {
        let event = (*v).stream.event();
        let quit = &raw mut (*v).quit_event_source;
        event_result(sd_event_add_exit(
            event,
            quit,
            Some(quit_callback),
            v.cast(),
        ))?;
        event_result(sd_event_source_set_priority(*quit, priority))?;
        sd_event_source_set_description(*quit, c"varlink-quit".as_ptr());

        let defer = &raw mut (*v).defer_event_source;
        event_result(sd_event_add_defer(
            event,
            defer,
            Some(defer_callback),
            v.cast(),
        ))?;
        event_result(sd_event_source_set_priority(*defer, priority))?;
        sd_event_source_set_description(*defer, c"varlink-defer".as_ptr());
        Ok(())
    })();
    if r.is_err() {
        sd_varlink_detach_event(v);
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_attach_event(
    v: *mut sd_varlink,
    e: *mut sd_event,
    priority: i64,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!((*v).stream.event().is_null(), EBUSY);
    code(varlink_attach_event(v, e, priority).map(|()| 0))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_detach_event(v: *mut sd_varlink) {
    if v.is_null() {
        return;
    }
    disable_unref(&raw mut (*v).quit_event_source);
    disable_unref(&raw mut (*v).defer_event_source);
    Stream::detach_event(&raw mut (*v).stream);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_event(v: *mut sd_varlink) -> *mut sd_event {
    assert_return!(!v.is_null(), ptr::null_mut());
    (*v).stream.event()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_push_fd(v: *mut sd_varlink, fd: c_int) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(fd >= 0, EBADF);
    if !(*v).stream.allow_fd_passing_output {
        return EPERM;
    }
    let fds = &mut (*v).pushed_fds;
    if fds.len() >= SCM_MAX_FD {
        return neg(Errno::ENOBUFS);
    }
    fds.push(fd);
    fds.len() as c_int - 1
}

unsafe fn dup_fd(fd: c_int) -> c_int {
    code(Errno::result(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3)).map_err(neg))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_push_dup_fd(v: *mut sd_varlink, fd: c_int) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    assert_return!(fd >= 0, EBADF);
    let dup = dup_fd(fd);
    if dup < 0 {
        return dup;
    }
    let r = sd_varlink_push_fd(v, dup);
    if r < 0 {
        safe_close(dup);
    }
    r
}

/// The place of a descriptor that came with the current message.
unsafe fn received_fd<'a>(v: *mut sd_varlink, i: usize) -> CResult<&'a mut c_int> {
    assert_return!(!v.is_null(), Err(EINVAL));
    if !(*v).stream.allow_fd_passing_input {
        return Err(EPERM);
    }
    let fds = &mut (*v).stream.input_fds;
    fds.get_mut(i).ok_or(-libc::ENXIO)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_peek_fd(v: *mut sd_varlink, i: usize) -> c_int {
    code(received_fd(v, i).copied())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_peek_dup_fd(v: *mut sd_varlink, i: usize) -> c_int {
    let fd = sd_varlink_peek_fd(v, i);
    if fd < 0 { fd } else { dup_fd(fd) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_take_fd(v: *mut sd_varlink, i: usize) -> c_int {
    code(received_fd(v, i).map(|fd| std::mem::replace(fd, EBADF)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_get_n_fds(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if !(*v).stream.allow_fd_passing_input {
        return EPERM;
    }
    (*v).stream.input_fds.len() as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_allow_fd_passing_input(
    v: *mut sd_varlink,
    b: c_int,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    // Sockets inherit the option from the one that was listened on. Only a strict server has set it there.
    let server = (*v).server;
    let with_sockopt = server.is_null() || (*server).is_fd_passing_strict();
    code(
        (*v).stream
            .set_allow_fd_passing_input(b != 0, with_sockopt)
            .map(c_int::from),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_allow_fd_passing_output(
    v: *mut sd_varlink,
    b: c_int,
) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(
        (*v).stream
            .set_allow_fd_passing_output(b != 0)
            .map(c_int::from),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_set_input_sensitive(v: *mut sd_varlink) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    (*v).stream.input_sensitive = true;
    0
}
