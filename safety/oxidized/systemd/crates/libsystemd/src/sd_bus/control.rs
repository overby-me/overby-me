//! `bus-control.c`: talking to the bus itself.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::offset_of;
use std::ptr;

use sd_basic::fd_util::borrow_fd;
use sd_basic::log_debug;
use sd_basic::pidref::{PidRef, pidref_set_pidfd};
use sd_basic::process_util::pid_is_valid;
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::user_util::uid_is_valid;

use super::bus::*;
use super::convenience::{sd_bus_call_method, sd_bus_call_method_async};
use super::creds::*;
use super::error::*;
use super::internal::*;
use super::message::*;
use super::process::*;
use super::signature::*;
use super::types::*;
use super::util::*;
use crate::ffi::neg;
use crate::sd_id128::{sd_id128_from_string, sd_id128_get_machine, sd_id128_t};

const LOCAL: &CStr = c"org.freedesktop.DBus.Local";
const SD_BUS_ERROR_SELINUX_SECURITY_CONTEXT_UNKNOWN: &CStr =
    c"org.freedesktop.DBus.Error.SELinuxSecurityContextUnknown";

const BUS_NAME_ALLOW_REPLACEMENT: u32 = 1 << 0;
const BUS_NAME_REPLACE_EXISTING: u32 = 1 << 1;
const BUS_NAME_DO_NOT_QUEUE: u32 = 1 << 2;

const BUS_NAME_PRIMARY_OWNER: u32 = 1;
const BUS_NAME_IN_QUEUE: u32 = 2;
const BUS_NAME_EXISTS: u32 = 3;
const BUS_NAME_ALREADY_OWNER: u32 = 4;

const BUS_NAME_RELEASED: u32 = 1;
const BUS_NAME_NON_EXISTENT: u32 = 2;
const BUS_NAME_NOT_OWNER: u32 = 3;

/// Calls a method of the bus with one or more arguments, and is what `sd_bus_call_method()` returns.
macro_rules! call_driver {
    ($bus:expr, $member:expr, $error:expr, $reply:expr, $types:expr $(, $arg:expr)*) => {
        sd_bus_call_method(
            $bus,
            DRIVER.as_ptr(),
            DRIVER_PATH.as_ptr(),
            DRIVER.as_ptr(),
            $member.as_ptr(),
            $error,
            $reply.out(),
            $types
            $(, $arg)*
        )
    };
}

