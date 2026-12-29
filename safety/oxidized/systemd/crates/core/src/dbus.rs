//! `src/core/dbus.c`: the connections of the manager.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use nix::sys::socket::{SockFlag, accept4};
use sd_basic::errno::errno_is_accept_again;
use sd_basic::fdset::FdSet;
use sd_basic::fs_util::touch;
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_randomize};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, log_get_max_level};
use sd_basic::path_util::path_join;
use sd_basic::serialize::serialize_item;
use sd_basic::socket_address::{bind, getpeercred, sockaddr_un_set_path, sockaddr_un_unlink};
use sd_basic::socket_util::{SOMAXCONN_DELUXE, socket};
use sd_basic::special::{SPECIAL_DBUS_SERVICE, SPECIAL_DBUS_SOCKET};
use sd_basic::string_util::strna;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::unit_def::{ExecDirectoryType, JobMode, UnitType};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full, log_full_errno,
    log_notice, log_warning, log_warning_errno,
};
use sd_bus::bus_control::{SD_BUS_NAME_ALLOW_REPLACEMENT, SD_BUS_NAME_REPLACE_EXISTING};
use sd_bus::bus_creds::{SD_BUS_CREDS_COMM, SD_BUS_CREDS_DESCRIPTION, SD_BUS_CREDS_PID};
use sd_bus::bus_internal::{interface_name_is_valid, object_path_startswith};
use sd_bus::bus_introspect::Introspect;
use sd_bus::bus_objects::{
    NodeEnumerator, ObjectFind, SD_BUS_VTABLE_DEPRECATED, SD_BUS_VTABLE_HIDDEN,
};
pub use sd_bus::bus_util::bus_query_sender_pidref;
use sd_bus::bus_util::{bus_malloc_status_match, method_dump_memory_state_by_fd};
use sd_bus::names::{BUS_ERROR_ONLY_BY_DEPENDENCY, BUS_ERROR_SHUTTING_DOWN};
use sd_bus::{Bus, BusResult, Error, MatchRule, Message, ObjectContext, ObjectServer, VtableEntry};
use sd_event::SourceId;

pub use crate::bus_event::*;
use crate::bus_polkit::{PolkitRegistry, async_polkit_forget_bus};
use crate::cgroup::manager_get_unit_by_pidref;
use crate::dbus_automount::BUS_AUTOMOUNT_VTABLE;
use crate::dbus_cgroup::BUS_CGROUP_VTABLE;
use crate::dbus_device::BUS_DEVICE_VTABLE;
use crate::dbus_execute::{BUS_EXEC_VTABLE, BUS_UNIT_EXEC_VTABLE};
use crate::dbus_job::{BUS_JOB_VTABLE, bus_job_enumerate, bus_job_find};
use crate::dbus_kill::BUS_KILL_VTABLE;
use crate::dbus_manager::{BUS_MANAGER_LOG_CONTROL_VTABLE, BUS_MANAGER_VTABLE};
use crate::dbus_mount::BUS_MOUNT_VTABLE;
use crate::dbus_path::BUS_PATH_VTABLE;
use crate::dbus_scope::BUS_SCOPE_VTABLE;
use crate::dbus_service::BUS_SERVICE_VTABLE;
use crate::dbus_slice::BUS_SLICE_VTABLE;
use crate::dbus_socket::BUS_SOCKET_VTABLE;
use crate::dbus_swap::BUS_SWAP_VTABLE;
use crate::dbus_target::BUS_TARGET_VTABLE;
use crate::dbus_timer::BUS_TIMER_VTABLE;
use crate::dbus_unit::{BUS_UNIT_CGROUP_VTABLE, BUS_UNIT_VTABLE};
use crate::dbus_util::{BusObject, BusVtable, error_is_errno};
use crate::job::JobType;
use crate::manager::{
    EVENT_PRIORITY_IPC, Manager, manager_add_job, manager_get_job_from_dbus_path,
    manager_load_unit, manager_load_unit_from_dbus_path, manager_unit_inactive_or_pending,
};
use crate::selinux_access::{mac_selinux_access_check, mac_selinux_unit_access_check};
use crate::unit::{UnitIdx, unit_dbus_path, unit_install_bus_match};

const CONNECTIONS_MAX: usize = 4096;

#[derive(Default)]
pub struct BusState {
    /// Where the manager offers its API, and where it looks for the names of
    /// services. The same connection in PID 1.
    pub api_bus: Option<Bus>,
    pub system_bus: Option<Bus>,
    pub private_buses: Vec<Bus>,
    pub private_listen_fd: Option<OwnedFd>,
    pub private_listen_event_source: Option<SourceId>,

    /// Clients that want signals. Those on private connections always do.
    pub subscribed: Option<BusTrack>,
    pub subscribed_as_strv: Vec<String>,
    pub api_bus_ready: bool,

    /// To notice that the bus after a reload is another one.
    pub bus_id: Id128,
    pub deserialized_bus_id: Id128,

    /// The request to answer once the reload is done.
    pub pending_reload_message_dbus: Option<Message>,

