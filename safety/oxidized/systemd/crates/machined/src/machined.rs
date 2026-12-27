//! The daemon: its state, start and main loop.

use std::collections::HashMap;
use std::ffi::OsString;
use std::ops::{Index, IndexMut};
use std::rc::Rc;

use indexmap::IndexMap;
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE, log_set_facility};
use sd_basic::mkdir::mkdir_label;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::pidref::{PidRef, pidref_equal, pidref_set_pid};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::special::SPECIAL_ROOT_SLICE;
use sd_basic::time::{DualTimestamp, Usec};
use sd_basic::vsock_util::vsock_check_available;
use sd_basic::{Errno, Result, log_error_errno, log_full_errno, log_warning_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::BUS_SYSTEMD_MGR;
use sd_daemon_shared::bus_event::{
    BusMatchHandler, bus_attach_event, bus_match_signal_async_floating, bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::daemon::{
    bus_event_loop_with_idle, bus_set_exit_on_disconnect, set_signal_exit,
};
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS_SCOPE, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{AttachedServer, Daemon, application};
use sd_event::SourceId;
use sd_machine_shared::discover_image::Image;
use sd_shared::main_func::log_setup;
use sd_shared::verbs::{Cli, Item};

use crate::machine::{
    Machine, MachineClass, MachineId, machine_add_to_gc_queue, machine_free, machine_link,
    machine_load, machine_new, machine_start,
};
use crate::machined_core::{manager_add_machine, manager_gc};
use crate::machined_dbus::{
    MANAGER_OBJECT, match_job_removed, match_properties_changed, match_reloading,
    match_unit_removed,
};
use crate::machined_varlink::{manager_varlink_done, manager_varlink_init};
use crate::operation::{Operation, OperationId, operation_free};

const DEFAULT_EXIT_USEC: Usec = 30 * 1_000_000;

/// What the objects on the bus stand for.
#[derive(Clone, Debug)]
pub enum Object {
    Manager,
    Machine(MachineId),
    /// By name, to be found in `Manager::image_cache`.
    Image(String),
}

pub type Link = sd_daemon_shared::VarlinkLink<Manager>;

pub struct Manager {
    pub daemon: Daemon<Manager>,
    /// Where we offer our services, and find the service manager.
    api_bus: Option<Bus>,
    /// For services of the system, e.g. polkit.
    pub system_bus: Option<Bus>,

    machines: IndexMap<MachineId, Machine>,
    machines_by_name: HashMap<String, MachineId>,
    /// Only those that have a unit for themselves, not those in a cgroup further down.
    machines_by_unit: HashMap<String, MachineId>,
    machines_by_leader: Vec<MachineId>,
    last_machine: u64,

    pub deferred_gc_event_source: Option<SourceId>,
    pub machine_gc_queue: Vec<MachineId>,
    pub host_machine: Option<MachineId>,

    /// By name, until the event loop has nothing to do.
    pub image_cache: IndexMap<String, Image>,
    pub image_cache_defer_event: Option<SourceId>,

    pub operations: IndexMap<OperationId, Operation>,
    pub last_operation: u64,

    pub varlink_userdb_server: Option<AttachedServer<Manager>>,
    pub varlink_machine_server: Option<AttachedServer<Manager>>,
    pub varlink_resolve_hook_server: Option<AttachedServer<Manager>>,
    pub query_filter_subscriptions: Vec<Link>,

    pub runtime_scope: RuntimeScope,
    pub state_dir: String,
}

application!(Manager, daemon, Object = Object);

impl Index<MachineId> for Manager {
    type Output = Machine;
    fn index(&self, id: MachineId) -> &Machine {
        &self.machines[&id]
    }
}

impl IndexMut<MachineId> for Manager {
    fn index_mut(&mut self, id: MachineId) -> &mut Machine {
        &mut self.machines[&id]
    }
}

impl Manager {
    /// A handle to it. There is one from the start on.
    #[expect(
        clippy::expect_used,
        reason = "set before the event loop starts and never unset"
    )]
    pub fn api_bus(&self) -> Bus {
        self.api_bus.clone().expect("not connected to the bus")
    }

    pub fn machine_ids(&self) -> Vec<MachineId> {
        self.machines.keys().copied().collect()
    }

    pub fn machines(&self) -> impl Iterator<Item = (MachineId, &Machine)> {
        self.machines.iter().map(|(id, m)| (*id, m))
    }

    pub fn machine_mut(&mut self, id: MachineId) -> Option<&mut Machine> {
        self.machines.get_mut(&id)
    }

    pub fn machine_by_name(&self, name: &str) -> Option<MachineId> {
        self.machines_by_name.get(name).copied()
    }

    pub fn machine_by_unit(&self, unit: &str) -> Option<MachineId> {
        self.machines_by_unit.get(unit).copied()
    }

    pub fn machine_by_leader(&self, pidref: &PidRef) -> Option<MachineId> {
        self.machines_by_leader
            .iter()
            .copied()
            .find(|id| pidref_equal(&self[*id].leader, pidref))
    }

    /// For [`machine_link`] only.
    pub fn insert_machine(&mut self, machine: Machine) -> Result<MachineId> {
        if self.machines_by_name.contains_key(&machine.name) {
            return Err(Errno::EEXIST);
        }
        self.last_machine += 1;
        let id = MachineId(self.last_machine);
        self.machines_by_name.insert(machine.name.clone(), id);
        self.machines.insert(id, machine);
        Ok(id)
    }

    /// For [`machine_free`] only.
    pub fn remove_machine(&mut self, id: MachineId) -> Option<Machine> {
        let machine = self.machines.shift_remove(&id)?;
        self.machines_by_name.remove(&machine.name);
        self.machines_by_leader.retain(|other| *other != id);
        if self.host_machine == Some(id) {
            self.host_machine = None;
        }
        Some(machine)
    }

    /// `EEXIST` if the unit belongs to another machine.
    pub fn put_machine_by_unit(&mut self, unit: String, id: MachineId) -> Result {
        match *self.machines_by_unit.entry(unit).or_insert(id) {
            other if other == id => Ok(()),
            _ => Err(Errno::EEXIST),
        }
    }

    pub fn remove_machine_by_unit(&mut self, unit: &str, id: MachineId) {
        if self.machines_by_unit.get(unit) == Some(&id) {
            self.machines_by_unit.remove(unit);
        }
    }

    /// `EEXIST` if it is the leader of another machine.
    pub fn put_machine_by_leader(&mut self, id: MachineId) -> Result {
        match self.machine_by_leader(&self[id].leader) {
            Some(other) if other == id => Ok(()),
            Some(_) => Err(Errno::EEXIST),
            None => {
                self.machines_by_leader.push(id);
                Ok(())
            }
        }
    }
}

