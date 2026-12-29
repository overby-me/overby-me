//! `sd-bus.c`: sending, and what `sd_bus_process()` does.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;

use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::io_util::ppoll_usec;
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_add, usec_sub_unsigned};
use sd_basic::{Errno, log_debug};

use super::bus::*;
use super::control::{bus_add_match_internal, bus_add_match_internal_async};
use super::convenience::sd_bus_reply_method_error;
use super::error::*;
use super::event::{sd_event_exit, sd_event_ref, sd_event_unref};
use super::internal::*;
use super::matches::*;
use super::message::*;
use super::objects::bus_process_object;
use super::signature::SD_BUS_TYPE_UNIX_FD;
use super::slot::*;
use super::socket::*;
use super::track::{bus_track_close, bus_track_dispatch};
use super::types::*;
use super::util::*;
use crate::ffi::neg;
use crate::sd_id128::sd_id128_get_machine;

fn is_disconnect(r: c_int) -> bool {
    r < 0 && errno_is_disconnect(Errno::from_raw(-r))
}

fn is_transient(r: c_int) -> bool {
    r < 0 && errno_is_transient(Errno::from_raw(-r))
}

pub(super) unsafe fn bus_enter_closing(bus: *mut sd_bus, exit_code: c_int) {
    if (*bus).state.is_open() {
        bus_set_state(bus, BusState::Closing);
        (*bus).exit_code = exit_code;
    }
}

/// If the other side is gone, that is the end of this connection as well, and the caller gets another error.
unsafe fn connection_error(bus: *mut sd_bus, r: c_int) -> c_int {
    if is_disconnect(r) {
        bus_enter_closing(bus, r);
        -ECONNRESET
    } else {
        r
    }
}

/// So that a program can begin when the connection is there, whether this is a bus or not.
unsafe fn synthesize_connected_signal(bus: *mut sd_bus) -> c_int {
    if !(*bus).connected_signal {
        return 0;
    }
    let mut m = Owned::NULL;
    check!(new_local_signal(bus, c"Connected".as_ptr(), m.out()));
    check!(bus_rqueue_make_room(bus));
    let m = bus_message_ref_queued(m.0, bus);
    (*bus).rqueue.push_front(m);
    0
}

unsafe fn new_local_signal(
    bus: *mut sd_bus,
    member: *const c_char,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_signal(
        bus,
        m.out(),
        c"/org/freedesktop/DBus/Local".as_ptr(),
        c"org.freedesktop.DBus.Local".as_ptr(),
        member
    ));
    bus_message_set_sender_local(bus, m.0);
    check!(seal_synthetic_message(bus, m.0));
    *ret = m.take();
    0
}

/// A message that this library made up, as if it had just come in.
unsafe fn seal_synthetic_message(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    (*bus).read_counter += 1;
    (*m).read_counter = (*bus).read_counter;
    bus_seal_synthetic_message(bus, m)
}

pub(super) unsafe fn bus_seal_synthetic_message(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    if (*bus).attach_timestamp {
        if (*m).realtime == 0 {
            (*m).realtime = now(libc::CLOCK_REALTIME);
        }
        if (*m).monotonic == 0 {
            (*m).monotonic = now(libc::CLOCK_MONOTONIC);
        }
    }
    // 0 is not allowed, and this one does not get into the way of the real sender.
    sd_bus_message_seal(m, u32::MAX.into(), 0)
}

unsafe extern "C" fn hello_callback(
    reply: *mut sd_bus_message,
    _: *mut c_void,
    _: *mut sd_bus_error,
) -> c_int {
    let bus = (*reply).bus;
    let r = process_hello_reply(bus, reply);
    if r < 0 {
        // The loop gets the error, and whoever uses the bus later does not wait for it.
        bus_set_state(bus, BusState::Closing);
    }
    r
}

unsafe fn process_hello_reply(bus: *mut sd_bus, reply: *mut sd_bus_message) -> c_int {
    let r = sd_bus_message_get_errno(reply);
    if r > 0 {
        return -r;
    }
    let mut s: *const c_char = ptr::null();
    check!(sd_bus_message_read(reply, c"s".as_ptr(), &raw mut s));
    if !service_name_is_valid(s) || *s as u8 != b':' {
        return -EBADMSG;
    }
    check!(free_and_strdup(&raw mut (*bus).unique_name, s));
    if (*bus).state == BusState::Hello {
        bus_set_state(bus, BusState::Running);
        check!(synthesize_connected_signal(bus));
    }
    1
}

pub(super) unsafe fn bus_send_hello(bus: *mut sd_bus) -> c_int {
    if !(*bus).bus_client {
        return 0;
    }
    let mut m = Owned::NULL;
    check!(sd_bus_message_new_method_call(
        bus,
        m.out(),
        DRIVER.as_ptr(),
        DRIVER_PATH.as_ptr(),
        DRIVER.as_ptr(),
        c"Hello".as_ptr()
    ));
    sd_bus_call_async(
        bus,
        ptr::null_mut(),
        m.0,
        Some(hello_callback),
        ptr::null_mut(),
        0,
    )
}

