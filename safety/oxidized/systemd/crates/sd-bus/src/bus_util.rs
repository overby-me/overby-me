//! What programs need around a connection (src/shared/bus-util.c): choosing one, common errors,
//! paths of client created objects.

use crate::bus_creds::{Creds, SD_BUS_CREDS_PID, SD_BUS_CREDS_PIDFD};
use crate::bus_internal::*;
use crate::bus_message::Message;
use crate::codec::BorrowedPairs;
use crate::error::{BusResult, Error};
use crate::names;
use crate::sd_bus::Bus;
use sd_basic::capsule_util::capsule_name_is_valid;
use sd_basic::chase::{ChaseFlags, chase_fd};
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::{errno_is_privilege, errno_of};
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::memfd_util::memfd_new_and_seal;
use sd_basic::pidref::{PidRef, pidref_set_pidfd};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{
    Errno, Result, log_error, log_error_errno, log_full, log_full_errno, log_full_errno_field,
};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

sd_basic::string_table! {
    /// Where the bus is.
    pub enum BusTransport {
        Local = "local",
        /// On another machine, reached with ssh.
        Remote = "remote",
        /// In a container.
        Machine = "machine",
        Capsule = "capsule",
    }
}

const HINT: &str = "(consider using --machine=<user>@.host --user to connect to bus of other user)";

pub fn bus_log_address_error(e: Errno, transport: BusTransport) -> Errno {
    if transport == BusTransport::Local && e == Errno::ENOMEDIUM {
        log_error!(
            "Failed to set bus address: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined {HINT}"
        );
        return e;
    }
    log_error_errno!(e, "Failed to set bus address")
}

pub fn bus_log_connect_full(
    log_level: i32,
    e: Errno,
    transport: BusTransport,
    scope: RuntimeScope,
) -> Errno {
    if transport == BusTransport::Local && e == Errno::ENOMEDIUM {
        log_full!(
            log_level,
            "Failed to connect to {scope} scope bus via {transport} transport: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined {HINT}"
        );
        return e;
    }
    if transport == BusTransport::Local && errno_is_privilege(e) {
        log_full!(
            log_level,
            "Failed to connect to {scope} scope bus via {transport} transport: Operation not permitted {HINT}"
        );
        return e;
    }
    log_full_errno!(
        log_level,
        e,
        "Failed to connect to {scope} scope bus via {transport} transport"
    )
}

pub fn bus_log_connect_error(e: Errno, transport: BusTransport, scope: RuntimeScope) -> Errno {
    bus_log_connect_full(LOG_ERR, e, transport, scope)
}

/// Blocks.
pub fn bus_log_parse_error(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to parse bus message")
}

pub fn bus_log_create_error(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to create bus message")
}

pub fn bus_name_has_owner(bus: &Bus, name: &str) -> BusResult<bool> {
    let reply = bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/dbus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    )?;
    Ok(reply.read()?)
}

pub fn bus_error_is_unknown_service(e: &Error) -> bool {
    e.has_names(&[
        names::SD_BUS_ERROR_SERVICE_UNKNOWN,
        names::SD_BUS_ERROR_NAME_HAS_NO_OWNER,
        names::BUS_ERROR_NO_SUCH_UNIT,
    ])
}

pub fn bus_error_is_connection(e: &Error) -> bool {
    e.has_names(&[
        names::SD_BUS_ERROR_NO_REPLY,
        names::SD_BUS_ERROR_DISCONNECTED,
        names::SD_BUS_ERROR_TIMED_OUT,
    ])
}

/// EPERM unless the other end of the socket is root or runs as we do.
pub fn bus_check_peercred(bus: &Bus) -> Result {
    let fd = bus.fd()?;
    let ucred = crate::sys::getsockopt::<libc::ucred>(fd, libc::SO_PEERCRED)?;
    if ucred.pid <= 0 {
        return Err(Errno::ENODATA);
    }
    // SAFETY: geteuid() cannot fail.
    if ucred.uid != 0 && ucred.uid != unsafe { libc::geteuid() } {
        return Err(Errno::EPERM);
    }
    Ok(())
}

fn connect_private(address: String) -> Result<Bus> {
    let bus = Bus::new();
    bus.set_address(address)?;
    bus.start()?;
    bus_check_peercred(&bus)?;
    Ok(bus)
}

/// Straight to PID 1, which works without a bus.
pub fn bus_connect_system_systemd() -> Result<Bus> {
    connect_private("unix:path=/run/systemd/private".into())
}

/// Straight to the manager of the user.
pub fn bus_connect_user_systemd() -> Result<Bus> {
    let e = secure_getenv("XDG_RUNTIME_DIR").ok_or(Errno::ENOMEDIUM)?;
    connect_private(format!(
        "unix:path={}/systemd/private",
        bus_address_escape(&e)
    ))
}