fn manager_new(scope: RuntimeScope) -> Result<Manager> {
    let state_dir = runtime_directory_generic(scope, "systemd/machines")?;
    let mut m = Manager {
        daemon: Daemon::new()?,
        api_bus: None,
        system_bus: None,
        machines: IndexMap::new(),
        machines_by_name: HashMap::new(),
        machines_by_unit: HashMap::new(),
        machines_by_leader: Vec::new(),
        last_machine: 0,
        deferred_gc_event_source: None,
        machine_gc_queue: Vec::new(),
        host_machine: None,
        image_cache: IndexMap::new(),
        image_cache_defer_event: None,
        operations: IndexMap::new(),
        last_operation: 0,
        varlink_userdb_server: None,
        varlink_machine_server: None,
        varlink_resolve_hook_server: None,
        query_filter_subscriptions: Vec::new(),
        runtime_scope: scope,
        state_dir,
    };
    set_signal_exit(&mut m)?;
    add_sigrtmin18(&mut m.daemon.event)?;
    if let Err(e) = add_memory_pressure(&mut m.daemon.event) {
        let quiet = errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EHOSTDOWN;
        let level = if quiet { LOG_DEBUG } else { LOG_NOTICE };
        log_full_errno!(
            level,
            e,
            "Unable to create memory pressure event source, ignoring"
        );
    }
    m.daemon.set_watchdog();
    Ok(m)
}