    pub polkit_registry: PolkitRegistry,

    /// All of the above that the event loop looks after.
    pub(crate) connections: Vec<Connection>,
    pub(crate) next_track_id: u64,
    /// What is offered is the same on all connections.
    pub(crate) objects: Rc<ObjectServer<Manager, BusObject>>,
    objects_registered: bool,
}

impl BusState {
    pub fn has_private_buses(&self) -> bool {
        !self.private_buses.is_empty()
    }
}

pub fn bus_send_pending_reload_message(m: &mut Manager) {
    let Some(message) = m.bus.pending_reload_message_dbus.take() else {
        return;
    };
    if let Err(e) = message.send() {
        log_warning_errno!(e, "Failed to send queued reload message, ignoring");
    }
}

pub(crate) fn signal_disconnected(m: &mut Manager, bus: &Bus) {
    if m.bus.api_bus.as_ref() == Some(bus) {
        log_notice!("Got disconnect on API bus.");
        bus_done_api(m);
    }
    if m.bus.system_bus.as_ref() == Some(bus) {
        // For the system manager this is the API bus.
        if !m.is_system() {
            log_notice!("Got disconnect on system bus.");
        }
        bus_done_system(m);
    }

    if let Some(i) = m.bus.private_buses.iter().position(|b| b == bus) {
        m.bus.private_buses.remove(i);
        log_debug!("Got disconnect on private connection.");
        destroy_bus(m, bus);
    }

    // For the ones nobody else looks after.
    bus_close_unref(m, bus);
}

fn activation_request(m: &mut Manager, name: &str) -> BusResult {
    if manager_unit_inactive_or_pending(m, SPECIAL_DBUS_SOCKET)
        || manager_unit_inactive_or_pending(m, SPECIAL_DBUS_SERVICE)
    {
        return Err(Error::new(
            BUS_ERROR_SHUTTING_DOWN,
            "Refusing activation, D-Bus is shutting down.",
        ));
    }

    let u = manager_load_unit(m, Some(name), None)?;
    if m[u].refuse_manual_start {
        return Err(Error::new(
            BUS_ERROR_ONLY_BY_DEPENDENCY,
            format!(
                "Operation refused, {} may be requested by dependency only \
                 (it is configured to refuse manual start/stop).",
                m[u].id
            ),
        ));
    }
    manager_add_job(m, JobType::Start, u, JobMode::Replace).map(drop)
}

fn signal_activation_request(m: &mut Manager, message: &Message) -> bool {
    let name: &str = match message.read() {
        Ok(name) => name,
        Err(e) => {
            log_error_errno!(e, "Failed to parse bus message");
            return false;
        }
    };
    let Err(error) = activation_request(m, name) else {
        return false;
    };
    log_debug!("D-Bus activation failed for {name}: {error}");

    let Some(bus) = message.bus() else {
        return false;
    };
    let reply = (|| {
        let mut reply = bus.new_signal(
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Activator",
            "ActivationFailure",
        )?;
        reply.append_args(&(name, &error.name, &error.message))?;
        Ok(reply)
    })();
    match reply {
        Err(e) => {
            let e: Errno = e;
            log_error_errno!(e, "Failed to create bus message");
        }
        Ok(reply) => {
            if let Err(e) = bus.send_to(reply, "org.freedesktop.DBus") {
                log_error_errno!(e, "Failed to respond with to bus activation request");
            }
        }
    }
    false
}

// Objects

fn find_unit(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<UnitIdx>> {
    if c.path == "/org/freedesktop/systemd1/unit/self" {
        let Some(message) = c.message else {
            return Ok(None);
        };
        let pidref = bus_query_sender_pidref(message)?;
        return Ok(manager_get_unit_by_pidref(m, &pidref));
    }
    match manager_load_unit_from_dbus_path(m, c.path) {
        Ok(u) => Ok(Some(u)),
        // A path that is none of a unit is no error, but the wish for a unit there cannot be is.
        Err(e) if error_is_errno(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn bus_unit_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    Ok(find_unit(m, c)?.map(BusObject::Unit))
}

fn find_unit_with_interface(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<UnitIdx>> {
    let u = find_unit(m, c)?;
    Ok(u.filter(|u| m[*u].unit_type().dbus_interface() == c.interface))
}

fn bus_unit_interface_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    Ok(find_unit_with_interface(m, c)?.map(BusObject::Unit))
}

fn bus_unit_cgroup_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let u = find_unit_with_interface(m, c)?;
    Ok(u.filter(|u| m[*u].cgroup_context.is_some())
        .map(BusObject::Unit))
}

fn bus_unit_exec_context_find(
    m: &mut Manager,
    c: &ObjectContext<'_>,
) -> BusResult<Option<BusObject>> {
    let u = find_unit_with_interface(m, c)?;
    Ok(u.filter(|u| m[*u].exec_context.is_some())
        .map(BusObject::Unit))
}

fn bus_kill_context_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let u = find_unit_with_interface(m, c)?;
    Ok(u.filter(|u| m[*u].kill_context.is_some())
        .map(BusObject::Unit))
}

fn bus_unit_enumerate(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.units.values().map(|u| unit_dbus_path(m, *u)).collect())
}