/// The address of a socket of a capsule. It only is valid as long as the descriptor is open. As the
/// manager of the capsule accepts nobody else, the connection is made with its credentials.
fn capsule_address(capsule: &str, suffix: &str) -> Result<(String, OwnedFd)> {
    if !capsule_name_is_valid(capsule) {
        return Err(Errno::EINVAL);
    }
    // This is territory of the user, hence no symlinks.
    let fd = chase_fd(
        &format!("/run/capsules/{capsule}/{suffix}"),
        None,
        ChaseFlags::SAFE | ChaseFlags::PROHIBIT_SYMLINKS,
    )?;
    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let st = std::fs::metadata(&path).map_err(|e| errno_of(&e))?;
    Ok((
        format!(
            "unix:path={},uid={},gid={}",
            bus_address_escape(&path),
            st.uid(),
            st.gid()
        ),
        fd,
    ))
}

/// Keep the descriptor until the connection is there.
pub fn bus_set_address_capsule_bus(bus: &Bus, capsule: &str) -> Result<OwnedFd> {
    let (address, fd) = capsule_address(capsule, "bus")?;
    bus.set_address(address)?;
    Ok(fd)
}

pub fn bus_connect_capsule_systemd(capsule: &str) -> Result<Bus> {
    let (address, _fd) = capsule_address(capsule, "systemd/private")?;
    let bus = Bus::new();
    bus.set_address(address)?;
    bus.start()?;
    Ok(bus)
}

pub fn bus_connect_capsule_bus(capsule: &str) -> Result<Bus> {
    let bus = Bus::new();
    let _fd = bus_set_address_capsule_bus(&bus, capsule)?;
    bus.set_bus_client(true)?;
    bus.start()?;
    Ok(bus)
}

fn check_booted() -> Result {
    if std::path::Path::new("/run/systemd/system/").exists() {
        return Ok(());
    }
    log_error!("System has not been booted with systemd as init system (PID 1). Can't operate.");
    Err(Errno::EHOSTDOWN)
}

/// Connects to the bus that the options of a program ask for.
pub fn bus_connect_transport(
    transport: BusTransport,
    host: Option<&str>,
    scope: RuntimeScope,
) -> Result<Bus> {
    let is_user = scope == RuntimeScope::User;
    match (transport, host) {
        (BusTransport::Local, None) if is_user => Bus::open_user(),
        (BusTransport::Local, None) => {
            check_booted()?;
            Bus::open_system()
        }
        (BusTransport::Remote, _) if is_user => Err(Errno::EOPNOTSUPP),
        (BusTransport::Remote, Some(host)) => Bus::open_system_remote(host),
        (BusTransport::Machine, Some(host)) if is_user => Bus::open_user_machine(host),
        (BusTransport::Machine, Some(host)) => Bus::open_system_machine(host),
        (BusTransport::Capsule, Some(host)) if is_user => bus_connect_capsule_bus(host),
        _ => Err(Errno::EINVAL),
    }
}

/// The same for talking to the service manager, for which there may be a shorter way than a bus.
pub fn bus_connect_transport_systemd(
    transport: BusTransport,
    host: Option<&str>,
    scope: RuntimeScope,
) -> Result<Bus> {
    let is_user = scope == RuntimeScope::User;
    match (transport, host) {
        (BusTransport::Local, None) if is_user => match bus_connect_user_systemd() {
            Err(e @ Errno::ENOMEDIUM) if secure_getenv("DBUS_SESSION_BUS_ADDRESS").is_some() => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "$XDG_RUNTIME_DIR not set, unable to connect to private bus. Falling back to session bus."
                );
                Bus::open_user()
            }
            r => r,
        },
        (BusTransport::Local, None) => {
            check_booted()?;
            // SAFETY: geteuid() cannot fail.
            if unsafe { libc::geteuid() } == 0 {
                bus_connect_system_systemd()
            } else {
                Bus::open_system()
            }
        }
        (BusTransport::Remote | BusTransport::Machine, _) if is_user => Err(Errno::EOPNOTSUPP),
        (BusTransport::Remote, Some(host)) => Bus::open_system_remote(host),
        (BusTransport::Machine, Some(host)) => Bus::open_system_machine(host),
        (BusTransport::Capsule, Some(host)) if is_user => bus_connect_capsule_systemd(host),
        _ => Err(Errno::EINVAL),
    }
}

/// For services that start before the bus: waits for it to appear, and `process()` tells with a local
/// "Connected" signal when it did.
pub fn bus_open_system_watch_bind_with_description(description: Option<&str>) -> Result<Bus> {
    let bus = Bus::new();
    if let Some(d) = description {
        bus.set_description(d.into())?;
    }
    bus.set_address_system();
    bus.set_bus_client(true)?;
    bus.set_watch_bind(true)?;
    bus.set_connected_signal(true)?;
    bus.start()?;
    Ok(bus)
}

