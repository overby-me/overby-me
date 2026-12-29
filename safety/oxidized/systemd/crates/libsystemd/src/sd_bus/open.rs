//! `sd-bus.c`: the ways to open a bus, and the default bus of each thread.

use std::cell::Cell;
use std::ffi::{c_char, c_int};
use std::ptr;

use ::sd_bus::{
    DEFAULT_SYSTEM_BUS_ADDRESS, address_machine, address_system_remote,
    machine_spec_is_current_identity,
};
use sd_basic::cgroup_util::cg_pid_get_owner_uid;
use sd_basic::env_util::secure_getenv;
use sd_basic::hostname_util::machine_spec_valid;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result, log_debug};

use super::address::bus_start_address;
use super::bus::*;
use super::creds::{SD_BUS_CREDS_EFFECTIVE_CAPS, SD_BUS_CREDS_EUID, SD_BUS_CREDS_UID};
use super::event::sd_event_get_tid;
use super::internal::bus_address_escape;
use super::process::bus_send_hello;
use super::socket::bus_socket_take_fd;
use super::types::*;
use super::util::*;
use crate::ffi::{neg, opt_str};

type Default = std::thread::LocalKey<Cell<*mut sd_bus>>;
type Open = unsafe extern "C" fn(*mut *mut sd_bus) -> c_int;

thread_local! {
    pub(super) static DEFAULT_SYSTEM_BUS: Cell<*mut sd_bus> = const { Cell::new(ptr::null_mut()) };
    pub(super) static DEFAULT_USER_BUS: Cell<*mut sd_bus> = const { Cell::new(ptr::null_mut()) };
    static DEFAULT_STARTER_BUS: Cell<*mut sd_bus> = const { Cell::new(ptr::null_mut()) };
}

/// The variable has nothing to drop, so it is there as long as the thread.
fn variable(bus: &'static Default) -> *mut *mut sd_bus {
    bus.with(Cell::as_ptr)
}

/// Which bus this process belongs to, and how to open it. If somebody started it on a bus the variable says which one that is, and the
/// address does not matter for the two that are well known, so that the connection is shared.
pub(super) fn bus_choose_default() -> (Open, *mut *mut sd_bus) {
    let user: (Open, _) = (sd_bus_open_user, &DEFAULT_USER_BUS);
    let system: (Open, _) = (sd_bus_open_system, &DEFAULT_SYSTEM_BUS);
    let (open, bus) = match secure_getenv("DBUS_STARTER_BUS_TYPE").as_deref() {
        Some("system") => system,
        Some("user" | "session") => user,
        _ if secure_getenv("DBUS_STARTER_ADDRESS").is_some() => {
            (sd_bus_open as Open, &DEFAULT_STARTER_BUS)
        }
        _ if cg_pid_get_owner_uid(0).is_ok() => user,
        _ => system,
    };
    (open, variable(bus))
}

