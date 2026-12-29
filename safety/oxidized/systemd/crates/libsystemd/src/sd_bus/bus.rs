//! `sd-bus.c`: the bus object, its settings, and paths. How it is opened is in [`super::open`], what it does in [`super::process`].

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, VaList, c_char, c_int, c_void};
use std::ptr;

use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::safe_close;
use sd_basic::log_debug;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{Usec, parse_sec};

use super::creds::*;
use super::event::{bus_detach_io_events, disable_unref, sd_bus_detach_event};
use super::internal::*;
use super::message::*;
use super::open::{DEFAULT_SYSTEM_BUS, DEFAULT_USER_BUS, bus_choose_default};
use super::process::{bus_ensure_running, bus_exit_now, sd_bus_add_match_full};
use super::signature::{SD_BUS_TYPE_UNIX_FD, bus_type_is_valid};
use super::slot::bus_slot_disconnect;
use super::types::*;
use super::util::*;
use crate::origin_id::origin_id_query;
use crate::sd_id128::sd_id128_t;

const SD_BUS_DEFAULT: usize = 1;
const SD_BUS_DEFAULT_USER: usize = 2;
const SD_BUS_DEFAULT_SYSTEM: usize = 3;

/// The caller may name one of the default buses instead of a bus. NULL if there is none.
pub(super) unsafe fn bus_resolve(bus: *mut sd_bus) -> *mut sd_bus {
    match bus.addr() {
        SD_BUS_DEFAULT => *bus_choose_default().1,
        SD_BUS_DEFAULT_USER => DEFAULT_USER_BUS.with(Cell::get),
        SD_BUS_DEFAULT_SYSTEM => DEFAULT_SYSTEM_BUS.with(Cell::get),
        _ => bus,
    }
}

/// Whether the bus was made before a `fork()`, or by another copy of this library.
pub(super) unsafe fn bus_origin_changed(bus: *mut sd_bus) -> bool {
    (*bus).origin_id != origin_id_query()
}

/// What nearly every function begins with.
macro_rules! resolve {
    ($bus:ident) => {{
        assert_return!(!$bus.is_null(), -EINVAL);
        let bus = $crate::sd_bus::bus::bus_resolve($bus);
        assert_return!(!bus.is_null(), -ENOPKG);
        bus
    }};
}
pub(super) use resolve;

macro_rules! same_origin {
    ($bus:expr) => {
        assert_return!(!$crate::sd_bus::bus::bus_origin_changed($bus), -ECHILD)
    };
}
pub(super) use same_origin;

pub(super) unsafe fn bus_close_io_fds(b: *mut sd_bus) {
    bus_detach_io_events(b);
    if (*b).input_fd != (*b).output_fd {
        safe_close((*b).output_fd);
    }
    safe_close((*b).input_fd);
    (*b).input_fd = -EBADF;
    (*b).output_fd = -EBADF;
}

pub(super) unsafe fn bus_close_inotify_fd(b: *mut sd_bus) {
    disable_unref(&raw mut (*b).inotify_event_source);
    safe_close(std::mem::replace(&mut (*b).inotify_fd, -EBADF));
    (*b).inotify_watches.clear();
}

pub(super) unsafe fn bus_close_fds(b: *mut sd_bus) {
    bus_close_io_fds(b);
    bus_close_inotify_fd(b);
    safe_close(std::mem::replace(&mut (*b).pidfd, -EBADF));
}

unsafe fn bus_reset_queues(b: *mut sd_bus) {
    while let Some(m) = (*b).rqueue.pop_back() {
        bus_message_unref_queued(m, b);
    }
    while let Some(m) = (*b).wqueue.pop_back() {
        bus_message_unref_queued(m, b);
    }
}

/// So that ssh does not stay around.
pub(super) unsafe fn bus_terminate_busexec(b: *mut sd_bus) {
    let pid = std::mem::replace(&mut (*b).busexec_pid, 0);
    if pid > 0 {
        libc::kill(pid, libc::SIGTERM);
        libc::kill(pid, libc::SIGCONT);
        while libc::waitpid(pid, ptr::null_mut(), 0) < 0 && errno() == EINTR {}
    }
}