pub(super) unsafe fn bus_start_running(bus: *mut sd_bus) -> c_int {
    // Connecting does not count for the timeouts, so they begin now.
    let n = now(libc::CLOCK_MONOTONIC);
    (*bus).reply_callbacks_prioq.clear();
    let slots: Vec<_> = (*bus).reply_callbacks_order.values().copied().collect();
    for slot in slots {
        let c = &raw mut (*slot).reply_callback;
        if (*c).timeout_usec != 0 {
            (*c).timeout_usec = usec_add(n, (*c).timeout_usec);
            (*bus)
                .reply_callbacks_prioq
                .insert(((*c).timeout_usec, (*c).seqnum));
        }
    }

    if (*bus).bus_client {
        bus_set_state(bus, BusState::Hello);
        return 1;
    }
    bus_set_state(bus, BusState::Running);
    check!(synthesize_connected_signal(bus));
    1
}

// Sending

const COOKIE_CYCLED: u64 = 1 << 31;

/// Cookies have 32 bits, and are never 0. The highest one is set from the first overflow on.
const fn cookie_inc(cookie: u64) -> u64 {
    if cookie >= u32::MAX as u64 {
        COOKIE_CYCLED
    } else {
        cookie + 1
    }
}

unsafe fn next_cookie(b: *mut sd_bus) -> c_int {
    let mut new_cookie = cookie_inc((*b).cookie);
    if new_cookie & COOKIE_CYCLED != 0 {
        // From now on it may still be in use.
        let in_use = &(*b).reply_callbacks;
        let mut i = 0;
        while in_use.contains_key(&new_cookie) {
            i += 1;
            if i >= COOKIE_CYCLED {
                return -EBUSY;
            }
            new_cookie = cookie_inc(new_cookie);
        }
    }
    (*b).cookie = new_cookie;
    0
}

unsafe fn bus_seal_message(b: *mut sd_bus, m: *mut sd_bus_message, timeout: Usec) -> c_int {
    if (*m).sealed {
        // It may be sent to several destinations. No other message gets its cookie then.
        (*b).cookie = (*b).cookie.max(bus_message_cookie(m));
        return 0;
    }
    let mut timeout = timeout;
    if timeout == 0 {
        check!(sd_bus_get_method_call_timeout(b, &raw mut timeout));
    }
    if (*m).sender.is_null() && !(*b).patch_sender.is_null() {
        check!(sd_bus_message_set_sender(m, (*b).patch_sender));
    }
    check!(next_cookie(b));
    sd_bus_message_seal(m, (*b).cookie, timeout)
}

unsafe fn bus_remarshal_message(b: *mut sd_bus, m: *mut *mut sd_bus_message) -> c_int {
    if (*b).message_version == (*(**m).header).version {
        0
    } else {
        bus_message_remarshal(b, m)
    }
}

unsafe fn bus_write_message(bus: *mut sd_bus, m: *mut sd_bus_message, index: &mut usize) -> c_int {
    let r = bus_socket_write_message(bus, m, index);
    if r > 0 && *index >= bus_message_size(m) && debug_logging() {
        log_debug!("Sent message {} {}", describe(m), describe_rest(m));
    }
    r
}

unsafe fn dispatch_wqueue(bus: *mut sd_bus) -> c_int {
    let mut ret = 0;
    while let Some(m) = (*bus).wqueue.front().copied() {
        if check!(bus_write_message(bus, m, &mut (*bus).windex)) == 0 {
            return ret;
        }
        if (*bus).windex >= bus_message_size(m) {
            (*bus).wqueue.pop_front();
            (*bus).windex = 0;
            bus_message_unref_queued(m, bus);
            ret = 1;
        }
    }
    ret
}

pub(super) unsafe fn bus_rqueue_make_room(bus: *mut sd_bus) -> c_int {
    let queue = &(*bus).rqueue;
    if queue.len() >= BUS_RQUEUE_MAX {
        -ENOBUFS
    } else {
        0
    }
}

unsafe fn rqueue_drop_one(bus: *mut sd_bus, i: usize) {
    if let Some(m) = (*bus).rqueue.remove(i) {
        bus_message_unref_queued(m, bus);
    }
}

unsafe fn dispatch_rqueue(bus: *mut sd_bus, m: *mut *mut sd_bus_message) -> c_int {
    let mut ret = 0;
    loop {
        if let Some(first) = (*bus).rqueue.front().copied() {
            *m = sd_bus_message_ref(first);
            rqueue_drop_one(bus, 0);
            return 1;
        }
        if check!(bus_socket_read_message(bus)) == 0 {
            return ret;
        }
        ret = 1;
    }
}