macro_rules! call_driver_async {
    ($bus:expr, $slot:expr, $member:expr, $callback:expr, $userdata:expr, $types:expr $(, $arg:expr)*) => {
        sd_bus_call_method_async(
            $bus,
            $slot,
            DRIVER.as_ptr(),
            DRIVER_PATH.as_ptr(),
            DRIVER.as_ptr(),
            $member.as_ptr(),
            $callback,
            $userdata,
            $types.as_ptr()
            $(, $arg)*
        )
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_unique_name(
    bus: *mut sd_bus,
    unique: *mut *const c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!unique.is_null(), -EINVAL);
    same_origin!(bus);
    if !(*bus).bus_client {
        return -EINVAL;
    }
    check!(bus_ensure_running(bus));
    *unique = (*bus).unique_name;
    0
}

/// Whether the name is one that a program can own.
unsafe fn validate_name(bus: *mut sd_bus, name: *const c_char) -> c_int {
    assert_return!(service_name_is_valid(name), -EINVAL);
    assert_return!(*name as u8 != b':', -EINVAL);
    if !(*bus).bus_client || is(name, DRIVER) || is(name, LOCAL) {
        return -EINVAL;
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    0
}

unsafe fn request_name_flags(flags: u64) -> Result<u32, c_int> {
    let all = SD_BUS_NAME_ALLOW_REPLACEMENT | SD_BUS_NAME_REPLACE_EXISTING | SD_BUS_NAME_QUEUE;
    assert_return!(flags & !all == 0, Err(-EINVAL));
    let mut param = 0;
    if flags & SD_BUS_NAME_ALLOW_REPLACEMENT != 0 {
        param |= BUS_NAME_ALLOW_REPLACEMENT;
    }
    if flags & SD_BUS_NAME_REPLACE_EXISTING != 0 {
        param |= BUS_NAME_REPLACE_EXISTING;
    }
    if flags & SD_BUS_NAME_QUEUE == 0 {
        param |= BUS_NAME_DO_NOT_QUEUE;
    }
    Ok(param)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_request_name(
    bus: *mut sd_bus,
    name: *const c_char,
    flags: u64,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!name.is_null(), -EINVAL);
    same_origin!(bus);
    let param = match request_name_flags(flags) {
        Ok(param) => param,
        Err(r) => return r,
    };
    check!(validate_name(bus, name));
    let mut reply = Owned::NULL;
    check!(call_driver!(
        bus,
        c"RequestName",
        ptr::null_mut(),
        reply,
        c"su".as_ptr(),
        name,
        param
    ));
    let mut ret = 0u32;
    check!(sd_bus_message_read(reply.0, c"u".as_ptr(), &raw mut ret));
    match ret {
        BUS_NAME_ALREADY_OWNER => -EALREADY,
        BUS_NAME_EXISTS => -EEXIST,
        BUS_NAME_IN_QUEUE => 0,
        BUS_NAME_PRIMARY_OWNER => 1,
        _ => -EIO,
    }
}

/// What the bus replied. Without an answer that makes sense the connection fails, since the program did not say what else to do.
unsafe fn read_answer(m: *mut sd_bus_message, what: &str) -> Result<Option<u32>, c_int> {
    if sd_bus_message_is_method_error(m, ptr::null()) != 0 {
        let r = sd_bus_message_get_errno(m);
        log_debug!(
            "Unable to {what} name, failing connection: {}",
            bus_error_message(&raw const (*m).error, r)
        );
        bus_enter_closing(sd_bus_message_get_bus(m), -r);
        return Ok(None);
    }
    let mut ret = 0u32;
    let r = sd_bus_message_read(m, c"u".as_ptr(), &raw mut ret);
    if r < 0 { Err(r) } else { Ok(Some(ret)) }
}

unsafe extern "C" fn default_request_name_handler(
    m: *mut sd_bus_message,
    _: *mut c_void,
    _: *mut sd_bus_error,
) -> c_int {
    let r = match read_answer(m, "request") {
        Ok(None | Some(BUS_NAME_ALREADY_OWNER | BUS_NAME_IN_QUEUE | BUS_NAME_PRIMARY_OWNER)) => {
            return 1;
        }
        Ok(Some(BUS_NAME_EXISTS)) => -EEXIST,
        Ok(Some(_)) => -EPROTO,
        Err(r) => return r,
    };
    log_debug!("Requested service name was not acquired, failing connection.");
    bus_enter_closing(sd_bus_message_get_bus(m), r);
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_request_name_async(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    name: *const c_char,
    flags: u64,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!name.is_null(), -EINVAL);
    same_origin!(bus);
    let param = match request_name_flags(flags) {
        Ok(param) => param,
        Err(r) => return r,
    };
    check!(validate_name(bus, name));
    call_driver_async!(
        bus,
        ret_slot,
        c"RequestName",
        callback.or(Some(default_request_name_handler)),
        userdata,
        c"su",
        name,
        param
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_release_name(bus: *mut sd_bus, name: *const c_char) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!name.is_null(), -EINVAL);
    same_origin!(bus);
    check!(validate_name(bus, name));
    let mut reply = Owned::NULL;
    check!(call_driver!(
        bus,
        c"ReleaseName",
        ptr::null_mut(),
        reply,
        c"s".as_ptr(),
        name
    ));
    let mut ret = 0u32;
    check!(sd_bus_message_read(reply.0, c"u".as_ptr(), &raw mut ret));
    match ret {
        BUS_NAME_NON_EXISTENT => -ESRCH,
        BUS_NAME_NOT_OWNER => -EADDRINUSE,
        BUS_NAME_RELEASED => 0,
        _ => -EIO,
    }
}

unsafe extern "C" fn default_release_name_handler(
    m: *mut sd_bus_message,
    _: *mut c_void,
    _: *mut sd_bus_error,
) -> c_int {
    match read_answer(m, "release") {
        Ok(None | Some(BUS_NAME_NON_EXISTENT | BUS_NAME_NOT_OWNER | BUS_NAME_RELEASED)) => 1,
        Ok(Some(_)) => {
            log_debug!("Unexpected response from ReleaseName(), failing connection.");
            bus_enter_closing(sd_bus_message_get_bus(m), -EPROTO);
            1
        }
        Err(r) => r,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_release_name_async(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    name: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!name.is_null(), -EINVAL);
    same_origin!(bus);
    check!(validate_name(bus, name));
    call_driver_async!(
        bus,
        ret_slot,
        c"ReleaseName",
        callback.or(Some(default_release_name_handler)),
        userdata,
        c"s",
        name
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_list_names(
    bus: *mut sd_bus,
    ret_acquired: *mut *mut *mut c_char,
    ret_activatable: *mut *mut *mut c_char,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(
        !ret_acquired.is_null() || !ret_activatable.is_null(),
        -EINVAL
    );
    same_origin!(bus);
    if !(*bus).bus_client {
        return -EINVAL;
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    // Nothing is written unless both are there.
    let mut lists = [Owned::NULL, Owned::NULL];
    let rets = [ret_acquired, ret_activatable];
    let members = [c"ListNames", c"ListActivatableNames"];
    for ((list, ret), member) in lists.iter_mut().zip(rets).zip(members) {
        if !ret.is_null() {
            let mut reply = Owned::NULL;
            check!(call_driver!(
                bus,
                member,
                ptr::null_mut(),
                reply,
                ptr::null()
            ));
            check!(sd_bus_message_read_strv(reply.0, list.out()));
        }
    }
    for (list, ret) in lists.iter_mut().zip(rets) {
        if !ret.is_null() {
            *ret = list.take();
        }
    }
    0
}

/// What cannot be known from the bus, so the process has to be known.
const NEED_AUGMENT: u64 = SD_BUS_CREDS_UID
    | SD_BUS_CREDS_SUID
    | SD_BUS_CREDS_FSUID
    | SD_BUS_CREDS_GID
    | SD_BUS_CREDS_EGID
    | SD_BUS_CREDS_SGID
    | SD_BUS_CREDS_FSGID
    | SD_BUS_CREDS_SUPPLEMENTARY_GIDS
    | SD_BUS_CREDS_COMM
    | SD_BUS_CREDS_EXE
    | SD_BUS_CREDS_CMDLINE
    | SD_BUS_CREDS_CGROUP
    | SD_BUS_CREDS_UNIT
    | SD_BUS_CREDS_USER_UNIT
    | SD_BUS_CREDS_SLICE
    | SD_BUS_CREDS_SESSION
    | SD_BUS_CREDS_OWNER_UID
    | SD_BUS_CREDS_EFFECTIVE_CAPS
    | SD_BUS_CREDS_PERMITTED_CAPS
    | SD_BUS_CREDS_INHERITABLE_CAPS
    | SD_BUS_CREDS_BOUNDING_CAPS
    | SD_BUS_CREDS_SELINUX_CONTEXT
    | SD_BUS_CREDS_AUDIT_SESSION_ID
    | SD_BUS_CREDS_AUDIT_LOGIN_UID
    | SD_BUS_CREDS_PIDFD;

/// What to ask the bus for.
struct Need {
    mask: u64,
    pid: bool,
    pidfd: bool,
}

impl Need {
    const fn new(mask: u64) -> Self {
        let augment = mask & SD_BUS_CREDS_AUGMENT != 0 && mask & NEED_AUGMENT != 0;
        Self {
            mask,
            pid: augment || mask & SD_BUS_CREDS_PID != 0,
            pidfd: augment || mask & SD_BUS_CREDS_PIDFD != 0,
        }
    }

    const fn has(&self, creds: u64) -> bool {
        self.mask & creds != 0
    }

    fn count(&self) -> usize {
        [
            self.pid,
            self.pidfd,
            self.has(SD_BUS_CREDS_EUID),
            self.has(SD_BUS_CREDS_SUPPLEMENTARY_GIDS),
            self.has(SD_BUS_CREDS_SELINUX_CONTEXT),
        ]
        .into_iter()
        .filter(|need| *need)
        .count()
    }
}

fn pidref_from_pid(pid: u32) -> PidRef {
    PidRef {
        pid: pid.cast_signed(),
        ..PidRef::NULL
    }
}

unsafe fn set_pid(c: *mut sd_bus_creds, need: &Need, pidref: &mut Option<PidRef>, pid: u32) {
    if pidref.is_none() {
        *pidref = Some(pidref_from_pid(pid));
    }
    if need.has(SD_BUS_CREDS_PID) {
        (*c).pid = pid.cast_signed();
        (*c).mask |= SD_BUS_CREDS_PID;
    }
}

/// An array of bytes as a string.
unsafe fn read_label(m: *mut sd_bus_message, c: *mut sd_bus_creds) -> c_int {
    let (mut p, mut size) = (ptr::null(), 0);
    check!(sd_bus_message_read_array(
        m,
        SD_BUS_TYPE_BYTE as c_char,
        &raw mut p,
        &raw mut size
    ));
    let bytes = if size > 0 {
        std::slice::from_raw_parts(p.cast::<u8>(), size)
    } else {
        &[]
    };
    let l = bytes.iter().position(|b| *b == 0).unwrap_or(size);
    replace(&raw mut (*c).label, to_c(&bytes[..l]));
    if (*c).label.is_null() {
        return -ENOMEM;
    }
    (*c).mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
    0
}

/// One entry of the reply to `GetConnectionCredentials()`.
unsafe fn read_credential(
    reply: *mut sd_bus_message,
    name: *const c_char,
    c: *mut sd_bus_creds,
    need: &Need,
    pidref: &mut Option<PidRef>,
) -> c_int {
    let mut u = 0u32;
    match cs(name) {
        b"UnixUserID" if need.has(SD_BUS_CREDS_EUID) => {
            check!(sd_bus_message_read(
                reply,
                c"v".as_ptr(),
                c"u".as_ptr(),
                &raw mut u
            ));
            (*c).euid = u;
            (*c).mask |= SD_BUS_CREDS_EUID;
        }
        b"ProcessID" if need.pid => {
            check!(sd_bus_message_read(
                reply,
                c"v".as_ptr(),
                c"u".as_ptr(),
                &raw mut u
            ));
            set_pid(c, need, pidref, u);
        }
        b"LinuxSecurityLabel" if need.has(SD_BUS_CREDS_SELINUX_CONTEXT) => {
            check!(enter(reply, SD_BUS_TYPE_VARIANT, c"ay"));
            check!(read_label(reply, c));
            check!(sd_bus_message_exit_container(reply));
        }
        b"ProcessFD" if need.pidfd => {
            let mut fd: c_int = -1;
            check!(sd_bus_message_read(
                reply,
                c"v".as_ptr(),
                c"h".as_ptr(),
                &raw mut fd
            ));
            match pidref_set_pidfd(borrow_fd(fd)) {
                Ok(p) => *pidref = Some(p),
                Err(e) => return neg(e),
            }
            if need.has(SD_BUS_CREDS_PIDFD) {
                let fd = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
                if fd < 0 {
                    return -errno();
                }
                (*c).pidfd = fd;
                (*c).mask |= SD_BUS_CREDS_PIDFD;
            }
        }
        b"UnixGroupIDs" if need.has(SD_BUS_CREDS_SUPPLEMENTARY_GIDS) => {
            // The primary group is one of these, and nobody says which one. As a supplementary one it has no other effect.
            check!(enter(reply, SD_BUS_TYPE_VARIANT, c"au"));
            check!(enter(reply, SD_BUS_TYPE_ARRAY, c"u"));
            while check!(sd_bus_message_read(reply, c"u".as_ptr(), &raw mut u)) > 0 {
                (*c).supplementary_gids.push(u);
            }
            check!(sd_bus_message_exit_container(reply));
            check!(sd_bus_message_exit_container(reply));
            (*c).mask |= SD_BUS_CREDS_SUPPLEMENTARY_GIDS;
        }
        _ => {
            check!(sd_bus_message_skip(reply, c"v".as_ptr()));
        }
    }
    0
}

unsafe fn enter(m: *mut sd_bus_message, type_: u8, contents: &CStr) -> c_int {
    sd_bus_message_enter_container(m, type_ as c_char, contents.as_ptr())
}

/// Everything with one call. 0 if the bus does not have it.
unsafe fn get_connection_credentials(
    bus: *mut sd_bus,
    name: *const c_char,
    c: *mut sd_bus_creds,
    need: &Need,
    pidref: &mut Option<PidRef>,
) -> c_int {
    let mut error = ErrorBuf::new();
    let mut reply = Owned::NULL;
    let r = call_driver!(
        bus,
        c"GetConnectionCredentials",
        error.out(),
        reply,
        c"s".as_ptr(),
        name
    );
    if r < 0 {
        let unknown = sd_bus_error_has_name(error.out(), SD_BUS_ERROR_UNKNOWN_METHOD.as_ptr());
        return if unknown != 0 { 0 } else { r };
    }
    check!(enter(reply.0, SD_BUS_TYPE_ARRAY, c"{sv}"));
    while check!(enter(reply.0, SD_BUS_TYPE_DICT_ENTRY, c"sv")) > 0 {
        let mut name: *const c_char = ptr::null();
        check!(sd_bus_message_read(reply.0, c"s".as_ptr(), &raw mut name));
        check!(read_credential(reply.0, name, c, need, pidref));
        check!(sd_bus_message_exit_container(reply.0));
    }
    check!(sd_bus_message_exit_container(reply.0));
    if need.pid && pidref.is_none() {
        return -EPROTO;
    }
    1
}

/// One call for each. There is none for pidfds and groups.
unsafe fn get_connection_credentials_one_by_one(
    bus: *mut sd_bus,
    name: *const c_char,
    c: *mut sd_bus_creds,
    need: &Need,
    pidref: &mut Option<PidRef>,
) -> c_int {
    let get_u32 = |member: &CStr| {
        let mut reply = Owned::NULL;
        let mut u = 0u32;
        let mut r = call_driver!(bus, member, ptr::null_mut(), reply, c"s".as_ptr(), name);
        if r >= 0 {
            r = sd_bus_message_read(reply.0, c"u".as_ptr(), &raw mut u);
        }
        if r < 0 { Err(r) } else { Ok(u) }
    };
    if need.pid {
        match get_u32(c"GetConnectionUnixProcessID") {
            Ok(pid) => set_pid(c, need, pidref, pid),
            Err(r) => return r,
        }
    }
    if need.has(SD_BUS_CREDS_EUID) {
        match get_u32(c"GetConnectionUnixUser") {
            Ok(uid) => (*c).euid = uid,
            Err(r) => return r,
        }
        (*c).mask |= SD_BUS_CREDS_EUID;
    }
    if need.has(SD_BUS_CREDS_SELINUX_CONTEXT) {
        let mut error = ErrorBuf::new();
        let mut reply = Owned::NULL;
        let r = call_driver!(
            bus,
            c"GetConnectionSELinuxSecurityContext",
            error.out(),
            reply,
            c"s".as_ptr(),
            name
        );
        if r >= 0 {
            check!(read_label(reply.0, c));
        } else if sd_bus_error_has_name(
            error.out(),
            SD_BUS_ERROR_SELINUX_SECURITY_CONTEXT_UNKNOWN.as_ptr(),
        ) == 0
        {
            return r;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_name_creds(
    bus: *mut sd_bus,
    name: *const c_char,
    mask: u64,
    ret: *mut *mut sd_bus_creds,
) -> c_int {
    let bus = resolve!(bus);
    let mut mask = mask;
    assert_return!(!name.is_null(), -EINVAL);
    assert_return!(
        mask & !SD_BUS_CREDS_AUGMENT <= SD_BUS_CREDS_ALL,
        -EOPNOTSUPP
    );
    assert_return!(mask == 0 || !ret.is_null(), -EINVAL);
    same_origin!(bus);
    assert_return!(service_name_is_valid(name), -EINVAL);
    if !(*bus).bus_client {
        return -EINVAL;
    }
    // On another machine our /proc says nothing about it.
    if !(*bus).is_local {
        mask &= !SD_BUS_CREDS_AUGMENT;
    }
    if is(name, LOCAL) {
        return -EINVAL;
    }
    if is(name, DRIVER) {
        return sd_bus_get_owner_creds(bus, mask, ret);
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }

    let mut unique = if *name as u8 == b':' {
        name
    } else {
        ptr::null()
    };
    let mut reply_unique = Owned::NULL;
    // Without a mask the question is whether there is such a name.
    if mask == 0 || mask & SD_BUS_CREDS_UNIQUE_NAME != 0 && unique.is_null() {
        check!(call_driver!(
            bus,
            c"GetNameOwner",
            ptr::null_mut(),
            reply_unique,
            c"s".as_ptr(),
            name
        ));
        check!(sd_bus_message_read(
            reply_unique.0,
            c"s".as_ptr(),
            &raw mut unique
        ));
    }

    let mut c = Owned::NULL;
    if mask != 0 {
        c.0 = bus_creds_new();
        if mask & SD_BUS_CREDS_UNIQUE_NAME != 0 && !unique.is_null() {
            (*c.0).unique_name = strdup(unique);
            if (*c.0).unique_name.is_null() {
                return -ENOMEM;
            }
            (*c.0).mask |= SD_BUS_CREDS_UNIQUE_NAME;
        }
        let name = if unique.is_null() { name } else { unique };
        let need = Need::new(mask);
        let mut pidref = None;
        if need.count() <= 1
            || check!(get_connection_credentials(
                bus,
                name,
                c.0,
                &need,
                &mut pidref
            )) == 0
        {
            check!(get_connection_credentials_one_by_one(
                bus,
                name,
                c.0,
                &need,
                &mut pidref
            ));
        }
        if let Some(pidref) = pidref.filter(|p| p.pid > 0) {
            // If the process is gone there is no more to know about it.
            let r = bus_creds_add_more(c.0, mask, Some(&pidref), 0);
            if r < 0 && r != -ESRCH {
                return r;
            }
        }
    }
    crate::ffi::put(ret, c.take());
    0
}

/// The name of the process and the description, from the name that this library gives its sockets.
fn parse_sockaddr_string(t: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let bus = b"/bus/";
    let Some(i) = t.windows(bus.len()).position(|w| w == bus) else {
        return (None, None);
    };
    let e = &t[i + bus.len()..];
    let Some(slash) = e.iter().position(|c| *c == b'/') else {
        return (None, None);
    };
    let not_empty = |s: &'_ [u8]| !s.is_empty();
    (
        Some(&e[..slash]).filter(|s| not_empty(s)),
        Some(&e[slash + 1..]).filter(|s| not_empty(s)),
    )
}

/// The name of the socket of the peer, if it is none in the file system.
unsafe fn abstract_peer_name<'a>(bus: *mut sd_bus) -> Option<&'a [u8]> {
    let l = (*bus).sockaddr_size_peer as usize;
    let un = (&raw const (*bus).sockaddr_peer).cast::<libc::sockaddr_un>();
    let begin = offset_of!(libc::sockaddr_un, sun_path) + 1;
    if l < begin || (*bus).sockaddr_peer.family() != libc::AF_UNIX || (*un).sun_path[0] != 0 {
        return None;
    }
    Some(std::slice::from_raw_parts(
        un.cast::<u8>().add(begin),
        l - begin,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_owner_creds(
    bus: *mut sd_bus,
    mask: u64,
    ret: *mut *mut sd_bus_creds,
) -> c_int {
    let bus = resolve!(bus);
    let mut mask = mask;
    assert_return!(
        mask & !SD_BUS_CREDS_AUGMENT <= SD_BUS_CREDS_ALL,
        -EOPNOTSUPP
    );
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if !(*bus).is_local {
        mask &= !SD_BUS_CREDS_AUGMENT;
    }
    let do_label = !(*bus).label.is_null() && mask & SD_BUS_CREDS_SELINUX_CONTEXT != 0;
    let groups = (*bus).groups.clone();
    let groups = groups.filter(|_| mask & SD_BUS_CREDS_SUPPLEMENTARY_GIDS != 0);
    let peer_name = abstract_peer_name(bus);
    let do_pidfd = (*bus).pidfd >= 0 && mask & SD_BUS_CREDS_PIDFD != 0;
    if !(*bus).ucred_valid && !do_label && groups.is_none() && peer_name.is_none() && !do_pidfd {
        return -ENODATA;
    }

    let mut owned = Owned(bus_creds_new());
    let c = owned.0;
    let mut pidref = None;
    if (*bus).ucred_valid {
        let ucred = (*bus).ucred;
        if pid_is_valid(ucred.pid) {
            (*c).pid = ucred.pid;
            (*c).mask |= SD_BUS_CREDS_PID & mask;
            pidref = Some(pidref_from_pid(ucred.pid.cast_unsigned()));
        }
        if uid_is_valid(ucred.uid) {
            (*c).euid = ucred.uid;
            (*c).mask |= SD_BUS_CREDS_EUID & mask;
        }
        if uid_is_valid(ucred.gid) {
            (*c).egid = ucred.gid;
            (*c).mask |= SD_BUS_CREDS_EGID & mask;
        }
    }
    if do_label {
        (*c).label = strdup((*bus).label);
        if (*c).label.is_null() {
            return -ENOMEM;
        }
        (*c).mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
    }
    if let Some(groups) = groups {
        (*c).supplementary_gids = groups;
        (*c).mask |= SD_BUS_CREDS_SUPPLEMENTARY_GIDS;
    }
    let peer_name =
        peer_name.and_then(|name| make_cstring(name, MakeCStringMode::AllowTrailingNul).ok());
    if let Some(name) = peer_name {
        let (comm, description) = parse_sockaddr_string(name);
        if let Some(comm) = comm {
            (*c).comm = to_c(comm);
            (*c).mask |= SD_BUS_CREDS_COMM & mask;
        }
        if let Some(description) = description {
            (*c).description = to_c(description);
            (*c).mask |= SD_BUS_CREDS_DESCRIPTION & mask;
        }
    }
    if do_pidfd {
        (*c).pidfd = libc::fcntl((*bus).pidfd, libc::F_DUPFD_CLOEXEC, 3);
        if (*c).pidfd < 0 {
            return -errno();
        }
        match pidref_set_pidfd(borrow_fd((*bus).pidfd)) {
            Ok(p) => pidref = Some(p),
            Err(e) => return neg(e),
        }
        (*c).mask |= SD_BUS_CREDS_PIDFD;
    }
    let r = bus_creds_add_more(c, mask, pidref.as_ref(), 0);
    if r < 0 && r != -ESRCH {
        return r;
    }
    *ret = owned.take();
    0
}

/// A monitor also wants messages that are not for it.
unsafe fn append_eavesdrop(bus: *mut sd_bus, match_: *const c_char) -> Owned<c_char> {
    let match_ = cs(strempty(match_));
    Owned(if !(*bus).is_monitor {
        to_c(match_)
    } else if match_.is_empty() {
        to_c("eavesdrop='true'")
    } else {
        to_c([match_, b",eavesdrop='true'"].concat())
    })
}

unsafe fn new_add_match(
    bus: *mut sd_bus,
    match_: *const c_char,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    if !(*bus).bus_client {
        return -EINVAL;
    }
    check!(sd_bus_message_new_method_call(
        bus,
        ret,
        DRIVER.as_ptr(),
        DRIVER_PATH.as_ptr(),
        DRIVER.as_ptr(),
        c"AddMatch".as_ptr()
    ));
    let e = append_eavesdrop(bus, match_);
    sd_bus_message_append(*ret, c"s".as_ptr(), e.0)
}

/// `ret_counter` is when the reply came: whatever came before that is not for the match.
pub(super) unsafe fn bus_add_match_internal(
    bus: *mut sd_bus,
    match_: *const c_char,
    timeout_usec: u64,
    ret_counter: *mut u64,
) -> c_int {
    let mut m = Owned::NULL;
    let mut reply = Owned::NULL;
    check!(new_add_match(bus, match_, m.out()));
    let r = check!(sd_bus_call(
        bus,
        m.0,
        timeout_usec,
        ptr::null_mut(),
        reply.out()
    ));
    *ret_counter = (*reply.0).read_counter;
    r
}

pub(super) unsafe fn bus_add_match_internal_async(
    bus: *mut sd_bus,
    ret_slot: *mut *mut sd_bus_slot,
    match_: *const c_char,
    callback: sd_bus_message_handler_t,
    userdata: *mut c_void,
    timeout_usec: u64,
) -> c_int {
    let mut m = Owned::NULL;
    check!(new_add_match(bus, match_, m.out()));
    sd_bus_call_async(bus, ret_slot, m.0, callback, userdata, timeout_usec)
}

/// Nobody waits for the reply.
pub(super) unsafe fn bus_remove_match_internal(bus: *mut sd_bus, match_: *const c_char) -> c_int {
    if !(*bus).bus_client {
        return -EINVAL;
    }
    let e = append_eavesdrop(bus, match_);
    call_driver_async!(
        bus,
        ptr::null_mut(),
        c"RemoveMatch",
        None,
        ptr::null_mut(),
        c"s",
        e.0
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_name_machine_id(
    bus: *mut sd_bus,
    name: *const c_char,
    ret: *mut sd_id128_t,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!(!name.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(bus);
    assert_return!(service_name_is_valid(name), -EINVAL);
    if !(*bus).bus_client {
        return -EINVAL;
    }
    if !(*bus).state.is_open() {
        return -ENOTCONN;
    }
    if streq_ptr(name, (*bus).unique_name) {
        return sd_id128_get_machine(ret);
    }
    let (mut m, mut reply) = (Owned::NULL, Owned::NULL);
    check!(sd_bus_message_new_method_call(
        bus,
        m.out(),
        name,
        c"/".as_ptr(),
        c"org.freedesktop.DBus.Peer".as_ptr(),
        c"GetMachineId".as_ptr()
    ));
    check!(sd_bus_message_set_auto_start(m.0, 0));
    check!(sd_bus_call(bus, m.0, 0, ptr::null_mut(), reply.out()));
    let mut id: *const c_char = ptr::null();
    check!(sd_bus_message_read(reply.0, c"s".as_ptr(), &raw mut id));
    sd_id128_from_string(id, ret)
}
