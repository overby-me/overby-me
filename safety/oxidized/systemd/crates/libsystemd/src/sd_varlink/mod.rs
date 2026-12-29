//! `sd-varlink.h`, a port of `src/libsystemd/sd-varlink/sd-varlink.c`.
//!
//! The connections of the crate `sd-varlink` return what is to be done next, and own what they work on. In C a callback is called in the
//! middle of it, which may reply, close the connection, or give back the last reference to it or to the server. So there never is a Rust
//! reference to a connection or a server while a callback runs.
//!
//! Upstream's "fibers" are not part of the interface.

#![allow(
    unsafe_op_in_unsafe_fn,
    reason = "every line works with pointers to connections and servers. They are valid because the caller has a reference, or because \
              a function of this module took one"
)]
#![allow(
    clippy::panic_in_result_fn,
    reason = "assertions are those of C, about its own data structures and not about what is returned as an error"
)]

mod call;
mod connect;
mod process;
mod properties;
mod reply;
mod server;
mod service;
mod stream;

pub use call::*;
pub use connect::*;
pub use process::*;
pub use properties::*;
pub use reply::*;
pub use server::*;

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use ::sd_varlink::process::Child;
use sd_basic::time::Usec;

use crate::ffi::ref_unref;
use crate::sd_event::{sd_event_source, sd_event_source_disable_unref};
use crate::sd_json::{CResult, Ptr, Variant};
use stream::{Phase, Stream, close_many};

const TIMEOUT_DEFAULT: Usec = 45 * 1_000_000;
/// The kernel takes no more in a message.
const SCM_MAX_FD: usize = 253;

const ENOTCONN: c_int = -libc::ENOTCONN;
const EBUSY: c_int = -libc::EBUSY;

pub type sd_varlink_reply_flags_t = i64;
pub type sd_varlink_method_flags_t = i64;

const REPLY_ERROR: i64 = 1 << 0;
const REPLY_CONTINUES: i64 = 1 << 1;
const REPLY_LOCAL: i64 = 1 << 2;

const METHOD_ONEWAY: i64 = 1 << 0;
const METHOD_MORE: i64 = 1 << 1;
const METHOD_UPGRADE: i64 = 1 << 2;