unsafe fn bus_default(open: Open, default_bus: *mut *mut sd_bus, ret: *mut *mut sd_bus) -> c_int {
    if ret.is_null() {
        return (!(*default_bus).is_null()).into();
    }
    if !(*default_bus).is_null() {
        *ret = sd_bus_ref(*default_bus);
        return 0;
    }
    let mut b = ptr::null_mut();
    check!(open(&raw mut b));
    (*b).default_bus_ptr = default_bus;
    (*b).tid = libc::gettid();
    *default_bus = b;
    *ret = b;
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_default_system(ret: *mut *mut sd_bus) -> c_int {
    bus_default(sd_bus_open_system, variable(&DEFAULT_SYSTEM_BUS), ret)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_default_user(ret: *mut *mut sd_bus) -> c_int {
    bus_default(sd_bus_open_user, variable(&DEFAULT_USER_BUS), ret)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_default(ret: *mut *mut sd_bus) -> c_int {
    let (open, default_bus) = bus_choose_default();
    bus_default(open, default_bus, ret)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_default_flush_close() {
    for bus in [&DEFAULT_STARTER_BUS, &DEFAULT_USER_BUS, &DEFAULT_SYSTEM_BUS] {
        // Whoever has the only reference may drop it while this waits.
        sd_bus_flush_close_unref(sd_bus_ref(bus.with(Cell::get)));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_get_tid(b: *mut sd_bus, ret: *mut libc::pid_t) -> c_int {
    assert_return!(!b.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    same_origin!(b);
    if (*b).tid != 0 {
        *ret = (*b).tid;
        return 0;
    }
    if !(*b).event.is_null() {
        return sd_event_get_tid((*b).event, ret);
    }
    -ENXIO
}

unsafe fn bus_start_fd(b: *mut sd_bus) -> c_int {
    log_debug!(
        "sd-bus: starting bus {} on fds {}/{}...",
        Na((*b).description),
        (*b).input_fd,
        (*b).output_fd
    );
    for fd in [(*b).input_fd, (*b).output_fd] {
        let fd = sd_basic::fd_util::borrow_fd(fd);
        let r = sd_basic::fd_util::fd_nonblock(fd, true)
            .and_then(|_| sd_basic::fd_util::fd_cloexec(fd, true));
        if let Err(e) = r {
            return neg(e);
        }
    }
    bus_socket_take_fd(b)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_start(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).state == BusState::Unset, -EPERM);
    same_origin!(bus);
    bus_set_state(bus, BusState::Opening);
    if (*bus).is_server && (*bus).bus_client {
        return -EINVAL;
    }
    let r = if (*bus).input_fd >= 0 {
        bus_start_fd(bus)
    } else if !(*bus).address.is_null()
        || (*bus).sockaddr.family() != libc::AF_UNSPEC
        || !(*bus).exec_path.is_null()
        || !(*bus).machine.is_null()
    {
        bus_start_address(bus)
    } else {
        return -EINVAL;
    };
    if r < 0 {
        sd_bus_close(bus);
        return r;
    }
    bus_send_hello(bus)
}

/// The capabilities and the user are needed to decide who may call what.
const CREDS_FOR_ACCESS: u64 = SD_BUS_CREDS_UID | SD_BUS_CREDS_EUID | SD_BUS_CREDS_EFFECTIVE_CAPS;

/// A bus with the address that `prepare` gives it, started.
unsafe fn open(
    ret: *mut *mut sd_bus,
    description: *const c_char,
    prepare: impl Fn(*mut sd_bus) -> c_int,
) -> c_int {
    let mut b = Owned::NULL;
    check!(sd_bus_new(b.out()));
    if !description.is_null() {
        check!(sd_bus_set_description(b.0, description));
    }
    check!(prepare(b.0));
    (*b.0).bus_client = true;
    check!(sd_bus_start(b.0));
    *ret = b.take();
    0
}

unsafe fn set_address(b: *mut sd_bus, address: impl AsRef<[u8]>) -> c_int {
    let address = Owned::<c_char>(to_c(address));
    if address.0.is_null() {
        return -ENOMEM;
    }
    sd_bus_set_address(b, address.0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_with_description(
    ret: *mut *mut sd_bus,
    description: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), -EINVAL);
    match secure_getenv("DBUS_STARTER_BUS_TYPE").as_deref() {
        Some("system") => return sd_bus_open_system_with_description(ret, description),
        Some("session" | "user") => return sd_bus_open_user_with_description(ret, description),
        _ => {}
    }
    let Some(address) = secure_getenv("DBUS_STARTER_ADDRESS") else {
        return if cg_pid_get_owner_uid(0).is_ok() {
            sd_bus_open_user_with_description(ret, description)
        } else {
            sd_bus_open_system_with_description(ret, description)
        };
    };
    // C forgets the description here.
    open(ret, ptr::null(), |b| {
        check!(set_address(b, &address));
        // This may be any bus, so do not trust it.
        (*b).trusted = false;
        (*b).is_local = false;
        (*b).creds_mask |= CREDS_FOR_ACCESS;
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open(ret: *mut *mut sd_bus) -> c_int {
    sd_bus_open_with_description(ret, ptr::null())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_system_with_description(
    ret: *mut *mut sd_bus,
    description: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), -EINVAL);
    open(ret, description, |b| {
        let address = secure_getenv("DBUS_SYSTEM_BUS_ADDRESS");
        check!(set_address(
            b,
            address.as_deref().unwrap_or(DEFAULT_SYSTEM_BUS_ADDRESS)
        ));
        (*b).runtime_scope = Some(RuntimeScope::System);
        // Anybody can send messages there.
        (*b).trusted = false;
        (*b).creds_mask |= CREDS_FOR_ACCESS;
        (*b).is_local = true;
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_system(ret: *mut *mut sd_bus) -> c_int {
    sd_bus_open_system_with_description(ret, ptr::null())
}

fn user_address() -> Result<Vec<u8>> {
    if let Some(address) = secure_getenv("DBUS_SESSION_BUS_ADDRESS") {
        return Ok(address.into_bytes());
    }
    let Some(e) = secure_getenv("XDG_RUNTIME_DIR") else {
        log_debug!("sd-bus: $XDG_RUNTIME_DIR not set, cannot connect to user bus.");
        return Err(Errno::ENOMEDIUM);
    };
    Ok([
        b"unix:path=",
        &bus_address_escape(e.as_bytes())[..],
        b"/bus",
    ]
    .concat())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_user_with_description(
    ret: *mut *mut sd_bus,
    description: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), -EINVAL);
    open(ret, description, |b| {
        match user_address() {
            Ok(address) => check!(set_address(b, address)),
            Err(e) => return neg(e),
        };
        (*b).runtime_scope = Some(RuntimeScope::User);
        // Only this user can send messages there.
        (*b).trusted = true;
        (*b).is_local = true;
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_user(ret: *mut *mut sd_bus) -> c_int {
    sd_bus_open_user_with_description(ret, ptr::null())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_system_remote(
    ret: *mut *mut sd_bus,
    host: *const c_char,
) -> c_int {
    assert_return!(!host.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    open(ret, ptr::null(), |b| {
        let address =
            opt_str(host).and_then(|host| address_system_remote(host.unwrap_or_default()));
        match address {
            Ok(address) => check!(set_address(b, address)),
            Err(e) => return neg(e),
        };
        (*b).trusted = false;
        (*b).runtime_scope = Some(RuntimeScope::System);
        (*b).is_local = false;
        0
    })
}

unsafe fn open_machine(ret: *mut *mut sd_bus, scope: RuntimeScope, machine: &str) -> c_int {
    if !machine_spec_valid(machine) {
        return -EINVAL;
    }
    open(ret, ptr::null(), |b| {
        match address_machine(scope, machine) {
            Ok(address) => check!(set_address(b, address)),
            Err(e) => return neg(e),
        };
        if scope == RuntimeScope::User {
            (*b).trusted = true;
        } else {
            (*b).runtime_scope = Some(scope);
        }
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_system_machine(
    ret: *mut *mut sd_bus,
    user_and_machine: *const c_char,
) -> c_int {
    assert_return!(!user_and_machine.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    let machine = text(user_and_machine);
    if machine_spec_is_current_identity(machine) {
        return sd_bus_open_system(ret);
    }
    open_machine(ret, RuntimeScope::System, machine)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_open_user_machine(
    ret: *mut *mut sd_bus,
    user_and_machine: *const c_char,
) -> c_int {
    assert_return!(!user_and_machine.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    let machine = text(user_and_machine);
    if machine_spec_is_current_identity(machine)
        && (secure_getenv("DBUS_SESSION_BUS_ADDRESS").is_some()
            || secure_getenv("XDG_RUNTIME_DIR").is_some())
    {
        return sd_bus_open_user(ret);
    }
    open_machine(ret, RuntimeScope::User, machine)
}
