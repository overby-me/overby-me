//! `bus-message.c`: what a message is, and how it is made. [`append`] and [`read`] are for what is in it.

mod append;
mod parse;
mod read;

pub use append::*;
pub(super) use parse::bus_message_from_malloc;
pub use read::*;

use std::ffi::{CStr, VaList, c_char, c_int};
use std::ptr;

use sd_basic::log_debug;

use super::bus::{bus_resolve, sd_bus_get_method_call_timeout, sd_bus_ref, sd_bus_unref};
use super::creds::{
    SD_BUS_CREDS_SELINUX_CONTEXT, SD_BUS_CREDS_UNIQUE_NAME, SD_BUS_CREDS_WELL_KNOWN_NAMES,
    bus_creds_done,
};
use super::error::{
    sd_bus_error_get_errno, sd_bus_error_is_set, sd_bus_error_set_errno, sd_bus_error_set_errnofv,
    sd_bus_error_setfv,
};
use super::internal::*;
use super::signature::*;
use super::types::*;
use super::util::*;

pub(super) const HEADER_SIZE: usize = size_of::<BusMessageHeader>();

pub(super) unsafe fn bus_message_need_bswap(m: *const sd_bus_message) -> bool {
    (*(*m).header).endian != BUS_NATIVE_ENDIAN
}

unsafe fn u16_of(m: *const sd_bus_message, u: u16) -> u16 {
    if bus_message_need_bswap(m) {
        u.swap_bytes()
    } else {
        u
    }
}

unsafe fn u32_of(m: *const sd_bus_message, u: u32) -> u32 {
    if bus_message_need_bswap(m) {
        u.swap_bytes()
    } else {
        u
    }
}

unsafe fn u64_of(m: *const sd_bus_message, u: u64) -> u64 {
    if bus_message_need_bswap(m) {
        u.swap_bytes()
    } else {
        u
    }
}

pub(super) unsafe fn bus_message_cookie(m: *const sd_bus_message) -> u64 {
    u32_of(m, (*(*m).header).serial).into()
}

pub(super) unsafe fn bus_message_body_begin(m: *const sd_bus_message) -> usize {
    HEADER_SIZE + align8((*m).fields_size)
}

pub(super) unsafe fn bus_message_size(m: *const sd_bus_message) -> usize {
    bus_message_body_begin(m) + (*m).body_size
}

/// Where a pointer into the `size` bytes at `old` points after they were moved to `new`.
unsafe fn adjust_pointer<T>(p: *const T, old: *const u8, size: usize, new: *mut u8) -> *const T {
    if p.is_null() || ptr::eq(old, new) {
        return p;
    }
    match p.addr().checked_sub(old.addr()) {
        Some(offset) if offset < size => new.add(offset).cast(),
        _ => p,
    }
}

unsafe fn message_free_part(m: *mut sd_bus_message, part: *mut BusMessageBodyPart) {
    if (*part).memfd >= 0 {
        if !(*part).mmap_begin.is_null() {
            libc::munmap((*part).mmap_begin, (*part).mapped);
        }
        libc::close((*part).memfd);
    } else if (*part).munmap_this {
        // Not erased even if it is sensitive: nobody knows whether it can be written to.
        libc::munmap((*part).mmap_begin, (*part).mapped);
    } else {
        // Padding is a constant.
        if (*m).sensitive && !(*part).is_zero && !(*part).data.is_null() {
            libc::explicit_bzero((*part).data.cast(), (*part).size);
        }
        if (*part).free_this {
            free((*part).data);
        }
    }
    if part != &raw mut (*m).body {
        drop(Box::from_raw(part));
    }
}

unsafe fn message_reset_parts(m: *mut sd_bus_message) {
    let mut part = &raw mut (*m).body;
    while (*m).n_body_parts > 0 {
        let next = (*part).next;
        message_free_part(m, part);
        part = next;
        (*m).n_body_parts -= 1;
    }
    (*m).body_end = ptr::null_mut();
    (*m).cached_rindex_part = ptr::null_mut();
    (*m).cached_rindex_part_begin = 0;
}