/// The bus that the caller names, or else the one of the message.
macro_rules! bus_or_message {
    ($bus:ident, $m:expr) => {{
        let bus = if $bus.is_null() {
            let bus = (*$m).bus;
            assert_return!(!bus.is_null(), -ENOTCONN);
            bus
        } else {
            let bus = bus_resolve($bus);
            assert_return!(!bus.is_null(), -ENOPKG);
            bus
        };
        bus
    }};
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_send(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    ret_cookie: *mut u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    let mut m = Owned(sd_bus_message_ref(m));
    let bus = bus_or_message!(bus, m.0);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if (*m.0).n_fds > 0 && check!(sd_bus_can_send(bus, SD_BUS_TYPE_UNIX_FD as c_char)) == 0 {
        return -EOPNOTSUPP;
    }
    // Who does not keep the cookie does not expect a reply.
    if ret_cookie.is_null() && !(*m.0).sealed {
        (*(*m.0).header).flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
    }
    check!(bus_seal_message(bus, m.0, 0));
    check!(bus_remarshal_message(bus, m.out()));

    // Nobody waits for a reply that was not asked for.
    if !(*m.0).dont_send {
        let queue = &raw mut (*bus).wqueue;
        if matches!((*bus).state, BusState::Running | BusState::Hello) && (*queue).is_empty() {
            let mut index = 0;
            check!(connection_error(
                bus,
                bus_write_message(bus, m.0, &mut index)
            ));
            if index < bus_message_size(m.0) {
                (*queue).push_back(bus_message_ref_queued(m.0, bus));
                (*bus).windex = index;
            }
        } else {
            if (*queue).len() >= BUS_WQUEUE_MAX {
                return -ENOBUFS;
            }
            (*queue).push_back(bus_message_ref_queued(m.0, bus));
        }
    }
    if !ret_cookie.is_null() {
        *ret_cookie = bus_message_cookie(m.0);
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_send_to(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    destination: *const c_char,
    ret_cookie: *mut u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    let bus = bus_or_message!(bus, m);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if !streq_ptr((*m).destination, destination) {
        if destination.is_null() {
            return -EEXIST;
        }
        check!(sd_bus_message_set_destination(m, destination));
    }
    sd_bus_send(bus, m, ret_cookie)
}

/// When a call that is made now times out, 0 for never. Until the connection is there this is relative, see [`bus_start_running`].
unsafe fn calc_elapse(bus: *mut sd_bus, usec: u64) -> Usec {
    match (*bus).state {
        _ if usec == USEC_INFINITY => 0,
        BusState::WatchBind | BusState::Opening | BusState::Authenticating => usec,
        _ => usec_add(now(libc::CLOCK_MONOTONIC), usec),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_call_async(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    m: *mut sd_bus_message,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
    usec: u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    let mut m = Owned(sd_bus_message_ref(m));
    let h = (*m.0).header;
    assert_return!((*h).type_ == SD_BUS_MESSAGE_METHOD_CALL, -EINVAL);
    assert_return!(
        !(*m.0).sealed || callback.is_some() == ((*h).flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0),
        -EINVAL
    );
    let bus = bus_or_message!(bus, m.0);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if callback.is_none() && ret_slot.is_null() && !(*m.0).sealed {
        (*h).flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
    }
    check!(bus_seal_message(bus, m.0, usec));
    check!(bus_remarshal_message(bus, m.out()));

    let mut s = Owned::NULL;
    let mut cookie = ptr::null_mut();
    if !ret_slot.is_null() || callback.is_some() {
        s.0 = bus_slot_allocate(
            bus,
            ret_slot.is_null(),
            BusSlotType::ReplyCallback,
            userdata,
        );
        let c = &raw mut (*s.0).reply_callback;
        (*c).callback = callback;
        let its_cookie = bus_message_cookie(m.0);
        if (*bus).reply_callbacks.contains_key(&its_cookie) {
            return -EEXIST;
        }
        (*bus).reply_seqnum += 1;
        (*c).seqnum = (*bus).reply_seqnum;
        (*c).cookie = its_cookie;
        (*bus).reply_callbacks.insert(its_cookie, s.0);
        (*bus).reply_callbacks_order.insert((*c).seqnum, s.0);
        (*c).timeout_usec = calc_elapse(bus, (*m.0).timeout);
        if (*c).timeout_usec != 0 {
            (*bus)
                .reply_callbacks_prioq
                .insert(((*c).timeout_usec, (*c).seqnum));
        }
        cookie = &raw mut (*c).cookie;
    }

    let r = check!(sd_bus_send(bus, m.0, cookie));
    let s = s.take();
    if !ret_slot.is_null() {
        *ret_slot = s;
    }
    r
}

pub(super) unsafe fn bus_ensure_running(bus: *mut sd_bus) -> c_int {
    loop {
        match (*bus).state {
            BusState::Running => return 1,
            BusState::Unset | BusState::Closed | BusState::Closing => return -ENOTCONN,
            _ => {}
        }
        let r = check!(sd_bus_process(bus, ptr::null_mut()));
        if r == 0 && (*bus).state != BusState::Running {
            check!(sd_bus_wait(bus, u64::MAX));
        }
    }
}

/// `bus_assert_return()`: for functions that also have a `sd_bus_error`.
macro_rules! bus_assert_return {
    ($condition:expr, $r:expr, $error:expr) => {
        assert_return!($condition, sd_bus_error_set_errno($error, $r))
    };
}
pub(super) use bus_assert_return;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_call(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    usec: u64,
    reterr_error: *mut sd_bus_error,
    ret_reply: *mut *mut sd_bus_message,
) -> c_int {
    bus_assert_return!(!m.is_null(), -EINVAL, reterr_error);
    bus_assert_return!(
        (*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_CALL,
        -EINVAL,
        reterr_error
    );
    bus_assert_return!(
        (*(*m).header).flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0,
        -EINVAL,
        reterr_error
    );
    bus_assert_return!(!bus_error_is_dirty(reterr_error), -EINVAL, reterr_error);
    let bus = bus_or_message!(bus, m);
    bus_assert_return!(!bus_origin_changed(bus), -ECHILD, reterr_error);

    match bus_call(bus, m, usec) {
        Err(r) => sd_bus_error_set_errno(reterr_error, r),
        Ok(mut reply) => match (*(*reply.0).header).type_ {
            SD_BUS_MESSAGE_METHOD_ERROR => {
                sd_bus_error_copy(reterr_error, &raw const (*reply.0).error)
            }
            _ if (*reply.0).n_fds > 0 && !(*bus).accept_fd => bus_error_set(
                reterr_error,
                SD_BUS_ERROR_INCONSISTENT_MESSAGE,
                "Reply message contained file descriptors which I couldn't accept. Sorry.",
            ),
            _ => {
                if !ret_reply.is_null() {
                    *ret_reply = reply.take();
                }
                1
            }
        },
    }
}

/// Sends the message and waits until there is a reply: a result or an error. All else that comes in is left for later.
unsafe fn bus_call(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
    usec: u64,
) -> Result<Owned<sd_bus_message>, c_int> {
    macro_rules! check {
        ($call:expr) => {{
            let r = $call;
            if r < 0 {
                return Err(r);
            }
            r
        }};
    }
    let mut m = Owned(sd_bus_message_ref(m));
    if !(*bus).state.is_open() {
        return Err(-ENOTCONN);
    }
    check!(bus_ensure_running(bus));
    let rqueue = &raw const (*bus).rqueue;
    let mut i = (*rqueue).len();
    check!(bus_seal_message(bus, m.0, usec));
    check!(bus_remarshal_message(bus, m.out()));
    let mut cookie = 0;
    check!(sd_bus_send(bus, m.0, &raw mut cookie));
    let timeout = calc_elapse(bus, (*m.0).timeout);

    loop {
        while let Some(incoming) = (*rqueue).get(i).copied() {
            let incoming = Owned(sd_bus_message_ref(incoming));
            if (*incoming.0).reply_cookie == cookie {
                rqueue_drop_one(bus, i);
                log_message(incoming.0);
                return match (*(*incoming.0).header).type_ {
                    SD_BUS_MESSAGE_METHOD_RETURN | SD_BUS_MESSAGE_METHOD_ERROR => Ok(incoming),
                    _ => Err(-EIO),
                };
            }
            if bus_message_cookie(incoming.0) == cookie
                && !(*bus).unique_name.is_null()
                && !(*incoming.0).sender.is_null()
                && streq((*bus).unique_name, (*incoming.0).sender)
            {
                // Our own call. Nobody would ever reply to it.
                rqueue_drop_one(bus, i);
                return Err(-libc::ELOOP);
            }
            i += 1;
        }

        if check!(connection_error(bus, bus_socket_read_message(bus))) > 0 {
            continue;
        }
        let mut left = u64::MAX;
        if timeout > 0 {
            let n = now(libc::CLOCK_MONOTONIC);
            if n >= timeout {
                return Err(-ETIMEDOUT);
            }
            left = timeout - n;
        }
        let r = bus_poll(bus, true, left);
        if is_transient(r) {
            continue;
        }
        if check!(r) == 0 {
            return Err(-ETIMEDOUT);
        }
        check!(connection_error(bus, dispatch_wqueue(bus)));
    }
}

// Waiting

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_fd(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).input_fd == (*bus).output_fd, -EPERM);
    same_origin!(bus);
    if (*bus).state == BusState::Closed {
        return -ENOTCONN;
    }
    if (*bus).inotify_fd >= 0 {
        return (*bus).inotify_fd;
    }
    if (*bus).input_fd >= 0 {
        return (*bus).input_fd;
    }
    -ENOTCONN
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_events(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    let events = |input: bool, output: bool| {
        let mut events = 0;
        if input {
            events |= libc::POLLIN;
        }
        if output {
            events |= libc::POLLOUT;
        }
        events.into()
    };
    match (*bus).state {
        BusState::Unset | BusState::Closed => -ENOTCONN,
        BusState::WatchBind => events(true, false),
        BusState::Opening => events(false, true),
        BusState::Authenticating => events(true, bus_socket_auth_needs_write(bus)),
        BusState::Running | BusState::Hello => {
            let (rqueue, wqueue) = (&(*bus).rqueue, &(*bus).wqueue);
            events(rqueue.is_empty(), !wqueue.is_empty())
        }
        BusState::Closing => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_timeout(bus: *mut sd_bus, ret: *mut u64) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    let state = (*bus).state;
    if !state.is_open() && state != BusState::Closing {
        return -ENOTCONN;
    }
    let rqueue = &(*bus).rqueue;
    let until = if !(*bus).track_queue.is_null() {
        0
    } else {
        match state {
            BusState::Authenticating => (*bus).auth_timeout,
            BusState::Closing => 0,
            BusState::Running | BusState::Hello if !rqueue.is_empty() => 0,
            BusState::Running | BusState::Hello => {
                let next = (*bus).reply_callbacks_prioq.first().copied();
                next.map_or(u64::MAX, |(usec, _)| usec)
            }
            _ => u64::MAX,
        }
    };
    *ret = until;
    (until != u64::MAX).into()
}

unsafe fn bus_poll(bus: *mut sd_bus, need_more: bool, timeout_usec: u64) -> c_int {
    if (*bus).state == BusState::Closing {
        return 1;
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    let pollfd = |fd, events: c_int| libc::pollfd {
        fd,
        events: events as libc::c_short,
        revents: 0,
    };
    let (input, output) = (c_int::from(libc::POLLIN), c_int::from(libc::POLLOUT));
    let mut timeout = USEC_INFINITY;
    let mut p = if (*bus).state == BusState::WatchBind {
        vec![pollfd((*bus).inotify_fd, input)]
    } else {
        let mut e = check!(sd_bus_get_events(bus));
        if need_more {
            // Whatever was read already is not what the caller waits for, and it has its own timeout.
            e |= input;
        } else {
            let mut until = 0;
            if check!(sd_bus_get_timeout(bus, &raw mut until)) > 0 {
                timeout = usec_sub_unsigned(until, now(libc::CLOCK_MONOTONIC));
            }
        }
        if (*bus).output_fd == (*bus).input_fd {
            vec![pollfd((*bus).input_fd, e)]
        } else {
            vec![
                pollfd((*bus).input_fd, e & input),
                pollfd((*bus).output_fd, e & output),
            ]
        }
    };
    match ppoll_usec(&mut p, timeout.min(timeout_usec)) {
        Ok(n) => (n > 0).into(),
        Err(e) => neg(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_wait(bus: *mut sd_bus, timeout_usec: u64) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    if (*bus).state == BusState::Closing {
        return 0;
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    let rqueue = &(*bus).rqueue;
    if !rqueue.is_empty() {
        return 0;
    }
    let r = bus_poll(bus, false, timeout_usec);
    // After a signal the caller comes back soon.
    if is_transient(r) { 1 } else { r }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_flush(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    if (*bus).state == BusState::Closing {
        return 0;
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if (*bus).state == BusState::WatchBind {
        // Nobody knows whether the socket will ever be there.
        return -libc::EUNATCH;
    }
    check!(bus_ensure_running(bus));
    let wqueue = &raw const (*bus).wqueue;
    while !(*wqueue).is_empty() {
        check!(connection_error(bus, dispatch_wqueue(bus)));
        if (*wqueue).is_empty() {
            break;
        }
        let r = bus_poll(bus, false, u64::MAX);
        if !is_transient(r) {
            check!(r);
        }
    }
    0
}

// Processing

unsafe fn log_message(m: *mut sd_bus_message) {
    if debug_logging() {
        log_debug!("Got message {}  {}", describe(m), describe_rest(m));
    }
}

/// The slot does not wait for a reply any more.
unsafe fn forget_reply_callback(bus: *mut sd_bus, slot: *mut sd_bus_slot) {
    let c = &raw mut (*slot).reply_callback;
    (*bus).reply_callbacks.remove(&(*c).cookie);
    (*bus).reply_callbacks_order.remove(&(*c).seqnum);
    (*bus)
        .reply_callbacks_prioq
        .remove(&((*c).timeout_usec, (*c).seqnum));
    (*c).cookie = 0;
    (*c).timeout_usec = 0;
}

unsafe fn call_reply_callback(
    bus: *mut sd_bus,
    slot: *mut sd_bus_slot,
    m: *mut sd_bus_message,
) -> c_int {
    let callback = (*slot).reply_callback.callback;
    let is_hello = (*bus).state == BusState::Hello
        && callback.is_some_and(|callback| ptr::fn_addr_eq(callback, hello_callback as Handler));

    let mut error = ErrorBuf::new();
    (*bus).current_slot = sd_bus_slot_ref(slot);
    (*bus).current_handler = callback;
    (*bus).current_userdata = (*slot).userdata;
    let r = callback.map_or(0, |callback| callback(m, (*slot).userdata, error.out()));
    (*bus).current_userdata = ptr::null_mut();
    (*bus).current_handler = None;
    (*bus).current_slot = ptr::null_mut();
    if (*slot).floating {
        bus_slot_disconnect(slot, true);
    }
    sd_bus_slot_unref(slot);

    // The caller has to know that there is no connection.
    if is_hello {
        return r;
    }
    bus_maybe_reply_error(m, r, error.out())
}

type Handler = unsafe extern "C" fn(*mut sd_bus_message, *mut c_void, *mut sd_bus_error) -> c_int;

/// Calls whoever waits for a reply with an error that this library made up.
unsafe fn fail_reply_callback(
    bus: *mut sd_bus,
    slot: *mut sd_bus_slot,
    error: *const sd_bus_error,
) -> c_int {
    let mut m = Owned::NULL;
    check!(bus_message_new_synthetic_error(
        bus,
        (*slot).reply_callback.cookie,
        error,
        m.out()
    ));
    check!(seal_synthetic_message(bus, m.0));
    forget_reply_callback(bus, slot);
    (*bus).iteration_counter = (*bus).iteration_counter.wrapping_add(1);
    (*bus).current_message = m.0;
    let r = call_reply_callback(bus, slot, m.0);
    (*bus).current_message = ptr::null_mut();
    r
}

unsafe fn process_timeout(bus: *mut sd_bus) -> c_int {
    let Some((usec, seqnum)) = (*bus).reply_callbacks_prioq.first().copied() else {
        return 0;
    };
    if usec > now(libc::CLOCK_MONOTONIC) {
        return 0;
    }
    let Some(slot) = (*bus).reply_callbacks_order.get(&seqnum).copied() else {
        return 0;
    };
    let error = sd_bus_error::constant(SD_BUS_ERROR_NO_REPLY, c"Method call timed out");
    fail_reply_callback(bus, slot, &raw const error)
}

unsafe fn is_reply(m: *mut sd_bus_message) -> bool {
    matches!(
        (*(*m).header).type_,
        SD_BUS_MESSAGE_METHOD_RETURN | SD_BUS_MESSAGE_METHOD_ERROR
    )
}

/// The first message on a bus has to be the reply to `Hello`, which itself is handled like any other.
unsafe fn process_hello(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    if (*bus).state == BusState::Hello && (!is_reply(m) || (*m).reply_cookie != 1) {
        return -EIO;
    }
    0
}

unsafe fn process_reply(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    if !is_reply(m) {
        return 0;
    }
    // As a monitor we may see those of others.
    if !(*m).destination.is_null()
        && !(*bus).unique_name.is_null()
        && !streq((*m).destination, (*bus).unique_name)
    {
        return 0;
    }
    let Some(slot) = (*bus).reply_callbacks.get(&(*m).reply_cookie).copied() else {
        return 0;
    };
    forget_reply_callback(bus, slot);

    let mut synthetic_reply = Owned::NULL;
    let mut m = m;
    if (*m).n_fds > 0 && !(*bus).accept_fd {
        let error = sd_bus_error::constant(
            SD_BUS_ERROR_INCONSISTENT_MESSAGE,
            c"Reply message contained file descriptor",
        );
        check!(bus_message_new_synthetic_error(
            bus,
            (*m).reply_cookie,
            &raw const error,
            synthetic_reply.out()
        ));
        let s = synthetic_reply.0;
        (*s).realtime = (*m).realtime;
        (*s).monotonic = (*m).monotonic;
        (*s).seqnum = (*m).seqnum;
        (*s).read_counter = (*m).read_counter;
        check!(bus_seal_synthetic_message(bus, s));
        m = s;
    } else {
        check!(sd_bus_message_rewind(m, 1));
    }
    call_reply_callback(bus, slot, m)
}

unsafe fn process_filter(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    loop {
        (*bus).filter_callbacks_modified = false;
        list_foreach!(callbacks_next, slot, (*bus).filter_callbacks, {
            let c = &raw mut (*slot).filter_callback;
            // Those that were called before the list was changed.
            if (*c).last_iteration != (*bus).iteration_counter {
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
                let r = bus_maybe_reply_error(m, r, error.out());
                if r != 0 {
                    return r;
                }
                // Before the next one is looked at, which may be gone.
                if (*bus).filter_callbacks_modified {
                    break;
                }
            }
        });
        if !(*bus).filter_callbacks_modified {
            return 0;
        }
    }
}

unsafe fn process_match(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    loop {
        (*bus).match_callbacks_modified = false;
        let r = bus_match_run(bus, &raw mut (*bus).match_callbacks, m);
        if r != 0 || !(*bus).match_callbacks_modified {
            return r;
        }
    }
}

unsafe fn process_builtin(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    let h = (*m).header;
    if (*bus).is_monitor
        || (*h).type_ != SD_BUS_MESSAGE_METHOD_CALL
        || !is((*m).interface, c"org.freedesktop.DBus.Peer")
    {
        return 0;
    }
    if (*h).flags & BUS_MESSAGE_NO_REPLY_EXPECTED != 0 {
        return 1;
    }
    let mut reply = Owned::NULL;
    if is((*m).member, c"Ping") {
        check!(sd_bus_message_new_method_return(m, reply.out()));
    } else if is((*m).member, c"GetMachineId") {
        let mut id = sd_basic::id128::Id128::NULL.into();
        check!(sd_id128_get_machine(&raw mut id));
        check!(sd_bus_message_new_method_return(m, reply.out()));
        let id = Owned::<c_char>(to_c(sd_basic::id128::Id128::from(id).to_string()));
        check!(sd_bus_message_append(reply.0, c"s".as_ptr(), id.0));
    } else {
        check!(sd_bus_message_new_method_errorf(
            m,
            reply.out(),
            SD_BUS_ERROR_UNKNOWN_METHOD.as_ptr(),
            c"Unknown method '%s' on interface '%s'.".as_ptr(),
            (*m).member,
            (*m).interface
        ));
    }
    check!(sd_bus_send(bus, reply.0, ptr::null_mut()));
    1
}

/// Replies with an error of this library.
pub(super) unsafe fn reply_error(
    m: *mut sd_bus_message,
    name: &std::ffi::CStr,
    message: &str,
) -> c_int {
    let mut error = ErrorBuf::new();
    bus_error_set(error.out(), name, message);
    sd_bus_reply_method_error(m, error.out())
}

/// Descriptors may come although we did not agree to that, for example if the bus queued the message before it knew us.
unsafe fn process_fd_check(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    if (*bus).is_monitor || (*m).n_fds == 0 || (*bus).accept_fd {
        return 0;
    }
    if (*(*m).header).type_ != SD_BUS_MESSAGE_METHOD_CALL {
        return 1;
    }
    reply_error(
        m,
        SD_BUS_ERROR_INCONSISTENT_MESSAGE,
        "Message contains file descriptors, which I cannot accept. Sorry.",
    )
}

unsafe fn process_message(bus: *mut sd_bus, m: *mut sd_bus_message) -> c_int {
    (*bus).current_message = m;
    (*bus).iteration_counter = (*bus).iteration_counter.wrapping_add(1);
    log_message(m);
    let steps: [unsafe fn(*mut sd_bus, *mut sd_bus_message) -> c_int; 7] = [
        process_hello,
        process_reply,
        process_fd_check,
        process_filter,
        process_match,
        process_builtin,
        bus_process_object,
    ];
    let mut r = 0;
    for step in steps {
        r = step(bus, m);
        if r != 0 {
            break;
        }
    }
    (*bus).current_message = ptr::null_mut();
    r
}

unsafe fn dispatch_track(bus: *mut sd_bus) -> c_int {
    if (*bus).track_queue.is_null() {
        return 0;
    }
    bus_track_dispatch((*bus).track_queue);
    1
}

unsafe fn process_running(bus: *mut sd_bus, ret: *mut *mut sd_bus_message) -> c_int {
    let mut m = Owned::NULL;
    let mut r = process_timeout(bus);
    if r == 0 {
        r = dispatch_wqueue(bus);
    }
    if r == 0 {
        r = dispatch_track(bus);
    }
    if r == 0 {
        r = check!(dispatch_rqueue(bus, m.out()));
        if !m.0.is_null() {
            r = process_message(bus, m.0);
            if r == 0 {
                return leave_to_caller(m, ret);
            }
        }
    }
    if r >= 0 {
        crate::ffi::put(ret, ptr::null_mut());
    }
    r
}

/// Nobody handled the message.
unsafe fn leave_to_caller(mut m: Owned<sd_bus_message>, ret: *mut *mut sd_bus_message) -> c_int {
    if !ret.is_null() {
        check!(sd_bus_message_rewind(m.0, 1));
        *ret = m.take();
        return 1;
    }
    if (*(*m.0).header).type_ == SD_BUS_MESSAGE_METHOD_CALL {
        if debug_logging() {
            log_debug!("Unprocessed message call {}", describe(m.0));
        }
        check!(reply_error(
            m.0,
            SD_BUS_ERROR_UNKNOWN_OBJECT,
            &format!("Unknown object '{}'.", Na((*m.0).path))
        ));
    }
    1
}

/// If the program wants to end with the connection. In a loop that means to leave the loop.
pub(super) unsafe fn bus_exit_now(bus: *mut sd_bus, event: *mut sd_event) -> c_int {
    if (*bus).exited || !(*bus).exit_triggered || !(*bus).exit_on_disconnect {
        return 0;
    }
    (*bus).exited = true;
    log_debug!("Bus connection disconnected, exiting.");
    let event = if event.is_null() { (*bus).event } else { event };
    if !event.is_null() {
        return sd_event_exit(event, (*bus).exit_code);
    }
    libc::exit(libc::EXIT_FAILURE);
}

/// One step at a time: first all calls fail, then nothing is tracked any more, and then everybody is told that this is the end.
unsafe fn process_closing(bus: *mut sd_bus, ret: *mut *mut sd_bus_message) -> c_int {
    let first = (*bus)
        .reply_callbacks_order
        .first_key_value()
        .map(|(_, slot)| *slot);
    if let Some(slot) = first {
        let mut error = ErrorBuf::new();
        let e = if (*bus).exit_code < 0 {
            (*bus).exit_code
        } else {
            -ETIMEDOUT
        };
        bus_error_set_errno(error.out(), e, "Connection terminated");
        return fail_reply_callback(bus, slot, error.out());
    }
    if !(*bus).tracks.is_null() {
        bus_track_close((*bus).tracks);
        return 1;
    }

    let mut m = Owned::NULL;
    check!(new_local_signal(bus, c"Disconnected".as_ptr(), m.out()));
    // To leave it later: this detaches the bus from it.
    let event = sd_event_ref((*bus).event);
    sd_bus_close(bus);
    (*bus).current_message = m.0;
    (*bus).iteration_counter = (*bus).iteration_counter.wrapping_add(1);
    let mut r = process_filter(bus, m.0);
    if r == 0 {
        r = process_match(bus, m.0);
    }
    if r == 0 {
        (*bus).exit_triggered = true;
        bus_exit_now(bus, event);
        if !ret.is_null() {
            *ret = m.take();
        }
        r = 1;
    }
    (*bus).current_message = ptr::null_mut();
    sd_event_unref(event);
    r
}

/// Positive if something was done, and there may be a message then that nobody handled. 0 if there is nothing to do right now.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_process(bus: *mut sd_bus, ret: *mut *mut sd_bus_message) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    // Not from a callback.
    assert_return!((*bus).current_message.is_null(), -EBUSY);

    // A callback may drop the reference of the program.
    let _dont_destroy = Owned(sd_bus_ref(bus));
    let mut r = match (*bus).state {
        BusState::Unset => return -ENOTCONN,
        BusState::Closed => return -ECONNRESET,
        BusState::WatchBind => bus_socket_process_watch_bind(bus),
        BusState::Opening => bus_socket_process_opening(bus),
        BusState::Authenticating => bus_socket_process_authenticating(bus),
        BusState::Running | BusState::Hello => {
            let r = process_running(bus, ret);
            if r >= 0 {
                return r;
            }
            r
        }
        BusState::Closing => return process_closing(bus, ret),
    };
    if is_disconnect(r) {
        bus_enter_closing(bus, r);
        r = 1;
    } else if r < 0 {
        return r;
    }
    crate::ffi::put(ret, ptr::null_mut());
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_process_priority(
    bus: *mut sd_bus,
    _max_priority: i64,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    sd_bus_process(bus, ret)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_enqueue_for_read(
    bus: *mut sd_bus,
    m: *mut sd_bus_message,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EINVAL);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    // For whoever finds out while handling a message that something else has to happen before.
    check!(bus_rqueue_make_room(bus));
    let m = bus_message_ref_queued(m, bus);
    (*bus).rqueue.push_back(m);
    0
}

// Filters and matches

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_filter(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(callback.is_some(), -EINVAL);
    same_origin!(bus);
    let s = bus_slot_allocate(
        bus,
        ret_slot.is_null(),
        BusSlotType::FilterCallback,
        userdata,
    );
    (*s).filter_callback.callback = callback;
    (*bus).filter_callbacks_modified = true;
    list_prepend!(callbacks_next, callbacks_prev, (*bus).filter_callbacks, s);
    crate::ffi::put(ret_slot, s);
    0
}

/// The bus replied to `AddMatch()`.
unsafe extern "C" fn add_match_callback(
    m: *mut sd_bus_message,
    userdata: *mut c_void,
    ret_error: *mut sd_bus_error,
) -> c_int {
    let match_slot: *mut sd_bus_slot = userdata.cast();
    let c = &raw mut (*match_slot).match_callback;
    let bus = sd_bus_message_get_bus(m);
    sd_bus_slot_ref(match_slot);
    let failed = sd_bus_message_is_method_error(m, ptr::null()) != 0;
    if failed {
        let e = sd_bus_message_get_errno(m);
        sd_basic::log_debug_errno_field!(
            sd_basic::Errno::from_raw(e),
            "Unable to add match {}, failing connection: {}",
            Na((*c).match_string),
            bus_error_message(&raw const (*m).error, e)
        );
    } else {
        log_debug!("Match {} successfully installed.", Na((*c).match_string));
    }

    let r = if let Some(install_callback) = (*c).install_callback {
        // As if it had been called for the match, and not for the call.
        (*bus).current_slot = match_slot;
        (*bus).current_handler = Some(install_callback);
        (*bus).current_userdata = (*match_slot).userdata;
        let r = install_callback(m, (*match_slot).userdata, ret_error);
        (*bus).current_slot = (*c).install_slot;
        (*bus).current_handler = Some(add_match_callback);
        (*bus).current_userdata = userdata;
        r
    } else {
        if failed {
            bus_enter_closing(bus, -sd_bus_message_get_errno(m));
        }
        1
    };

    (*c).install_slot = sd_bus_slot_unref((*c).install_slot);
    if failed && (*match_slot).floating {
        bus_slot_disconnect(match_slot, true);
    }
    sd_bus_slot_unref(match_slot);
    r
}

pub(super) unsafe fn sd_bus_add_match_full(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    asynchronous: bool,
    match_: *const c_char,
    callback: sd_bus_message_handler_t,
    install_callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
    timeout_usec: u64,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!match_.is_null(), -EINVAL);
    same_origin!(bus);
    let components = match bus_match_parse(cs(match_)) {
        Ok(components) => components,
        Err(r) => return r,
    };

    let mut s = Owned(bus_slot_allocate(
        bus,
        ret_slot.is_null(),
        BusSlotType::MatchCallback,
        userdata,
    ));
    let c = &raw mut (*s.0).match_callback;
    (*c).callback = callback;
    (*c).install_callback = install_callback;

    // What only this library sends does not come over the bus.
    if (*bus).bus_client && bus_match_get_scope(&components) != BusMatchScope::Local {
        // To remove it later it has to be the same text.
        (*c).match_string = strdup(match_);
        if (*c).match_string.is_null() {
            return -ENOMEM;
        }
        if asynchronous {
            check!(bus_add_match_internal_async(
                bus,
                &raw mut (*c).install_slot,
                (*c).match_string,
                Some(add_match_callback),
                s.0.cast(),
                timeout_usec
            ));
            // We need a reference, but the call should not keep the bus.
            check!(sd_bus_slot_set_floating((*c).install_slot, 1));
        } else {
            check!(bus_add_match_internal(
                bus,
                (*c).match_string,
                timeout_usec,
                &raw mut (*c).after
            ));
        }
        (*s.0).match_added = true;
    }

    (*bus).match_callbacks_modified = true;
    bus_match_add(&raw mut (*bus).match_callbacks, &components, s.0);
    let s = s.take();
    crate::ffi::put(ret_slot, s);
    0
}