unsafe fn bus_free(b: *mut sd_bus) {
    assert!(
        (*b).track_queue.is_null() && (*b).tracks.is_null(),
        "each track has a reference to its bus"
    );
    (*b).state = BusState::Closed;
    sd_bus_detach_event(b);
    // Those that do not float have a reference to the bus. The others may still be in use by the program, but nothing happens to them
    // any more.
    while !(*b).slots.is_null() {
        bus_slot_disconnect((*b).slots, true);
    }
    if !(*b).default_bus_ptr.is_null() {
        *(*b).default_bus_ptr = ptr::null_mut();
    }
    bus_close_fds(b);
    for p in [
        (*b).label,
        (*b).unique_name,
        (*b).auth_buffer,
        (*b).address,
        (*b).machine,
        (*b).description,
        (*b).patch_sender,
        (*b).exec_path,
    ] {
        free(p);
    }
    free((*b).rbuffer);
    strv_free((*b).exec_argv);
    close_many((*b).fds, (*b).n_fds);
    free((*b).fds);
    bus_reset_queues(b);
    drop(Box::from_raw(b));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_new(ret: *mut *mut sd_bus) -> c_int {
    assert_return!(!ret.is_null(), -EINVAL);
    *ret = Box::into_raw(Box::new(sd_bus {
        n_ref: 1,
        state: BusState::Unset,
        input_fd: -EBADF,
        output_fd: -EBADF,
        inotify_fd: -EBADF,
        exit_code: libc::EXIT_FAILURE,
        message_version: 1,
        can_fds: false,
        bus_client: false,
        ucred_valid: false,
        is_server: false,
        anonymous_auth: false,
        prefer_readv: false,
        prefer_writev: false,
        match_callbacks_modified: false,
        filter_callbacks_modified: false,
        nodes_modified: false,
        trusted: false,
        allow_interactive_authorization: false,
        exit_on_disconnect: false,
        exited: false,
        exit_triggered: false,
        is_local: false,
        watch_bind: false,
        is_monitor: false,
        accept_fd: true,
        attach_timestamp: false,
        connected_signal: false,
        close_on_exit: true,
        runtime_scope: None,
        rbuffer: ptr::null_mut(),
        rbuffer_size: 0,
        rqueue: VecDeque::new(),
        wqueue: VecDeque::new(),
        windex: 0,
        cookie: 0,
        read_counter: 0,
        unique_name: ptr::null_mut(),
        match_callbacks: BusMatchNode::new(BusMatchNodeType::Root, ptr::null_mut()),
        reply_callbacks_prioq: BTreeSet::new(),
        reply_callbacks: HashMap::new(),
        reply_callbacks_order: BTreeMap::new(),
        reply_seqnum: 0,
        filter_callbacks: ptr::null_mut(),
        nodes: HashMap::new(),
        vtable_methods: HashMap::new(),
        vtable_properties: HashMap::new(),
        sockaddr: SockAddr::zeroed(),
        sockaddr_size: 0,
        nspid: 0,
        machine: ptr::null_mut(),
        server_id: sd_basic::id128::Id128::NULL.into(),
        address: ptr::null_mut(),
        address_index: 0,
        connect_as_uid: libc::uid_t::MAX,
        connect_as_gid: libc::gid_t::MAX,
        last_connect_error: 0,
        auth: BusAuth::Invalid,
        auth_index: 0,
        auth_iovec: [libc::iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        }; 3],
        auth_rbegin: 0,
        auth_buffer: ptr::null_mut(),
        auth_timeout: 0,
        ucred: libc::ucred {
            pid: 0,
            uid: libc::uid_t::MAX,
            gid: libc::gid_t::MAX,
        },
        label: ptr::null_mut(),
        groups: None,
        sockaddr_peer: SockAddr::zeroed(),
        sockaddr_size_peer: 0,
        pidfd: -EBADF,
        creds_mask: SD_BUS_CREDS_WELL_KNOWN_NAMES | SD_BUS_CREDS_UNIQUE_NAME,
        fds: ptr::null_mut(),
        n_fds: 0,
        got_ctrunc: false,
        exec_path: ptr::null_mut(),
        exec_argv: ptr::null_mut(),
        origin_id: origin_id_query(),
        busexec_pid: 0,
        iteration_counter: 0,
        input_io_event_source: ptr::null_mut(),
        output_io_event_source: ptr::null_mut(),
        time_event_source: ptr::null_mut(),
        quit_event_source: ptr::null_mut(),
        inotify_event_source: ptr::null_mut(),
        event: ptr::null_mut(),
        event_priority: 0,
        tid: 0,
        current_message: ptr::null_mut(),
        current_slot: ptr::null_mut(),
        current_handler: None,
        current_userdata: ptr::null_mut(),
        default_bus_ptr: ptr::null_mut(),
        description: ptr::null_mut(),
        patch_sender: ptr::null_mut(),
        track_queue: ptr::null_mut(),
        slots: ptr::null_mut(),
        tracks: ptr::null_mut(),
        inotify_watches: Vec::new(),
        method_call_timeout: 0,
    }));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_ref(bus: *mut sd_bus) -> *mut sd_bus {
    if bus.is_null() || bus_origin_changed(bus) {
        return ptr::null_mut();
    }
    (*bus).n_ref += 1;
    bus
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_unref(bus: *mut sd_bus) -> *mut sd_bus {
    if bus.is_null() || bus_origin_changed(bus) {
        return ptr::null_mut();
    }
    assert!((*bus).n_ref > 0, "a reference to a freed object");
    (*bus).n_ref -= 1;
    if (*bus).n_ref == 0 {
        bus_free(bus);
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_close(bus: *mut sd_bus) {
    if bus.is_null() || (*bus).state == BusState::Closed || bus_origin_changed(bus) {
        return;
    }
    bus_terminate_busexec(bus);
    bus_set_state(bus, BusState::Closed);
    sd_bus_detach_event(bus);
    // Those that the program still has keep the bus.
    bus_reset_queues(bus);
    bus_close_fds(bus);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_close_unref(bus: *mut sd_bus) -> *mut sd_bus {
    if bus.is_null() || bus_origin_changed(bus) {
        return ptr::null_mut();
    }
    sd_bus_close(bus);
    sd_bus_unref(bus)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_flush_close_unref(bus: *mut sd_bus) -> *mut sd_bus {
    if bus.is_null() || bus_origin_changed(bus) {
        return ptr::null_mut();
    }
    // Otherwise the next line may wait forever.
    bus_terminate_busexec(bus);
    super::process::sd_bus_flush(bus);
    sd_bus_close_unref(bus)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_try_close(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    -EOPNOTSUPP
}

pub(super) unsafe fn bus_set_state(bus: *mut sd_bus, state: BusState) {
    if state == (*bus).state {
        return;
    }
    log_debug!(
        "Bus {}: changing state {} \u{2192} {}",
        Na((*bus).description),
        (*bus).state.as_str(),
        state.as_str()
    );
    (*bus).state = state;
}

// Settings

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_address(bus: *mut sd_bus, address: *const c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    assert_return!(!address.is_null(), -EINVAL);
    same_origin!(bus);
    free_and_strdup(&raw mut (*bus).address, address)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_fd(
    bus: *mut sd_bus,
    input_fd: c_int,
    output_fd: c_int,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    assert_return!(input_fd >= 0, -EBADF);
    assert_return!(output_fd >= 0, -EBADF);
    same_origin!(bus);
    (*bus).input_fd = input_fd;
    (*bus).output_fd = output_fd;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_exec(
    bus: *mut sd_bus,
    path: *const c_char,
    argv: *const *mut c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    assert_return!(!path.is_null(), -EINVAL);
    assert_return!(!argv.is_null() && !(*argv).is_null(), -EINVAL);
    same_origin!(bus);
    let argv: Vec<_> = strv_iter(argv).map(|a| cs(a)).collect();
    let Ok(argv) = crate::ffi::strv(&argv) else {
        return -ENOMEM;
    };
    let mut argv = Owned(argv);
    check!(free_and_strdup(&raw mut (*bus).exec_path, path));
    strv_free((*bus).exec_argv);
    (*bus).exec_argv = argv.take();
    0
}

/// Settings that can only be changed before the bus is started.
macro_rules! setters {
    ($($name:ident $field:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(bus: *mut sd_bus, b: c_int) -> c_int {
            let bus = resolve!(bus);
            assert_return!((*bus).state == BusState::Unset, -EPERM);
            same_origin!(bus);
            (*bus).$field = b != 0;
            0
        }
    )*};
}

setters! {
    sd_bus_set_monitor is_monitor;
    sd_bus_negotiate_fds accept_fd;
    sd_bus_set_anonymous anonymous_auth;
    sd_bus_set_trusted trusted;
    sd_bus_set_watch_bind watch_bind;
    sd_bus_set_connected_signal connected_signal;
}

macro_rules! getters {
    ($($name:ident $field:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(bus: *mut sd_bus) -> c_int {
            let bus = resolve!(bus);
            same_origin!(bus);
            (*bus).$field.into()
        }
    )*};
}

getters! {
    sd_bus_is_monitor is_monitor;
    sd_bus_is_anonymous anonymous_auth;
    sd_bus_is_trusted trusted;
    sd_bus_is_server is_server;
    sd_bus_is_bus_client bus_client;
    sd_bus_get_watch_bind watch_bind;
    sd_bus_get_connected_signal connected_signal;
    sd_bus_get_allow_interactive_authorization allow_interactive_authorization;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_bus_client(bus: *mut sd_bus, b: c_int) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    assert_return!((*bus).patch_sender.is_null(), -EPERM);
    same_origin!(bus);
    (*bus).bus_client = b != 0;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_negotiate_timestamp(bus: *mut sd_bus, b: c_int) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    if matches!((*bus).state, BusState::Closing | BusState::Closed) {
        return -ENOTCONN;
    }
    // No bus sends timestamps. Only the messages that this library makes up have one.
    (*bus).attach_timestamp = b != 0;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_negotiate_creds(bus: *mut sd_bus, b: c_int, mask: u64) -> c_int {
    let bus = resolve!(bus);
    assert_return!(mask <= SD_BUS_CREDS_ALL, -EINVAL);
    same_origin!(bus);
    if matches!((*bus).state, BusState::Closing | BusState::Closed) {
        return -ENOTCONN;
    }
    if b != 0 {
        (*bus).creds_mask |= mask;
    } else {
        (*bus).creds_mask &= !mask;
    }
    // Matches need the names.
    (*bus).creds_mask |= SD_BUS_CREDS_WELL_KNOWN_NAMES | SD_BUS_CREDS_UNIQUE_NAME;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_server(
    bus: *mut sd_bus,
    b: c_int,
    server_id: sd_id128_t,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(
        b != 0 || sd_basic::id128::Id128::from(server_id).is_null(),
        -EINVAL
    );
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    same_origin!(bus);
    (*bus).is_server = b != 0;
    (*bus).server_id = server_id;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_description(
    bus: *mut sd_bus,
    description: *const c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    same_origin!(bus);
    free_and_strdup(&raw mut (*bus).description, description)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_allow_interactive_authorization(
    bus: *mut sd_bus,
    b: c_int,
) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    (*bus).allow_interactive_authorization = b != 0;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_exit_on_disconnect(bus: *mut sd_bus, b: c_int) -> c_int {
    let bus = resolve!(bus);
    // Only counts if the other side disconnected, and may have happened already.
    (*bus).exit_on_disconnect = b != 0;
    bus_exit_now(bus, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_exit_on_disconnect(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    (*bus).exit_on_disconnect.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_close_on_exit(bus: *mut sd_bus, b: c_int) -> c_int {
    let bus = resolve!(bus);
    (*bus).close_on_exit = b != 0;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_close_on_exit(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    (*bus).close_on_exit.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_sender(bus: *mut sd_bus, sender: *const c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!(*bus).bus_client, -EPERM);
    assert_return!(sender.is_null() || service_name_is_valid(sender), -EINVAL);
    free_and_strdup(&raw mut (*bus).patch_sender, sender)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_sender(bus: *mut sd_bus, ret: *mut *const c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*bus).patch_sender.is_null() {
        return -ENODATA;
    }
    *ret = (*bus).patch_sender;
    0
}

const fn runtime_scope_to_string(scope: Option<RuntimeScope>) -> *const c_char {
    match scope {
        Some(RuntimeScope::System) => c"system".as_ptr(),
        Some(RuntimeScope::User) => c"user".as_ptr(),
        Some(RuntimeScope::Global) => c"global".as_ptr(),
        None => ptr::null(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_description(
    bus: *mut sd_bus,
    ret: *mut *const c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    let mut d = (*bus).description.cast_const();
    if d.is_null() {
        d = runtime_scope_to_string((*bus).runtime_scope);
    }
    if d.is_null() {
        return -ENXIO;
    }
    *ret = d;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_scope(bus: *mut sd_bus, ret: *mut *const c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    let scope = runtime_scope_to_string((*bus).runtime_scope);
    if scope.is_null() {
        return -ENODATA;
    }
    *ret = scope;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_address(bus: *mut sd_bus, ret: *mut *const c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    if (*bus).address.is_null() {
        return -ENODATA;
    }
    *ret = (*bus).address;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_creds_mask(bus: *mut sd_bus, ret: *mut u64) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    *ret = (*bus).creds_mask;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_set_method_call_timeout(bus: *mut sd_bus, usec: u64) -> c_int {
    let bus = resolve!(bus);
    (*bus).method_call_timeout = usec;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_method_call_timeout(bus: *mut sd_bus, ret: *mut u64) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*bus).method_call_timeout == 0 {
        // Only read once. Whoever wants to change it later has a function for that.
        let from_environment: Option<Usec> =
            secure_getenv("SYSTEMD_BUS_TIMEOUT").and_then(|e| parse_sec(&e).ok());
        (*bus).method_call_timeout = from_environment
            .filter(|usec| *usec != 0)
            .unwrap_or(BUS_DEFAULT_TIMEOUT);
    }
    *ret = (*bus).method_call_timeout;
    0
}

// State

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_is_open(bus: *mut sd_bus) -> c_int {
    if bus.is_null() {
        return 0;
    }
    let bus = resolve!(bus);
    same_origin!(bus);
    (*bus).state.is_open().into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_is_ready(bus: *mut sd_bus) -> c_int {
    if bus.is_null() {
        return 0;
    }
    let bus = resolve!(bus);
    same_origin!(bus);
    ((*bus).state == BusState::Running).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_can_send(bus: *mut sd_bus, type_: c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state != BusState::Unset, -ENOTCONN);
    same_origin!(bus);
    if (*bus).is_monitor {
        return 0;
    }
    if type_ as u8 == SD_BUS_TYPE_UNIX_FD {
        if !(*bus).accept_fd {
            return 0;
        }
        check!(bus_ensure_running(bus));
        return (*bus).can_fds.into();
    }
    bus_type_is_valid(type_ as u8).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_bus_id(bus: *mut sd_bus, ret: *mut sd_id128_t) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    check!(bus_ensure_running(bus));
    *ret = (*bus).server_id;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_n_queued_read(bus: *mut sd_bus, ret: *mut u64) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    let queue = &(*bus).rqueue;
    *ret = queue.len() as u64;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_n_queued_write(bus: *mut sd_bus, ret: *mut u64) -> c_int {
    let bus = resolve!(bus);
    same_origin!(bus);
    assert_return!(!ret.is_null(), -EINVAL);
    let queue = &(*bus).wqueue;
    *ret = queue.len() as u64;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_pending_method_calls(bus: *mut sd_bus) -> c_int {
    if bus.is_null() {
        return 0;
    }
    let bus = resolve!(bus);
    if !(*bus).state.is_open() {
        return 0;
    }
    let calls = &(*bus).reply_callbacks;
    c_int::try_from(calls.len()).unwrap_or(c_int::MAX)
}

macro_rules! current {
    ($($name:ident $field:ident: $t:ty, $none:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(bus: *mut sd_bus) -> $t {
            let bus = bus_resolve(bus);
            assert_return!(!bus.is_null(), $none);
            (*bus).$field
        }
    )*};
}

current! {
    sd_bus_get_event event: *mut sd_event, ptr::null_mut();
    sd_bus_get_current_message current_message: *mut sd_bus_message, ptr::null_mut();
    sd_bus_get_current_slot current_slot: *mut sd_bus_slot, ptr::null_mut();
    sd_bus_get_current_handler current_handler: sd_bus_message_handler_t, None;
    sd_bus_get_current_userdata current_userdata: *mut c_void, ptr::null_mut();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_match(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    match_: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    sd_bus_add_match_full(bus, ret_slot, false, match_, callback, None, userdata, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_add_match_async(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    match_: *const c_char,
    callback: sd_bus_message_handler_t,
    install_callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    sd_bus_add_match_full(
        bus,
        ret_slot,
        true,
        match_,
        callback,
        install_callback,
        userdata,
        0,
    )
}

// Paths

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_path_encode(
    prefix: *const c_char,
    external_id: *const c_char,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(object_path_is_valid(prefix), -EINVAL);
    assert_return!(!external_id.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    let prefix = cs(prefix);
    let slash: &[u8] = if prefix == b"/" { b"" } else { b"/" };
    let s = to_c([prefix, slash, &label_escape(cs(external_id))].concat());
    if s.is_null() {
        return -ENOMEM;
    }
    *ret = s;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_path_decode(
    path: *const c_char,
    prefix: *const c_char,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(object_path_is_valid(prefix), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    let e = object_path_startswith(path, prefix);
    if e.is_null() {
        *ret = ptr::null_mut();
        return 0;
    }
    // An empty string if this is the prefix itself, for the root of whatever the paths stand for.
    let s = to_c(label_unescape(cs(e)));
    if s.is_null() {
        return -ENOMEM;
    }
    *ret = s;
    1
}

unsafe fn path_encode_many(path_template: &[u8], mut labels: VaList<'_>) -> Option<Vec<u8>> {
    let mut parts = path_template.split(|c| *c == b'%');
    let mut path = parts.next().unwrap_or_default().to_vec();
    for part in parts {
        let label = opt_cs(labels.next_arg::<*const c_char>())?;
        path.extend(label_escape(label));
        path.extend(part);
    }
    Some(path)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_path_encode_many(
    ret: *mut *mut c_char,
    path_template: *const c_char,
    args: ...
) -> c_int {
    assert_return!(!ret.is_null(), -EINVAL);
    assert_return!(!path_template.is_null(), -EINVAL);
    let Some(path) = path_encode_many(cs(path_template), args) else {
        return -EINVAL;
    };
    let path = to_c(path);
    if path.is_null() {
        return -ENOMEM;
    }
    *ret = path;
    0
}

/// What the `%` of a template stand for, one for each label at most. `None` if the path does not fit.
fn path_decode_many<'a>(path: &'a [u8], path_template: &[u8]) -> Option<Vec<&'a [u8]>> {
    let mut labels = Vec::new();
    let (mut path, mut template) = (path, path_template);
    while let Some(l) = template.iter().position(|c| *c == b'%') {
        path = path.strip_prefix(&template[..l])?;
        template = &template[l + 1..];
        let end = |s: &[u8]| s.iter().position(|c| *c == b'/').unwrap_or(s.len());
        let (suffix, template_rest) = template.split_at(end(template));
        let (label, path_rest) = path.split_at(end(path));
        labels.push(label.strip_suffix(suffix)?);
        (path, template) = (path_rest, template_rest);
    }
    (path == template).then_some(labels)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_path_decode_many(
    path: *const c_char,
    path_template: *const c_char,
    mut args: ...
) -> c_int {
    assert_return!(!path.is_null(), -EINVAL);
    assert_return!(!path_template.is_null(), -EINVAL);
    let Some(labels) = path_decode_many(cs(path), cs(path_template)) else {
        return 0;
    };
    let labels: Vec<_> = labels
        .into_iter()
        .map(|label| to_c(label_unescape(label)))
        .collect();
    if labels.iter().any(|label| label.is_null()) {
        labels.into_iter().for_each(|label| free(label));
        return -ENOMEM;
    }
    // Nothing is written unless all of it fits.
    for label in labels {
        let ret = args.next_arg::<*mut *mut c_char>();
        if ret.is_null() {
            free(label);
        } else {
            *ret = label;
        }
    }
    1
}

pub(super) const DRIVER: &CStr = c"org.freedesktop.DBus";
pub(super) const DRIVER_PATH: &CStr = c"/org/freedesktop/DBus";