unsafe fn message_get_last_container(m: *mut sd_bus_message) -> *mut BusMessageContainer {
    let containers = &mut (*m).containers;
    containers
        .last_mut()
        .map_or(&raw mut (*m).root_container, ptr::from_mut)
}

unsafe fn message_free_last_container(m: *mut sd_bus_message) {
    if let Some(c) = (*m).containers.pop() {
        free(c.signature);
        free(c.peeked_signature);
    }
}

unsafe fn message_reset_containers(m: *mut sd_bus_message) {
    while !(*m).containers.is_empty() {
        message_free_last_container(m);
    }
    (*m).root_container.index = 0;
}

unsafe fn message_free(m: *mut sd_bus_message) {
    message_reset_parts(m);
    if (*m).free_header {
        free((*m).header);
    }
    // The references to the bus are gone already, one with each reference of a user.
    if (*m).free_fds {
        close_many((*m).fds, (*m).n_fds);
        free((*m).fds);
    }
    message_reset_containers(m);
    free((*m).root_container.signature);
    free((*m).root_container.peeked_signature);
    bus_creds_done(&raw mut (*m).creds);
    free((*m).label);
    drop(Box::from_raw(m));
}

/// Without a header, and with one reference that also is one to the bus.
unsafe fn message_allocate(bus: *mut sd_bus) -> *mut sd_bus_message {
    let m = Box::into_raw(Box::new(sd_bus_message {
        n_ref: 1,
        n_queued: 0,
        bus: sd_bus_ref(bus),
        reply_cookie: 0,
        path: ptr::null(),
        interface: ptr::null(),
        member: ptr::null(),
        destination: ptr::null(),
        sender: ptr::null(),
        error: sd_bus_error::NULL,
        creds: sd_bus_creds::EMPTY,
        monotonic: 0,
        realtime: 0,
        seqnum: 0,
        sealed: false,
        dont_send: false,
        allow_fds: false,
        free_header: false,
        free_fds: false,
        poisoned: false,
        sensitive: false,
        header: ptr::null_mut(),
        inline_header: BusMessageHeader {
            endian: BUS_NATIVE_ENDIAN,
            type_: 0,
            flags: 0,
            version: 0,
            body_size: 0,
            serial: 0,
            fields_size: 0,
        },
        fields_size: 0,
        body_size: 0,
        user_body_size: 0,
        body: BusMessageBodyPart::EMPTY,
        body_end: ptr::null_mut(),
        n_body_parts: 0,
        rindex: 0,
        cached_rindex_part: ptr::null_mut(),
        cached_rindex_part_begin: 0,
        n_fds: 0,
        fds: ptr::null_mut(),
        root_container: BusMessageContainer::ZERO,
        containers: Vec::new(),
        iovec: Vec::new(),
        label: ptr::null_mut(),
        enforced_reply_signature: ptr::null(),
        timeout: 0,
        read_counter: 0,
    }));
    (*m).header = &raw mut (*m).inline_header;
    m
}

/// Room for `size` more bytes of fields, after padding. NULL if there is none.
unsafe fn message_extend_fields(m: *mut sd_bus_message, size: usize) -> *mut u8 {
    if (*m).poisoned {
        return ptr::null_mut();
    }
    let old_size = HEADER_SIZE + (*m).fields_size;
    let start = align8(old_size);
    let new_size = start.saturating_add(size);
    if new_size > u32::MAX as usize {
        (*m).poisoned = true;
        return ptr::null_mut();
    }

    let old: *mut u8 = (*m).header.cast();
    if old_size == new_size {
        return old.add(old_size);
    }
    let new: *mut u8 = if (*m).free_header {
        libc::realloc(old.cast(), align8(new_size)).cast()
    } else {
        let new = libc::malloc(align8(new_size));
        if !new.is_null() {
            new.cast::<BusMessageHeader>().write((*m).inline_header);
        }
        new.cast()
    };
    if new.is_null() {
        (*m).poisoned = true;
        return ptr::null_mut();
    }
    ptr::write_bytes(new.add(old_size), 0, start - old_size);

    (*m).header = new.cast();
    (*m).fields_size = new_size - HEADER_SIZE;
    for p in [
        &raw mut (*m).path,
        &raw mut (*m).interface,
        &raw mut (*m).member,
        &raw mut (*m).destination,
        &raw mut (*m).sender,
        &raw mut (*m).error.name,
    ] {
        *p = adjust_pointer(*p, old, old_size, new);
    }
    (*m).free_header = true;
    new.add(start)
}