/// `src/shared/bus-object.h`
struct BusObjectImplementation {
    path: &'static str,
    interface: &'static str,
    vtables: &'static [&'static BusVtable],
    fallback_vtables: &'static [(&'static BusVtable, ObjectFind<Manager, BusObject>)],
    node_enumerator: Option<NodeEnumerator<Manager>>,
    children: &'static [BusObjectImplementation],
}

impl BusObjectImplementation {
    const fn new(path: &'static str, interface: &'static str) -> Self {
        Self {
            path,
            interface,
            vtables: &[],
            fallback_vtables: &[],
            node_enumerator: None,
            children: &[],
        }
    }

    const fn unit_type(
        t: UnitType,
        fallback_vtables: &'static [(&'static BusVtable, ObjectFind<Manager, BusObject>)],
    ) -> Self {
        Self {
            fallback_vtables,
            ..Self::new("/org/freedesktop/systemd1/unit", t.dbus_interface())
        }
    }
}

macro_rules! context_vtables {
    (cgroup, exec, kill: $vtable:ident) => {
        &[
            (&$vtable, bus_unit_interface_find),
            (&BUS_UNIT_CGROUP_VTABLE, bus_unit_cgroup_find),
            (&BUS_CGROUP_VTABLE, bus_unit_cgroup_find),
            (&BUS_EXEC_VTABLE, bus_unit_exec_context_find),
            (&BUS_UNIT_EXEC_VTABLE, bus_unit_exec_context_find),
            (&BUS_KILL_VTABLE, bus_kill_context_find),
        ]
    };
}

static BUS_OBJECTS: [BusObjectImplementation; 2] = [
    BusObjectImplementation {
        vtables: &[&BUS_MANAGER_VTABLE],
        children: &[
            BusObjectImplementation {
                fallback_vtables: &[(&BUS_JOB_VTABLE, bus_job_find)],
                node_enumerator: Some(bus_job_enumerate),
                ..BusObjectImplementation::new(
                    "/org/freedesktop/systemd1/job",
                    "org.freedesktop.systemd1.Job",
                )
            },
            BusObjectImplementation {
                fallback_vtables: &[(&BUS_UNIT_VTABLE, bus_unit_find)],
                node_enumerator: Some(bus_unit_enumerate),
                ..BusObjectImplementation::new(
                    "/org/freedesktop/systemd1/unit",
                    "org.freedesktop.systemd1.Unit",
                )
            },
            BusObjectImplementation::unit_type(
                UnitType::Automount,
                &[(&BUS_AUTOMOUNT_VTABLE, bus_unit_interface_find)],
            ),
            BusObjectImplementation::unit_type(
                UnitType::Device,
                &[(&BUS_DEVICE_VTABLE, bus_unit_interface_find)],
            ),
            BusObjectImplementation::unit_type(
                UnitType::Mount,
                context_vtables!(cgroup, exec, kill: BUS_MOUNT_VTABLE),
            ),
            BusObjectImplementation::unit_type(
                UnitType::Path,
                &[(&BUS_PATH_VTABLE, bus_unit_interface_find)],
            ),
            BusObjectImplementation::unit_type(
                UnitType::Scope,
                &[
                    (&BUS_SCOPE_VTABLE, bus_unit_interface_find),
                    (&BUS_UNIT_CGROUP_VTABLE, bus_unit_cgroup_find),
                    (&BUS_CGROUP_VTABLE, bus_unit_cgroup_find),
                    (&BUS_KILL_VTABLE, bus_kill_context_find),
                ],
            ),
            BusObjectImplementation::unit_type(
                UnitType::Service,
                context_vtables!(cgroup, exec, kill: BUS_SERVICE_VTABLE),
            ),
            BusObjectImplementation::unit_type(
                UnitType::Slice,
                &[
                    (&BUS_SLICE_VTABLE, bus_unit_interface_find),
                    (&BUS_UNIT_CGROUP_VTABLE, bus_unit_cgroup_find),
                    (&BUS_CGROUP_VTABLE, bus_unit_cgroup_find),
                ],
            ),
            BusObjectImplementation::unit_type(
                UnitType::Socket,
                context_vtables!(cgroup, exec, kill: BUS_SOCKET_VTABLE),
            ),
            BusObjectImplementation::unit_type(
                UnitType::Swap,
                context_vtables!(cgroup, exec, kill: BUS_SWAP_VTABLE),
            ),
            BusObjectImplementation::unit_type(
                UnitType::Target,
                &[(&BUS_TARGET_VTABLE, bus_unit_interface_find)],
            ),
            BusObjectImplementation::unit_type(
                UnitType::Timer,
                &[(&BUS_TIMER_VTABLE, bus_unit_interface_find)],
            ),
        ],
        ..BusObjectImplementation::new(
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        )
    },
    BusObjectImplementation {
        vtables: &[&BUS_MANAGER_LOG_CONTROL_VTABLE],
        ..BusObjectImplementation::new(
            "/org/freedesktop/LogControl1",
            "org.freedesktop.LogControl1",
        )
    },
];