/// `manager_unref()`
fn manager_free(mut m: Manager) {
    for id in m.operations.keys().copied().collect::<Vec<_>>() {
        operation_free(&mut m, id);
    }
    for id in m.machine_ids() {
        machine_free(&mut m, id);
    }
    manager_varlink_done(&mut m);
}

fn manager_add_host_machine(m: &mut Manager) -> Result {
    if m.runtime_scope != RuntimeScope::System || m.host_machine.is_some() {
        return Ok(());
    }
    let mid =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to get machine ID"))?;
    let pidref =
        pidref_set_pid(1).map_err(|e| log_error_errno!(e, "Failed to open reference to PID 1"))?;

    let mut t = machine_new(Some(MachineClass::Host), ".host");
    t.leader = pidref;
    t.id = mid;
    // The CID for loopback instead of the actual one, for the record of the host to be always the same.
    if vsock_check_available().is_ok() {
        t.vsock_cid = libc::VMADDR_CID_LOCAL;
    }
    t.root_directory = Some("/".into());
    t.unit = Some(SPECIAL_ROOT_SLICE.into());
    t.timestamp = DualTimestamp::from_boottime(0);
    let id =
        machine_link(m, t).map_err(|e| log_error_errno!(e, "Failed to link machine to manager"))?;
    m.host_machine = Some(id);
    Ok(())
}

fn manager_enumerate_machines(m: &mut Manager) -> Result {
    manager_add_host_machine(m)?;

    let dir = match std::fs::read_dir(&m.state_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open '{}'", m.state_dir))?,
    };
    let mut r = Ok(());
    for de in dir {
        let de = de.map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))?;
        let Ok(name) = de.file_name().into_string() else {
            continue;
        };
        // Links from the name of the unit to the machine are no machines.
        if de
            .file_type()
            .is_ok_and(|t| !t.is_file() && !t.is_symlink())
            || name.starts_with("unit:")
            || !hostname_is_valid(&name, ValidHostnameFlags::empty())
        {
            continue;
        }
        let added = match manager_add_machine(m, &name) {
            Ok(id) => {
                machine_add_to_gc_queue(m, id);
                machine_load(&mut m[id])
            }
            Err(e) => Err(log_error_errno!(
                e,
                "Failed to add machine by file name {name}"
            )),
        };
        r = r.and(added);
    }
    r
}

pub static LOG_CONTROL: BusObjectImplementation<Manager, Object> = log_control_object();

fn match_signal(
    m: &mut Manager,
    bus: &Bus,
    what: &str,
    member: &str,
    handler: BusMatchHandler<Manager>,
) -> Result {
    let l = BUS_SYSTEMD_MGR;
    let (path, interface) = if member == "PropertiesChanged" {
        (None, "org.freedesktop.DBus.Properties")
    } else {
        (Some(l.path), l.interface)
    };
    bus_match_signal_async_floating(
        m,
        bus,
        Some(l.destination),
        path,
        Some(interface),
        Some(member),
        handler,
    )
    .map_err(|e| log_error_errno!(e, "Failed to {what} match for {member}"))
}