/// A field with a string or an object path. `ret` is where the string is from now on.
unsafe fn message_append_field_string(
    m: *mut sd_bus_message,
    h: u8,
    type_: u8,
    s: *const c_char,
    ret: *mut *const c_char,
) -> c_int {
    let l = libc::strlen(s);
    let Ok(l32) = u32::try_from(l) else {
        return -EINVAL;
    };
    // The number of the field, a variant with the signature of one type, the length and the string.
    let p = message_extend_fields(m, 4 + 4 + l + 1);
    if p.is_null() {
        return -ENOMEM;
    }
    p.cast::<[u8; 4]>().write([h, 1, type_, 0]);
    p.add(4).cast::<[u8; 4]>().write(l32.to_ne_bytes());
    ptr::copy_nonoverlapping(s.cast(), p.add(8), l + 1);
    *ret = p.add(8).cast();
    0
}

unsafe fn message_append_field_signature(m: *mut sd_bus_message, h: u8, s: *const c_char) -> c_int {
    let l = libc::strlen(s);
    if l > SD_BUS_MAXIMUM_SIGNATURE_LENGTH {
        return -EINVAL;
    }
    let p = message_extend_fields(m, 4 + 1 + l + 1);
    if p.is_null() {
        return -ENOMEM;
    }
    p.cast::<[u8; 5]>()
        .write([h, 1, SD_BUS_TYPE_SIGNATURE, 0, l as u8]);
    ptr::copy_nonoverlapping(s.cast(), p.add(5), l + 1);
    0
}

unsafe fn message_append_field_uint32(m: *mut sd_bus_message, h: u8, x: u32) -> c_int {
    let p = message_extend_fields(m, 4 + 4);
    if p.is_null() {
        return -ENOMEM;
    }
    p.cast::<[u8; 4]>().write([h, 1, SD_BUS_TYPE_UINT32, 0]);
    p.add(4).cast::<[u8; 4]>().write(x.to_ne_bytes());
    0
}

unsafe fn message_append_reply_cookie(m: *mut sd_bus_message, cookie: u64) -> c_int {
    // The wire has no room for more.
    match u32::try_from(cookie) {
        Ok(cookie) => message_append_field_uint32(m, BUS_MESSAGE_HEADER_REPLY_SERIAL, cookie),
        Err(_) => -EOPNOTSUPP,
    }
}