/// Our own methods check access themselves. This is for the interfaces that every object has.
pub fn mac_selinux_filter(m: &mut Manager, message: &Message) -> BusResult {
    let verb = if message.is_method_call(Some("org.freedesktop.DBus.Properties"), Some("Set")) {
        "reload"
    } else if message.is_method_call(Some("org.freedesktop.DBus.Introspectable"), None)
        || message.is_method_call(Some("org.freedesktop.DBus.Properties"), None)
        || message.is_method_call(Some("org.freedesktop.DBus.ObjectManager"), None)
        || message.is_method_call(Some("org.freedesktop.DBus.Peer"), None)
    {
        "status"
    } else {
        return Ok(());
    };
    let Some(path) = message.path() else {
        return Ok(());
    };

    if object_path_startswith("/org/freedesktop/systemd1", path).is_some() {
        return mac_selinux_access_check!(m, message, verb);
    }
    let u = if path == "/org/freedesktop/systemd1/unit/self" {
        bus_query_sender_pidref(message)
            .ok()
            .and_then(|pidref| manager_get_unit_by_pidref(m, &pidref))
    } else {
        match manager_get_job_from_dbus_path(m, path) {
            Ok(j) => Some(m[j].unit),
            Err(_) => manager_load_unit_from_dbus_path(m, path).ok(),
        }
    };
    match u {
        Some(u) => mac_selinux_unit_access_check!(m, u, message, verb),
        None => Ok(()),
    }
}

/// `bus_add_implementation()`
fn bus_add_implementation(
    server: &ObjectServer<Manager, BusObject>,
    i: &BusObjectImplementation,
) -> Result {
    log_debug!(
        "Registering bus object implementation for path={} iface={}",
        i.path,
        i.interface
    );
    let failed = |e: Errno| {
        log_error_errno!(
            e,
            "Failed to register bus path {} with interface {}",
            i.path,
            i.interface
        )
    };
    for vtable in i.vtables {
        server
            .add_object_vtable(i.path, i.interface, vtable, BusObject::Manager)
            .map_err(failed)?;
    }
    for (vtable, find) in i.fallback_vtables {
        server
            .add_fallback_vtable(i.path, i.interface, vtable, *find)
            .map_err(failed)?;
    }
    if let Some(enumerator) = i.node_enumerator {
        server
            .add_node_enumerator(i.path, enumerator)
            .map_err(|e| log_error_errno!(e, "Failed to add node enumerator for {}", i.path))?;
    }
    i.children
        .iter()
        .try_for_each(|c| bus_add_implementation(server, c))
}

fn find_implementation(
    pattern: &str,
    objects: &'static [BusObjectImplementation],
) -> Option<&'static BusObjectImplementation> {
    objects.iter().find_map(|i| {
        if pattern == i.path || pattern == i.interface {
            return Some(i);
        }
        find_implementation(pattern, i.children)
    })
}

fn bus_introspect_implementation(intro: &mut Introspect, i: &BusObjectImplementation) {
    for vtable in i
        .vtables
        .iter()
        .chain(i.fallback_vtables.iter().map(|(v, _)| v))
    {
        intro.write_interface(i.interface, vtable);
    }
}

fn list_paths(out: &mut String, objects: &[BusObjectImplementation]) {
    for i in objects {
        *out += &format!("{}\t{}\n", i.path, i.interface);
        list_paths(out, i.children);
    }
}

/// For `systemd --dump-bus-interface`: `pattern` is a path, an interface, or "list".
pub fn bus_manager_introspect_implementations(out: &mut String, pattern: &str) -> Result {
    if pattern == "list" {
        list_paths(out, &BUS_OBJECTS);
        return Ok(());
    }

    let is_interface = interface_name_is_valid(pattern);
    let i = find_implementation(pattern, &BUS_OBJECTS).ok_or_else(|| {
        let what = if is_interface {
            "Interface"
        } else {
            "Object path"
        };
        sd_basic::log_error!("{what} {pattern} not found");
        Errno::ENOENT
    })?;

    // Not trusted, for all annotations about privileges to be there.
    let mut intro = Introspect::new(false);
    intro.write_default_interfaces(false);

    // Every unit has the generic interface besides the one of its type.
    let main = (!i.fallback_vtables.is_empty() && is_interface)
        .then(|| find_implementation(i.path, &BUS_OBJECTS))
        .flatten();
    if let Some(main) = main {
        bus_introspect_implementation(&mut intro, main);
    }
    if !main.is_some_and(|main| std::ptr::eq(main, i)) {
        bus_introspect_implementation(&mut intro, i);
    }

    let nodes: indexmap::IndexSet<&str> = i.children.iter().map(|c| c.path).collect();
    intro.write_child_nodes(nodes, i.path);
    *out += &intro.finish();
    Ok(())
}