fn manager_connect_bus(m: &mut Manager) -> Result {
    let system_bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
    bus_attach_event(m, &system_bus, 0)
        .and_then(|()| bus_set_exit_on_disconnect(m, &system_bus))
        .map_err(|e| log_error_errno!(e, "Failed to attach system bus to event loop"))?;
    m.system_bus = Some(system_bus.clone());

    let bus = if m.runtime_scope == RuntimeScope::System {
        system_bus
    } else {
        let bus =
            Bus::open_user().map_err(|e| log_error_errno!(e, "Failed to connect to user bus"))?;
        bus_attach_event(m, &bus, 0)
            .and_then(|()| bus_set_exit_on_disconnect(m, &bus))
            .map_err(|e| log_error_errno!(e, "Failed to attach user bus to event loop"))?;
        bus
    };
    m.api_bus = Some(bus.clone());

    let objects = m.daemon.bus_event.objects.clone();
    bus_add_implementation(&objects, &MANAGER_OBJECT, &Object::Manager)?;

    match_signal(m, &bus, "add", "JobRemoved", Rc::new(match_job_removed))?;
    match_signal(
        m,
        &bus,
        "request",
        "UnitRemoved",
        Rc::new(match_unit_removed),
    )?;
    match_signal(
        m,
        &bus,
        "request",
        "PropertiesChanged",
        Rc::new(match_properties_changed),
    )?;
    match_signal(m, &bus, "request", "Reloading", Rc::new(match_reloading))?;

    let l = BUS_SYSTEMD_MGR;
    bus.call_method_async(
        Some(l.destination),
        l.path,
        Some(l.interface),
        "Subscribe",
        &(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to enable subscription"))?;

    bus_add_implementation(&objects, &LOG_CONTROL, &Object::Manager)?;

    bus_request_name_async(m, &bus, "org.freedesktop.machine1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))
}

fn manager_startup(m: &mut Manager) -> Result {
    manager_connect_bus(m)?;
    manager_varlink_init(m)?;

    let _ = manager_enumerate_machines(m);

    // Those that are gone before the others are started.
    manager_gc(m, false);

    for id in m.machine_ids() {
        if m.machine_mut(id).is_some() {
            let _ = machine_start(m, id, None);
        }
    }
    Ok(())
}

fn check_idle(m: &mut Manager) -> bool {
    let connections = |s: &Option<AttachedServer<Manager>>| {
        s.as_ref().map_or(0, |s| s.server.current_connections())
    };
    m.operations.is_empty()
        && connections(&m.varlink_userdb_server) == 0
        && connections(&m.varlink_machine_server) == 0
        && m.daemon.bus_event.polkit_registry.is_empty()
        && m.machines.is_empty()
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-machined"],
    "Manage registrations of local VMs and containers.",
    &["systemd-machined.service(8)"],
    OPTION_GROUPS_BUS_SCOPE,
)];
static CLI: Cli<()> = service_cli(ITEMS);
static BUS_OBJECTS: [BusObjectImplementation<Manager, Object>; 2] =
    [MANAGER_OBJECT, log_control_object()];

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    log_set_facility(libc::LOG_AUTH);
    log_setup();

    let mut scope = RuntimeScope::System;
    if !service_parse_argv(&CLI, &BUS_OBJECTS, Some(&mut scope), argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };

    // People watch it with inotify, and take its existence for a sign that machined is available.
    if scope == RuntimeScope::System {
        let _ = mkdir_label("/run/systemd/machines", 0o755);
    }

    let mut m =
        manager_new(scope).map_err(|e| log_error_errno!(e, "Failed to allocate manager object"))?;
    let r = (|| {
        manager_startup(&mut m)
            .map_err(|e| log_error_errno!(e, "Failed to fully start up daemon"))?;
        if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
            log_warning_errno!(e, "Failed to send readiness notification, ignoring");
        }
        let bus = m.api_bus();
        bus_event_loop_with_idle(
            &mut m,
            &bus,
            "org.freedesktop.machine1",
            DEFAULT_EXIT_USEC,
            check_idle,
        )
        .map_err(|e| log_error_errno!(e, "Failed to run main loop"))
    })();
    manager_free(m);
    r.map(|_| 0)
}