/// A path for an object that a client creates and names itself, below its unique name so that nobody
/// else can have the same.
pub fn bus_path_encode_unique(prefix: &str, sender_id: &str, external_id: &str) -> Result<String> {
    bus_path_encode(&bus_path_encode(prefix, sender_id)?, external_id)
}

/// The unique name and the name of the client, `None` for another kind of path.
pub fn bus_path_decode_unique(path: &str, prefix: &str) -> Option<(String, String)> {
    let (sender, external) = object_path_startswith(path, prefix)?.split_once('/')?;
    Some((bus_label_unescape(sender), bus_label_unescape(external)))
}

/// Replies with a dictionary of strings.
pub fn bus_reply_pair_array(m: &Message, l: &[(&str, &str)]) -> Result {
    m.reply_method_return(&(BorrowedPairs(l),))
}

/// The rule for calls to the hidden method that every service has, see the next function.
pub fn bus_malloc_status_match(destination: &str) -> String {
    format!(
        "type='method_call',interface='org.freedesktop.MemoryAllocation1',\
         path='/org/freedesktop/MemoryAllocation1',destination='{destination}',\
         member='GetMallocInfo'"
    )
}

/// Replies with what the allocator says about its memory.
pub fn method_dump_memory_state_by_fd(m: &Message) -> Result {
    let mut p = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: both variables outlive the stream.
    let f = unsafe { libc::open_memstream(&mut p, &mut size) };
    if f.is_null() {
        return Err(Errno::last());
    }
    // SAFETY: a stream that was just opened.
    let r = Errno::result(unsafe { malloc_info(0, f) });
    // SAFETY: nobody uses the stream after this.
    unsafe { libc::fclose(f) };
    if p.is_null() {
        return Err(Errno::ENOMEM);
    }
    // SAFETY: closing the stream has set the buffer and its size.
    let dump = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), size) }.to_vec();
    // SAFETY: the buffer belongs to whoever opened the stream.
    unsafe { libc::free(p.cast()) };
    r?;
    let fd = memfd_new_and_seal(Some("malloc-info"), &dump)?;
    m.reply_method_return(&(fd.as_fd(),))
}

unsafe extern "C" {
    fn malloc_info(options: libc::c_int, stream: *mut libc::FILE) -> libc::c_int;
}

pub fn bus_creds_get_pidref(c: &Creds) -> Result<PidRef> {
    let pid = c.pid()?;
    match c.pidfd() {
        Ok(fd) => pidref_set_pidfd(fd.as_fd()),
        Err(Errno::ENODATA) => Ok(PidRef::from_pid(pid)),
        Err(e) => Err(e),
    }
}

/// May have to ask the bus, and then blocks.
pub fn bus_query_sender_pidref(m: &Message) -> BusResult<PidRef> {
    let creds = m.query_sender_creds(SD_BUS_CREDS_PID | SD_BUS_CREDS_PIDFD)?;
    Ok(bus_creds_get_pidref(&creds)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-bus-marshal.c
    #[test]
    fn path_encode_unique() {
        let a = bus_path_encode_unique("/foo/bar", "some.sender", "a.suffix").unwrap();
        assert_eq!(a, "/foo/bar/some_2esender/a_2esuffix");
        assert_eq!(
            bus_path_decode_unique(&a, "/foo/bar"),
            Some(("some.sender".into(), "a.suffix".into()))
        );
        assert_eq!(bus_path_decode_unique(&a, "/bar/foo"), None);
        assert_eq!(
            bus_path_decode_unique("/foo/bar/onlyOneSuffix", "/foo/bar"),
            None
        );
        assert_eq!(
            bus_path_decode_unique("/foo/bar/_/_", "/foo/bar"),
            Some(("".into(), "".into()))
        );
    }

    #[test]
    fn transports() {
        let connect = |t, h, s| bus_connect_transport(t, h, s).err();
        use BusTransport::*;
        use RuntimeScope::*;
        assert_eq!(connect(Local, Some("foo"), User), Some(Errno::EINVAL));
        assert_eq!(connect(Remote, Some("foo"), User), Some(Errno::EOPNOTSUPP));
        assert_eq!(connect(Remote, Some("@"), System), Some(Errno::EINVAL));
        assert_eq!(
            connect(Machine, Some("foo_bar"), System),
            Some(Errno::EINVAL)
        );
        assert_eq!(
            connect(Capsule, Some("no-such-capsule"), User),
            Some(Errno::ENOENT)
        );
        assert_eq!(connect(Capsule, Some("a/b"), User), Some(Errno::EINVAL));
    }
}