/// The objects are the same for all connections, so this happens once.
fn bus_setup_api_vtables(m: &mut Manager) -> Result {
    if !m.bus.objects_registered {
        let objects = m.bus.objects.clone();
        BUS_OBJECTS
            .iter()
            .try_for_each(|i| bus_add_implementation(&objects, i))?;
        m.bus.objects_registered = true;
    }
    Ok(())
}

// Private connections

/// `bus_check_peercred()`
fn bus_check_peercred(bus: &Bus) -> Result {
    let fd = bus.fd()?;
    // SAFETY: the connection keeps the descriptor open.
    let ucred = getpeercred(unsafe { BorrowedFd::borrow_raw(fd) })?;
    // SAFETY: geteuid() cannot fail.
    if ucred.uid != 0 && ucred.uid != unsafe { libc::geteuid() } {
        return Err(Errno::EPERM);
    }
    Ok(())
}

/// Every error was logged already.
fn bus_setup_private_connection(
    m: &mut Manager,
    bus: &Bus,
    nfd: OwnedFd,
) -> std::result::Result<(), Errno> {
    let _ = bus.set_description("private-bus-connection".into());
    bus.set_fd(nfd)
        .map_err(|e| log_warning_errno!(e, "Failed to set fd on new connection bus"))?;
    bus_check_peercred(bus).map_err(|e| {
        log_warning_errno!(
            e,
            "Incoming private connection from unprivileged client, refusing"
        )
    })?;
    bus.set_server(sd_id128_randomize()).map_err(|e| {
        log_warning_errno!(e, "Failed to enable server support for new connection bus")
    })?;
    bus.set_sender(Some("org.freedesktop.systemd1"))
        .map_err(|e| log_warning_errno!(e, "Failed to set direct connection sender"))?;
    bus.start()
        .map_err(|e| log_warning_errno!(e, "Failed to start new connection bus"))?;

    if log_get_max_level() >= LOG_DEBUG {
        let creds = bus
            .get_owner_creds(SD_BUS_CREDS_PID | SD_BUS_CREDS_COMM | SD_BUS_CREDS_DESCRIPTION)
            .map_err(|e| log_warning_errno!(e, "Failed to get peer creds, ignoring"))
            .ok();
        let pid = creds.as_ref().and_then(|c| c.pid().ok()).unwrap_or(0);
        let comm = creds.as_ref().and_then(|c| c.comm().ok());
        let description = creds.as_ref().and_then(|c| c.description().ok());
        log_debug!(
            "Accepting direct incoming connection from {pid} ({}) [{}]",
            strna(comm),
            strna(description.as_deref())
        );
    }

    bus_attach_event(m, bus, EVENT_PRIORITY_IPC)
        .map_err(|e| log_warning_errno!(e, "Failed to attach new connection bus to event loop"))?;
    bus_setup_api_vtables(m)
        .map_err(|e| log_warning_errno!(e, "Failed to set up API vtables on new connection bus"))?;
    if let Err(e) = bus_register_malloc_status(m, bus, "org.freedesktop.systemd1") {
        log_warning_errno!(e, "Failed to register MemoryAllocation1, ignoring");
    }
    Ok(())
}

fn bus_on_connection(m: &mut Manager, fd: i32) {
    let nfd = match accept4(fd, SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC) {
        // SAFETY: the descriptor is new, and owned by nobody else.
        Ok(nfd) => unsafe { OwnedFd::from_raw_fd(nfd) },
        Err(e) => {
            if !errno_is_accept_again(e) {
                log_warning_errno!(e, "Failed to accept private connection, ignoring");
            }
            return;
        }
    };

    if m.bus.private_buses.len() >= CONNECTIONS_MAX {
        log_warning!("Too many concurrent connections, refusing");
        return;
    }

    let bus = Bus::new();
    if bus_setup_private_connection(m, &bus, nfd).is_err() {
        bus_close_unref(m, &bus);
        return;
    }
    m.bus.private_buses.push(bus);
    log_debug!("Accepted new private connection.");
}