macro_rules! append_fields {
    ($t:expr, $($($field:ident).+ $h:ident $type_:ident = $value:expr;)*) => {$({
        let value: *const c_char = $value;
        if !value.is_null() {
            check!(message_append_field_string($t, $h, $type_, value, &raw mut (*$t)$(.$field)+));
        }
    })*};
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_message,
    type_: u8,
) -> c_int {
    assert_return!(!bus.is_null(), -ENOTCONN);
    let bus = bus_resolve(bus);
    assert_return!(!bus.is_null(), -ENOPKG);
    assert_return!((*bus).state != BusState::Unset, -ENOTCONN);
    assert_return!(!ret.is_null(), -EINVAL);
    // SD_BUS_MESSAGE_TYPE_INVALID is fine.
    assert_return!(type_ < SD_BUS_MESSAGE_TYPE_MAX, -EINVAL);

    let t = message_allocate(bus);
    (*(*t).header).type_ = type_;
    (*(*t).header).version = (*bus).message_version;
    (*t).allow_fds = (*bus).can_fds || !matches!((*bus).state, BusState::Hello | BusState::Running);
    if (*bus).allow_interactive_authorization {
        (*(*t).header).flags |= BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION;
    }
    *ret = t;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_signal_to(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_message,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
) -> c_int {
    assert_return!(!bus.is_null(), -ENOTCONN);
    let bus = bus_resolve(bus);
    assert_return!(!bus.is_null(), -ENOPKG);
    assert_return!((*bus).state != BusState::Unset, -ENOTCONN);
    assert_return!(
        destination.is_null() || service_name_is_valid(destination),
        -EINVAL
    );
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(interface_name_is_valid(interface), -EINVAL);
    assert_return!(member_name_is_valid(member), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);

    let mut t = Owned::NULL;
    if sd_bus_message_new(bus, t.out(), SD_BUS_MESSAGE_SIGNAL) < 0 {
        return -ENOMEM;
    }
    (*(*t.0).header).flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
    append_fields!(t.0,
        path BUS_MESSAGE_HEADER_PATH SD_BUS_TYPE_OBJECT_PATH = path;
        interface BUS_MESSAGE_HEADER_INTERFACE SD_BUS_TYPE_STRING = interface;
        member BUS_MESSAGE_HEADER_MEMBER SD_BUS_TYPE_STRING = member;
        destination BUS_MESSAGE_HEADER_DESTINATION SD_BUS_TYPE_STRING = destination;
    );
    *ret = t.take();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_signal(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_message,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
) -> c_int {
    sd_bus_message_new_signal_to(bus, ret, ptr::null(), path, interface, member)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_method_call(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_message,
    destination: *const c_char,
    path: *const c_char,
    interface: *const c_char,
    member: *const c_char,
) -> c_int {
    assert_return!(!bus.is_null(), -ENOTCONN);
    let bus = bus_resolve(bus);
    assert_return!(!bus.is_null(), -ENOPKG);
    assert_return!((*bus).state != BusState::Unset, -ENOTCONN);
    assert_return!(
        destination.is_null() || service_name_is_valid(destination),
        -EINVAL
    );
    assert_return!(object_path_is_valid(path), -EINVAL);
    assert_return!(
        interface.is_null() || interface_name_is_valid(interface),
        -EINVAL
    );
    assert_return!(member_name_is_valid(member), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);

    let mut t = Owned::NULL;
    if sd_bus_message_new(bus, t.out(), SD_BUS_MESSAGE_METHOD_CALL) < 0 {
        return -ENOMEM;
    }
    append_fields!(t.0,
        path BUS_MESSAGE_HEADER_PATH SD_BUS_TYPE_OBJECT_PATH = path;
        member BUS_MESSAGE_HEADER_MEMBER SD_BUS_TYPE_STRING = member;
        interface BUS_MESSAGE_HEADER_INTERFACE SD_BUS_TYPE_STRING = interface;
        destination BUS_MESSAGE_HEADER_DESTINATION SD_BUS_TYPE_STRING = destination;
    );
    *ret = t.take();
    0
}

unsafe fn message_new_reply(
    call: *mut sd_bus_message,
    type_: u8,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    assert_return!(!call.is_null(), -EINVAL);
    assert_return!((*call).sealed, -EPERM);
    assert_return!(
        (*(*call).header).type_ == SD_BUS_MESSAGE_METHOD_CALL,
        -EINVAL
    );
    assert_return!((*(*call).bus).state != BusState::Unset, -ENOTCONN);
    assert_return!(!ret.is_null(), -EINVAL);

    let cookie = bus_message_cookie(call);
    if cookie == 0 {
        return -EOPNOTSUPP;
    }

    let mut t = Owned::NULL;
    if sd_bus_message_new((*call).bus, t.out(), type_) < 0 {
        return -ENOMEM;
    }
    (*(*t.0).header).flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
    (*t.0).reply_cookie = cookie;
    check!(message_append_reply_cookie(t.0, cookie));
    append_fields!(t.0,
        destination BUS_MESSAGE_HEADER_DESTINATION SD_BUS_TYPE_STRING = (*call).sender;
    );
    (*t.0).dont_send = (*(*call).header).flags & BUS_MESSAGE_NO_REPLY_EXPECTED != 0;
    (*t.0).enforced_reply_signature = (*call).enforced_reply_signature;
    // What was sensitive in one direction may be so in the other.
    (*t.0).sensitive = (*call).sensitive;
    *ret = t.take();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_method_return(
    call: *mut sd_bus_message,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    message_new_reply(call, SD_BUS_MESSAGE_METHOD_RETURN, ret)
}

/// The fields and the text of an error.
unsafe fn message_append_error(t: *mut sd_bus_message, e: *const sd_bus_error) -> c_int {
    check!(message_append_field_string(
        t,
        BUS_MESSAGE_HEADER_ERROR_NAME,
        SD_BUS_TYPE_STRING,
        (*e).name,
        &raw mut (*t).error.name,
    ));
    if !(*e).message.is_null() {
        check!(append::message_append_basic(
            t,
            SD_BUS_TYPE_STRING,
            (*e).message.cast(),
            &raw mut (*t).error.message,
        ));
    }
    (*t).error._need_free = -1;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_method_error(
    call: *mut sd_bus_message,
    ret: *mut *mut sd_bus_message,
    e: *const sd_bus_error,
) -> c_int {
    assert_return!(sd_bus_error_is_set(e) != 0, -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    let mut t = Owned::NULL;
    check!(message_new_reply(
        call,
        SD_BUS_MESSAGE_METHOD_ERROR,
        t.out()
    ));
    check!(message_append_error(t.0, e));
    *ret = t.take();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_method_errorf(
    call: *mut sd_bus_message,
    ret: *mut *mut sd_bus_message,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> c_int {
    assert_return!(!name.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    let mut error = ErrorBuf::new();
    sd_bus_error_setfv(error.out(), name, format, args);
    sd_bus_message_new_method_error(call, ret, error.out())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_method_errno(
    call: *mut sd_bus_message,
    ret: *mut *mut sd_bus_message,
    error: c_int,
    e: *const sd_bus_error,
) -> c_int {
    if sd_bus_error_is_set(e) != 0 {
        return sd_bus_message_new_method_error(call, ret, e);
    }
    let mut berror = ErrorBuf::new();
    sd_bus_error_set_errno(berror.out(), error);
    sd_bus_message_new_method_error(call, ret, berror.out())
}

pub(super) unsafe fn message_new_method_errnofv(
    call: *mut sd_bus_message,
    ret: *mut *mut sd_bus_message,
    error: c_int,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    let mut berror = ErrorBuf::new();
    sd_bus_error_set_errnofv(berror.out(), error, format, ap);
    sd_bus_message_new_method_error(call, ret, berror.out())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_new_method_errnof(
    call: *mut sd_bus_message,
    ret: *mut *mut sd_bus_message,
    error: c_int,
    format: *const c_char,
    args: ...
) -> c_int {
    message_new_method_errnofv(call, ret, error, format, args)
}

unsafe fn set_sender(bus: *mut sd_bus, m: *mut sd_bus_message, sender: &'static CStr) {
    (*m).sender = sender.as_ptr();
    (*m).creds.unique_name = sender.as_ptr().cast_mut();
    (*m).creds.mask |=
        (SD_BUS_CREDS_UNIQUE_NAME | SD_BUS_CREDS_WELL_KNOWN_NAMES) & (*bus).creds_mask;
}

pub(super) unsafe fn bus_message_set_sender_local(bus: *mut sd_bus, m: *mut sd_bus_message) {
    set_sender(bus, m, c"org.freedesktop.DBus.Local");
    (*m).creds.well_known_names_local = true;
}

pub(super) unsafe fn bus_message_set_sender_driver(bus: *mut sd_bus, m: *mut sd_bus_message) {
    set_sender(bus, m, c"org.freedesktop.DBus");
    (*m).creds.well_known_names_driver = true;
}

pub(super) unsafe fn bus_message_new_synthetic_error(
    bus: *mut sd_bus,
    cookie: u64,
    e: *const sd_bus_error,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    let mut t = Owned::NULL;
    if sd_bus_message_new(bus, t.out(), SD_BUS_MESSAGE_METHOD_ERROR) < 0 {
        return -ENOMEM;
    }
    (*(*t.0).header).flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
    (*t.0).reply_cookie = cookie;
    check!(message_append_reply_cookie(t.0, cookie));
    append_fields!(t.0,
        destination BUS_MESSAGE_HEADER_DESTINATION SD_BUS_TYPE_STRING = (*bus).unique_name;
    );
    check!(message_append_error(t.0, e));
    bus_message_set_sender_driver(bus, t.0);
    *ret = t.take();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_ref(m: *mut sd_bus_message) -> *mut sd_bus_message {
    if !m.is_null() {
        assert!(
            (*m).n_ref > 0 || (*m).n_queued > 0,
            "a reference to a freed object"
        );
        (*m).n_ref += 1;
        sd_bus_ref((*m).bus);
    }
    m
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_unref(m: *mut sd_bus_message) -> *mut sd_bus_message {
    if m.is_null() {
        return ptr::null_mut();
    }
    assert!((*m).n_ref > 0, "a reference to a freed object");
    // Before our own count goes down: if the message is queued, the end of the bus would otherwise be the end of the message.
    sd_bus_unref((*m).bus);
    (*m).n_ref -= 1;
    if (*m).n_ref == 0 && (*m).n_queued == 0 {
        (*m).bus = ptr::null_mut();
        message_free(m);
    }
    ptr::null_mut()
}

/// A message of another bus gets a real reference. Two buses that queue messages of each other are never freed therefore, as in C.
pub(super) unsafe fn bus_message_ref_queued(
    m: *mut sd_bus_message,
    bus: *mut sd_bus,
) -> *mut sd_bus_message {
    if bus != (*m).bus {
        return sd_bus_message_ref(m);
    }
    assert!(
        (*m).n_ref > 0 || (*m).n_queued > 0,
        "a reference to a freed object"
    );
    (*m).n_queued += 1;
    m
}

pub(super) unsafe fn bus_message_unref_queued(m: *mut sd_bus_message, bus: *mut sd_bus) {
    if bus != (*m).bus {
        sd_bus_message_unref(m);
        return;
    }
    assert!((*m).n_queued > 0, "a reference to a freed object");
    (*m).n_queued -= 1;
    if (*m).n_ref == 0 && (*m).n_queued == 0 {
        (*m).bus = ptr::null_mut();
        message_free(m);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_type(m: *mut sd_bus_message, ret: *mut u8) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    *ret = (*(*m).header).type_;
    0
}

/// Numbers that are not there if they are 0.
macro_rules! getters_u64 {
    ($($name:ident $get:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(m: *mut sd_bus_message, ret: *mut u64) -> c_int {
            assert_return!(!m.is_null(), -EINVAL);
            assert_return!(!ret.is_null(), -EINVAL);
            let get: unsafe fn(*mut sd_bus_message) -> u64 = $get;
            let value = get(m);
            if value == 0 {
                return -ENODATA;
            }
            *ret = value;
            0
        }
    )*};
}

getters_u64! {
    sd_bus_message_get_cookie |m| bus_message_cookie(m);
    sd_bus_message_get_reply_cookie |m| (*m).reply_cookie;
    sd_bus_message_get_monotonic_usec |m| (*m).monotonic;
    sd_bus_message_get_realtime_usec |m| (*m).realtime;
    sd_bus_message_get_seqnum |m| (*m).seqnum;
}

macro_rules! getters_str {
    ($($name:ident $field:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(m: *mut sd_bus_message) -> *const c_char {
            assert_return!(!m.is_null(), ptr::null());
            (*m).$field
        }
    )*};
}

getters_str! {
    sd_bus_message_get_path path;
    sd_bus_message_get_interface interface;
    sd_bus_message_get_member member;
    sd_bus_message_get_destination destination;
    sd_bus_message_get_sender sender;
}

unsafe fn is_call_with(m: *mut sd_bus_message, flag: u8) -> bool {
    (*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_CALL && (*(*m).header).flags & flag != 0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_expect_reply(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    ((*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_CALL
        && (*(*m).header).flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0)
        .into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_auto_start(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    ((*(*m).header).flags & BUS_MESSAGE_NO_AUTO_START == 0).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_allow_interactive_authorization(
    m: *mut sd_bus_message,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    is_call_with(m, BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_error(m: *mut sd_bus_message) -> *const sd_bus_error {
    assert_return!(!m.is_null(), ptr::null());
    if (*m).error.name.is_null() {
        ptr::null()
    } else {
        &raw const (*m).error
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_errno(m: *mut sd_bus_message) -> c_int {
    // Not negative, as in C.
    assert_return!(!m.is_null(), EINVAL);
    if (*(*m).header).type_ != SD_BUS_MESSAGE_METHOD_ERROR {
        return 0;
    }
    sd_bus_error_get_errno(&raw const (*m).error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_creds(m: *mut sd_bus_message) -> *mut sd_bus_creds {
    assert_return!(!m.is_null(), ptr::null_mut());
    if (*m).creds.mask == 0 {
        ptr::null_mut()
    } else {
        &raw mut (*m).creds
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_bus(m: *mut sd_bus_message) -> *mut sd_bus {
    assert_return!(!m.is_null(), ptr::null_mut());
    (*m).bus
}

/// Whether the message has the type, and what is not NULL.
unsafe fn is_message(
    m: *mut sd_bus_message,
    type_: u8,
    interface: *const c_char,
    member: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    ((*(*m).header).type_ == type_
        && (interface.is_null() || streq_ptr((*m).interface, interface))
        && (member.is_null() || streq_ptr((*m).member, member)))
    .into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_is_signal(
    m: *mut sd_bus_message,
    interface: *const c_char,
    member: *const c_char,
) -> c_int {
    is_message(m, SD_BUS_MESSAGE_SIGNAL, interface, member)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_is_method_call(
    m: *mut sd_bus_message,
    interface: *const c_char,
    member: *const c_char,
) -> c_int {
    is_message(m, SD_BUS_MESSAGE_METHOD_CALL, interface, member)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_is_method_error(
    m: *mut sd_bus_message,
    name: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    ((*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_ERROR
        && (name.is_null() || streq_ptr((*m).error.name, name)))
    .into()
}

unsafe fn set_flag(m: *mut sd_bus_message, flag: u8, b: bool) {
    let flags = &raw mut (*(*m).header).flags;
    if b {
        *flags |= flag;
    } else {
        *flags &= !flag;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_set_expect_reply(
    m: *mut sd_bus_message,
    b: c_int,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!((*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_CALL, -EPERM);
    set_flag(m, BUS_MESSAGE_NO_REPLY_EXPECTED, b == 0);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_set_auto_start(m: *mut sd_bus_message, b: c_int) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    set_flag(m, BUS_MESSAGE_NO_AUTO_START, b == 0);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_set_allow_interactive_authorization(
    m: *mut sd_bus_message,
    b: c_int,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    set_flag(m, BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION, b != 0);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_set_destination(
    m: *mut sd_bus_message,
    destination: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!destination.is_null(), -EINVAL);
    assert_return!(service_name_is_valid(destination), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!((*m).destination.is_null(), -EEXIST);
    message_append_field_string(
        m,
        BUS_MESSAGE_HEADER_DESTINATION,
        SD_BUS_TYPE_STRING,
        destination,
        &raw mut (*m).destination,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_set_sender(
    m: *mut sd_bus_message,
    sender: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!sender.is_null(), -EINVAL);
    assert_return!(service_name_is_valid(sender), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!((*m).sender.is_null(), -EEXIST);
    message_append_field_string(
        m,
        BUS_MESSAGE_HEADER_SENDER,
        SD_BUS_TYPE_STRING,
        sender,
        &raw mut (*m).sender,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_priority(
    m: *mut sd_bus_message,
    ret: *mut i64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    log_debug!("sd_bus_message_get_priority() is deprecated and always returns 0.");
    *ret = 0;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_set_priority(m: *mut sd_bus_message, _: i64) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    log_debug!("sd_bus_message_set_priority() is deprecated and does nothing.");
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_sensitive(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    (*m).sensitive = true;
    0
}

/// `MESSAGE_FOREACH_PART()`
pub(super) unsafe fn parts(
    m: *mut sd_bus_message,
) -> impl Iterator<Item = *mut BusMessageBodyPart> {
    let mut part = &raw mut (*m).body;
    (0..(*m).n_body_parts).map(move |i| {
        if i > 0 {
            // SAFETY: there are that many.
            part = unsafe { (*part).next };
        }
        part
    })
}

/// The same message, made anew for this bus: with its version, in native byte order, and without fields that nobody knows.
pub(super) unsafe fn bus_message_remarshal(bus: *mut sd_bus, m: *mut *mut sd_bus_message) -> c_int {
    let old = *m;
    let type_ = (*(*old).header).type_;
    let mut n = Owned::NULL;
    match type_ {
        SD_BUS_MESSAGE_SIGNAL => {
            check!(sd_bus_message_new_signal(
                bus,
                n.out(),
                (*old).path,
                (*old).interface,
                (*old).member
            ));
        }
        SD_BUS_MESSAGE_METHOD_CALL => {
            check!(sd_bus_message_new_method_call(
                bus,
                n.out(),
                (*old).destination,
                (*old).path,
                (*old).interface,
                (*old).member
            ));
        }
        SD_BUS_MESSAGE_METHOD_RETURN | SD_BUS_MESSAGE_METHOD_ERROR => {
            if sd_bus_message_new(bus, n.out(), type_) < 0 {
                return -ENOMEM;
            }
            (*n.0).reply_cookie = (*old).reply_cookie;
            check!(message_append_reply_cookie(n.0, (*n.0).reply_cookie));
            if type_ == SD_BUS_MESSAGE_METHOD_ERROR && !(*old).error.name.is_null() {
                // C makes this the text of the error, where nothing adjusts the pointer if there is another field.
                append_fields!(n.0,
                    error.name BUS_MESSAGE_HEADER_ERROR_NAME SD_BUS_TYPE_STRING = (*old).error.name;
                );
                (*n.0).error._need_free = -1;
            }
        }
        _ => return -EINVAL,
    }

    if (*n.0).destination.is_null() {
        append_fields!(n.0,
            destination BUS_MESSAGE_HEADER_DESTINATION SD_BUS_TYPE_STRING = (*old).destination;
        );
    }
    if (*n.0).sender.is_null() {
        append_fields!(n.0,
            sender BUS_MESSAGE_HEADER_SENDER SD_BUS_TYPE_STRING = (*old).sender;
        );
    }
    (*(*n.0).header).flags |=
        (*(*old).header).flags & (BUS_MESSAGE_NO_REPLY_EXPECTED | BUS_MESSAGE_NO_AUTO_START);

    check!(sd_bus_message_copy(n.0, old, 1));

    let mut timeout = (*old).timeout;
    if timeout == 0 && (*(*old).header).flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0 {
        check!(sd_bus_get_method_call_timeout(bus, &raw mut timeout));
    }
    check!(sd_bus_message_seal(n.0, bus_message_cookie(old), timeout));

    sd_bus_message_unref(old);
    *m = n.take();
    0
}