pub type sd_varlink_method_t = Option<
    unsafe extern "C" fn(
        link: *mut sd_varlink,
        parameters: Ptr,
        flags: sd_varlink_method_flags_t,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_varlink_reply_t = Option<
    unsafe extern "C" fn(
        link: *mut sd_varlink,
        parameters: Ptr,
        error_id: *const c_char,
        flags: sd_varlink_reply_flags_t,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_varlink_upgrade_t = Option<
    unsafe extern "C" fn(
        link: *mut sd_varlink,
        input_fd: c_int,
        output_fd: c_int,
        userdata: *mut c_void,
    ) -> c_int,
>;

// Local ones, which do not come from the other side
const ERROR_DISCONNECTED: &CStr = c"io.systemd.Disconnected";
const ERROR_TIMEOUT: &CStr = c"io.systemd.TimedOut";
const ERROR_PROTOCOL: &CStr = c"io.systemd.Protocol";
/// For errnos
const ERROR_SYSTEM: &CStr = c"io.systemd.System";
const ERROR_INTERFACE_NOT_FOUND: &CStr = c"org.varlink.service.InterfaceNotFound";
const ERROR_METHOD_NOT_FOUND: &CStr = c"org.varlink.service.MethodNotFound";
const ERROR_METHOD_NOT_IMPLEMENTED: &CStr = c"org.varlink.service.MethodNotImplemented";
const ERROR_INVALID_PARAMETER: &CStr = c"org.varlink.service.InvalidParameter";
const ERROR_PERMISSION_DENIED: &CStr = c"org.varlink.service.PermissionDenied";
const ERROR_EXPECTED_MORE: &CStr = c"org.varlink.service.ExpectedMore";
const ERROR_EXPECTED_UPGRADE: &CStr = c"org.varlink.service.ExpectedUpgrade";

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// Not connected yet
    New,

    // Of clients
    IdleClient,
    AwaitingReply,
    AwaitingReplyMore,
    Calling,
    Called,
    Collecting,
    CollectingReply,
    ProcessingReply,

    // Of servers. "Processing" is as long as the callback runs, "pending" after that.
    IdleServer,
    ProcessingMethod,
    ProcessingMethodMore,
    ProcessingMethodOneway,
    ProcessingMethodUpgrade,
    ProcessedMethod,
    ProcessedMethodUpgrade,
    PendingMethod,
    PendingMethodMore,
    PendingMethodUpgrade,
    Upgrading,

    // At the end of both
    PendingDisconnect,
    PendingTimeout,
    ProcessingDisconnect,
    ProcessingTimeout,
    ProcessingFailure,
    Disconnected,
}

impl State {
    /// Whether the connection is good for something, even if `connect()` is not done yet.
    const fn is_alive(self) -> bool {
        !matches!(
            self,
            Self::New
                | Self::PendingDisconnect
                | Self::PendingTimeout
                | Self::ProcessingDisconnect
                | Self::ProcessingTimeout
                | Self::ProcessingFailure
                | Self::Disconnected
        )
    }

    /// Whether the callback has not replied yet, and should.
    const fn wants_reply(self) -> bool {
        matches!(
            self,
            Self::ProcessingMethod | Self::ProcessingMethodMore | Self::ProcessingMethodUpgrade
        )
    }

    const fn is_pending_method(self) -> bool {
        matches!(
            self,
            Self::PendingMethod | Self::PendingMethodMore | Self::PendingMethodUpgrade
        )
    }

    const fn can_reply(self) -> bool {
        self.wants_reply() || self.is_pending_method()
    }
}

/// What is sent if a callback returns without a reply.
enum Sentinel {
    None,
    /// A reply without parameters
    Empty,
    Error(CString),
}

impl Sentinel {
    const fn is_set(&self) -> bool {
        !matches!(self, Self::None)
    }
}

pub struct sd_varlink {
    n_ref: u32,
    state: State,
    /// Has a reference to the connection as well, until this is closed.
    server: *mut sd_varlink_server,
    stream: Stream,
    /// Calls without a reply
    n_pending: u32,

    reply_callback: sd_varlink_reply_t,
    upgrade_callback: sd_varlink_upgrade_t,

    /// The message that is worked on, and that returned pointers are a part of.
    current: Variant,
    current_collected: Variant,
    current_reply_flags: sd_varlink_reply_flags_t,

    /// For the next message
    pushed_fds: Vec<c_int>,

    /// With a sentinel: the last reply, held back until it is known whether there is another one.
    previous: Variant,
    previous_fds: Vec<c_int>,
    sentinel: Sentinel,

    userdata: *mut c_void,

    quit_event_source: *mut sd_event_source,
    defer_event_source: *mut sd_event_source,

    /// Ended when the connection is closed.
    exec: Option<Child>,
}

ref_unref!(sd_varlink, sd_varlink_ref, sd_varlink_unref);

impl Drop for sd_varlink {
    fn drop(&mut self) {
        assert!(self.server.is_null(), "the server has a reference");
        // SAFETY: nobody else has one anymore.
        unsafe { varlink_clear(self) };
    }
}

/// Holds a reference to a connection.
struct Link(*mut sd_varlink);

impl Link {
    fn new() -> Self {
        let mut stream = Stream::new();
        // SAFETY: there is no event loop yet.
        unsafe { stream.set_timeout(Phase::Other, TIMEOUT_DEFAULT) };
        Self(Box::into_raw(Box::new(sd_varlink {
            n_ref: 1,
            state: State::New,
            server: ptr::null_mut(),
            stream,
            n_pending: 0,
            reply_callback: None,
            upgrade_callback: None,
            current: Variant::NULL,
            current_collected: Variant::NULL,
            current_reply_flags: 0,
            pushed_fds: Vec::new(),
            previous: Variant::NULL,
            previous_fds: Vec::new(),
            sentinel: Sentinel::None,
            userdata: ptr::null_mut(),
            quit_event_source: ptr::null_mut(),
            defer_event_source: ptr::null_mut(),
            exec: None,
        })))
    }

    unsafe fn new_ref(v: *mut sd_varlink) -> Self {
        Self(sd_varlink_ref(v))
    }

    fn into_raw(mut self) -> *mut sd_varlink {
        std::mem::replace(&mut self.0, ptr::null_mut())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // SAFETY: this is the holder of a reference, or NULL.
        unsafe { sd_varlink_unref(self.0) };
    }
}

/// What a function of `sd-event.h` returned.
fn event_result(r: c_int) -> CResult {
    if r < 0 { Err(r) } else { Ok(()) }
}

unsafe fn varlink_phase(v: *const sd_varlink) -> Phase {
    let has_message = !(*v).current.is_null();
    match (*v).state {
        State::AwaitingReply | State::AwaitingReplyMore | State::Calling | State::Collecting
            if !has_message =>
        {
            Phase::AwaitingReply
        }
        State::IdleServer if !has_message => Phase::Reading,
        State::IdleClient => Phase::IdleClient,
        State::PendingMethod | State::PendingMethodMore | State::PendingMethodUpgrade => {
            Phase::PendingOutput
        }
        _ => Phase::Other,
    }
}

/// `ENOTCONN` after the connection was closed.
unsafe fn check_connected(v: *const sd_varlink) -> CResult {
    if (*v).state == State::Disconnected {
        return Err(ENOTCONN);
    }
    Ok(())
}

/// The message was dealt with.
unsafe fn varlink_clear_current(v: *mut sd_varlink) {
    let v = &mut *v;
    v.current = Variant::NULL;
    v.current_collected = Variant::NULL;
    v.current_reply_flags = 0;
    close_many(&mut v.stream.input_fds);
    v.previous = Variant::NULL;
    close_many(&mut v.previous_fds);
    v.sentinel = Sentinel::None;
}

unsafe fn varlink_clear(v: *mut sd_varlink) {
    // First, since epoll does not notice that a descriptor is closed if there is another one for the same file.
    sd_varlink_detach_event(v);
    varlink_clear_current(v);
    Stream::clear(&raw mut (*v).stream);
    close_many(&mut (*v).pushed_fds);
    (*v).exec = None;
}

unsafe fn disable_unref(source: *mut *mut sd_event_source) {
    let s = source.replace(ptr::null_mut());
    sd_event_source_disable_unref(s);
}

/// `free_and_strdup()`: the same text stays where it is. Whether it was another one.
unsafe fn set_c_string(place: *mut Option<CString>, s: *const c_char) -> c_int {
    let s = (!s.is_null()).then(|| CStr::from_ptr(s));
    if (*place).as_deref() == s {
        return 0;
    }
    *place = s.map(CStr::to_owned);
    1
}

fn c_str_ptr(s: Option<&CString>) -> *const c_char {
    s.map_or(ptr::null(), |s| s.as_ptr())
}