pub fn bus_init_private(m: &mut Manager) -> Result {
    if m.bus.private_listen_fd.is_some() {
        return Ok(());
    }

    let path = if m.is_system() {
        // Only for a real init, not when testing.
        if std::process::id() != 1 {
            return Ok(());
        }
        "/run/systemd/private".into()
    } else {
        path_join(&[
            m.prefix[ExecDirectoryType::Runtime as usize]
                .as_deref()
                .unwrap_or(""),
            "systemd/private",
        ])
    };
    let sa = sockaddr_un_set_path(&path)
        .map_err(|e| log_error_errno!(e, "Failed to set socket path for private bus"))?;
    let _ = sockaddr_un_unlink(&sa);

    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .map_err(|e| log_error_errno!(e, "Failed to allocate private socket"))?;
    {
        let _umask = UmaskGuard::new(0o077);
        bind(fd.as_fd(), &sa).map_err(|e| log_error_errno!(e, "Failed to bind private socket"))?;
    }
    // SAFETY: a valid descriptor.
    Errno::result(unsafe { libc::listen(fd.as_raw_fd(), SOMAXCONN_DELUXE) })
        .map_err(|e| log_error_errno!(e, "Failed to make private socket listening"))?;

    // For those who wait with inotify for the socket to appear, listening does not cause an event.
    let _ = touch(&path);

    let source = m
        .event
        .add_io(
            fd.as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, _, fired| {
                if let sd_event::Fired::Io { fd, .. } = fired {
                    bus_on_connection(m, fd);
                }
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate event source"))?;
    m.event.set_description(source, "bus-connection");

    m.bus.private_listen_fd = Some(fd);
    m.bus.private_listen_event_source = Some(source);
    log_debug!("Successfully created private D-Bus server.");
    Ok(())
}

/// Memory statistics of the C library, for debugging: `bus_register_malloc_status()`.
fn bus_register_malloc_status(m: &mut Manager, bus: &Bus, destination: &str) -> Result {
    let rule = bus_malloc_status_match(destination);
    let handler = |_: &mut Manager, message: &Message| {
        if let Err(e) = method_dump_memory_state_by_fd(message) {
            let _ = message.reply_method_errno(e);
        }
        true
    };
    // Whether that works is not important enough to give up the connection.
    bus_add_match_async_floating(m, bus, &rule, Rc::new(handler), Some(Rc::new(|_, _| ()))).map_err(
        |e| {
            log_debug_errno!(
                e,
                "Failed to subscribe to GetMallocInfo() calls on MemoryAllocation1 interface"
            )
        },
    )
}

// API bus and system bus

fn bus_setup_api(m: &mut Manager, bus: &Bus) -> Result {
    bus_setup_api_vtables(m)?;

    let watched: Vec<_> = m
        .watch_bus
        .iter()
        .map(|(name, u)| (name.clone(), *u))
        .collect();
    for (name, u) in watched {
        if let Err(e) = unit_install_bus_match(m, u, &name) {
            log_error_errno!(
                e,
                "Failed to subscribe to NameOwnerChanged signal for '{name}'"
            );
        }
    }

    let r = MatchRule::signal(
        Some("org.freedesktop.DBus"),
        Some("/org/freedesktop/DBus"),
        Some("org.freedesktop.systemd1.Activator"),
        Some("ActivationRequest"),
    )
    .and_then(|rule| {
        bus_add_match_async_floating(
            m,
            bus,
            &rule.to_string(),
            Rc::new(signal_activation_request),
            None,
        )
    });
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to subscribe to activation signal");
    }

    // Replacing is allowed for reexecution: the old connection is kept until the new one has the
    // name, so that clients can wait for its end.
    bus_request_name_async(
        m,
        bus,
        "org.freedesktop.systemd1",
        SD_BUS_NAME_REPLACE_EXISTING | SD_BUS_NAME_ALLOW_REPLACEMENT,
    )
    .map_err(|e| log_error_errno!(e, "Failed to request name"))?;

    if let Err(e) = bus_register_malloc_status(m, bus, "org.freedesktop.systemd1") {
        log_warning_errno!(e, "Failed to register MemoryAllocation1, ignoring");
    }

    m.bus.api_bus_ready = true;
    log_debug!("Successfully connected to API bus.");
    Ok(())
}

fn api_bus_instance_id_reply(m: &mut Manager, bus: &Bus, reply: &Message) {
    if !bus.is_open() {
        // signal_disconnected() comes next.
        log_debug!("API bus connection closed before its instance ID was received.");
        return;
    }

    // Whatever happens, the saved subscriptions are for this connection or for none.
    let subscribed_as_strv = std::mem::take(&mut m.bus.subscribed_as_strv);
    let deserialized_bus_id = std::mem::replace(&mut m.bus.deserialized_bus_id, Id128::NULL);

    let (level, consequence) = if subscribed_as_strv.is_empty() {
        (LOG_DEBUG, "ignoring")
    } else {
        (LOG_WARNING, "not deserializing subscriptions")
    };
    if let Some(e) = reply.error() {
        log_full!(
            level,
            "Failed to query API bus instance ID, {consequence}: {e}"
        );
    } else {
        match reply.read::<&str>().map(sd_id128_from_string) {
            Err(e) => {
                log_full_errno!(
                    level,
                    e,
                    "Failed to read API bus instance ID, {consequence}"
                );
            }
            Ok(Err(e)) => {
                log_full_errno!(
                    level,
                    e,
                    "API bus instance ID not in expected format, {consequence}"
                );
            }
            Ok(Ok(id)) => {
                m.bus.bus_id = id;
                // Unique names mean something else on another instance of the bus.
                if deserialized_bus_id.is_null() || id == deserialized_bus_id {
                    let _ =
                        bus_track_coldplug(m, bus, BusTrackOwner::Subscribed, &subscribed_as_strv);
                }
            }
        }
    }

    if let Err(e) = bus_setup_api(m, bus) {
        log_error_errno!(e, "Failed to set up API bus");
        if m.bus.system_bus.as_ref() == Some(bus) {
            bus_done_system(m);
        }
        if m.bus.api_bus.as_ref() == Some(bus) {
            bus_done_api(m);
        }
    }
}

fn bus_track_coldplug(
    m: &mut Manager,
    bus: &Bus,
    owner: BusTrackOwner,
    names: &[String],
) -> Result {
    if names.is_empty() {
        return Ok(());
    }
    if m.bus.subscribed.is_none() {
        bus_track_new(m, bus, owner, false)?;
    }
    bus_track_add_name_many(m, owner, names)
}

pub fn bus_init_api(m: &mut Manager) -> Result {
    if m.bus.api_bus.is_some() {
        return Ok(());
    }

    // The same connection as to the system bus in the system manager.
    let bus = match &m.bus.system_bus {
        Some(bus) if m.is_system() => bus.clone(),
        _ => {
            let bus = if m.is_system() {
                Bus::open_system_with_description(Some("bus-api-system"))
            } else {
                Bus::open_user_with_description(Some("bus-api-user"))
            }
            .map_err(|e| log_error_errno!(e, "Failed to connect to API bus"))?;
            if let Err(e) = bus_attach_event(m, &bus, EVENT_PRIORITY_IPC) {
                bus_close_unref(m, &bus);
                return Err(log_error_errno!(
                    e,
                    "Failed to attach API bus to event loop"
                ));
            }
            bus
        }
    };

    // The API is set up when the ID of the bus instance is known, so that new subscriptions do not
    // get mixed with saved ones that turn out to be for another instance. Waiting for the reply here
    // could block for long: the socket may be there while nobody is behind it.
    m.bus.bus_id = Id128::NULL;
    let r = Message::new_method_call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetId",
    )
    .and_then(|call| {
        let weak = bus.downgrade();
        let handler: BusReplyHandler = Rc::new(move |m, reply| {
            if let Some(bus) = weak.upgrade() {
                api_bus_instance_id_reply(m, &bus, reply);
            }
        });
        bus_call_async_floating(m, &bus, call, 0, handler)
    });
    m.bus.api_bus = Some(bus.clone());
    if let Err(e) = r {
        if m.bus.subscribed_as_strv.is_empty() {
            log_debug_errno!(e, "Failed to enqueue API bus instance ID query, ignoring");
        } else {
            log_warning_errno!(
                e,
                "Failed to enqueue API bus instance ID query, not deserializing subscriptions"
            );
        }
        m.bus.subscribed_as_strv.clear();
        m.bus.deserialized_bus_id = Id128::NULL;

        if let Err(e) = bus_setup_api(m, &bus) {
            m.bus.api_bus = None;
            bus_close_unref(m, &bus);
            return Err(log_error_errno!(e, "Failed to set up API bus"));
        }
    }
    Ok(())
}

pub fn bus_init_system(m: &mut Manager) -> Result {
    if m.bus.system_bus.is_some() {
        return Ok(());
    }

    let bus = match &m.bus.api_bus {
        Some(bus) if m.is_system() => bus.clone(),
        _ => {
            let bus = Bus::open_system_with_description(Some("bus-system"))
                .map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
            if let Err(e) = bus_attach_event(m, &bus, EVENT_PRIORITY_IPC) {
                bus_close_unref(m, &bus);
                return Err(log_error_errno!(
                    e,
                    "Failed to attach system bus to event loop"
                ));
            }
            bus
        }
    };
    m.bus.system_bus = Some(bus);
    log_debug!("Successfully connected to system bus.");
    Ok(())
}

fn destroy_bus(m: &mut Manager, bus: &Bus) {
    let on_bus =
        |slot: &Option<BusSlot>| slot.as_ref().is_some_and(|s| s.bus().as_ref() == Some(bus));
    for u in m.watch_bus.values().copied().collect::<Vec<_>>() {
        if on_bus(&m[u].match_bus_slot) {
            m[u].match_bus_slot = None;
        }
        if on_bus(&m[u].get_name_owner_slot) {
            m[u].get_name_owner_slot = None;
        }
    }

    // Clients that are gone with the connection. The subscribers may be on the next one.
    let tracks_bus = |t: &Option<BusTrack>| t.as_ref().is_some_and(|t| t.bus() == bus);
    if tracks_bus(&m.bus.subscribed) {
        let subscribed = m.bus.subscribed.take();
        m.bus.subscribed_as_strv = subscribed.map_or_else(Vec::new, |t| t.to_strv());
        m.bus.deserialized_bus_id = std::mem::replace(&mut m.bus.bus_id, Id128::NULL);
    }
    for j in m.jobs.values().copied().collect::<Vec<_>>() {
        if tracks_bus(&m[j].bus_track) {
            m[j].bus_track = None;
        }
    }
    for u in m.units.values().copied().collect::<Vec<_>>() {
        if tracks_bus(&m[u].bus_track) {
            m[u].bus_track = None;
        }
        if m[u]
            .pending_freezer_invocation
            .as_ref()
            .is_some_and(|i| i.bus().as_ref() == Some(bus))
        {
            m[u].pending_freezer_invocation = None;
        }
    }
    if m.bus
        .pending_reload_message_dbus
        .as_ref()
        .is_some_and(|i| i.bus().as_ref() == Some(bus))
    {
        m.bus.pending_reload_message_dbus = None;
    }
    async_polkit_forget_bus(m, bus);

    // PID 1 must not wait for others. A connection that is not up yet would do nothing but wait, and
    // then discard what is queued.
    if !m.is_system() && bus.is_ready() {
        let _ = bus.flush();
    }
    bus_close_unref(m, bus);
}

pub fn bus_done_api(m: &mut Manager) {
    if let Some(bus) = m.bus.api_bus.take() {
        destroy_bus(m, &bus);
    }
    m.bus.api_bus_ready = false;
}

pub fn bus_done_system(m: &mut Manager) {
    if let Some(bus) = m.bus.system_bus.take() {
        destroy_bus(m, &bus);
    }
}

pub fn bus_done_private(m: &mut Manager) {
    for bus in std::mem::take(&mut m.bus.private_buses) {
        destroy_bus(m, &bus);
    }
    m.event.drop_source(&mut m.bus.private_listen_event_source);
    m.bus.private_listen_fd = None;
}

pub fn bus_done(m: &mut Manager) {
    bus_done_api(m);
    bus_done_system(m);
    bus_done_private(m);
    debug_assert!(
        m.bus.subscribed.is_none(),
        "subscribers without a connection"
    );
    m.bus.polkit_registry = PolkitRegistry::default();
}

/// For reexecution: the new instance does not use the descriptors, but keeps them until it is ready.
/// Clients can thus wait for that by waiting for the end of their connection.
pub fn bus_fdset_add_all(m: &Manager, fds: &mut FdSet) -> Result {
    // The system bus is only interesting where it is the API bus.
    for bus in m.bus.api_bus.iter().chain(&m.bus.private_buses) {
        if let Ok(fd) = bus.fd() {
            // SAFETY: the connection keeps the descriptor open.
            fds.put_dup(unsafe { BorrowedFd::borrow_raw(fd) })?;
        }
    }
    Ok(())
}

/// Calls `send` for all private connections, and for the API bus if somebody there is subscribed, or
/// is in the other track. Returns the first error.
pub fn bus_foreach_bus(
    m: &mut Manager,
    subscribed2: Option<BusTrackOwner>,
    send: &mut dyn FnMut(&mut Manager, &Bus) -> BusResult,
) -> BusResult {
    let tracks = [Some(BusTrackOwner::Subscribed), subscribed2];
    let subscribed = tracks
        .into_iter()
        .flatten()
        .any(|t| bus_track_count(m, t) > 0);

    let mut r = Ok(());
    for bus in m.bus.private_buses.clone() {
        // Those who only just connect do not miss anything.
        if bus.is_ready() {
            r = r.and(send(m, &bus));
        }
    }
    if subscribed && let Some(bus) = m.bus.api_bus.clone() {
        r = r.and(send(m, &bus));
    }
    r
}

pub fn bus_track_serialize(t: Option<&BusTrack>, f: &mut String, prefix: &str) {
    for name in t.map_or_else(Vec::new, BusTrack::to_strv) {
        let _ = serialize_item(f, prefix, name.as_str());
    }
}

/// How many messages wait to be sent to clients.
pub fn manager_bus_n_queued_write(m: &Manager) -> u64 {
    m.bus
        .private_buses
        .iter()
        .chain(&m.bus.api_bus)
        .map(|bus| bus.n_queued_write() as u64)
        .sum()
}

/// `systemd --dump-bus-properties`
pub fn dump_bus_properties(f: &mut String) {
    let vtables: [&BusVtable; 19] = [
        &BUS_AUTOMOUNT_VTABLE,
        &BUS_CGROUP_VTABLE,
        &BUS_DEVICE_VTABLE,
        &BUS_EXEC_VTABLE,
        &BUS_UNIT_EXEC_VTABLE,
        &BUS_JOB_VTABLE,
        &BUS_KILL_VTABLE,
        &BUS_MANAGER_VTABLE,
        &BUS_MOUNT_VTABLE,
        &BUS_PATH_VTABLE,
        &BUS_SCOPE_VTABLE,
        &BUS_SERVICE_VTABLE,
        &BUS_SLICE_VTABLE,
        &BUS_SOCKET_VTABLE,
        &BUS_SWAP_VTABLE,
        &BUS_TARGET_VTABLE,
        &BUS_TIMER_VTABLE,
        &BUS_UNIT_VTABLE,
        &BUS_UNIT_CGROUP_VTABLE,
    ];
    for entry in vtables.iter().flat_map(|v| v.entries) {
        if let VtableEntry::Property(p) = entry
            && p.flags & (SD_BUS_VTABLE_DEPRECATED | SD_BUS_VTABLE_HIDDEN) == 0
        {
            *f += p.member;
            f.push('\n');
        }
    }
}

#[cfg(test)]
#[path = "tests/dbus.rs"]
mod tests;
