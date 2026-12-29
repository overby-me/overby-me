//! systemd-importd: `src/import/importd.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod importd_dbus;
mod importd_transfer;
mod importd_varlink;

use std::ffi::OsString;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use indexmap::IndexMap;
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::env_util::getenv_bool;
use sd_basic::percent_util::parse_percent;
use sd_basic::pidref::pidref_equal;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::string_util::{find_line_startswith, truncate_nl};
use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning, log_warning_errno,
};
use sd_bus::Bus;
use sd_bus::bus_util::bus_open_system_watch_bind_with_description;
use sd_daemon_shared::bus_event::{bus_attach_event, bus_request_name_async};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::daemon::{bus_event_loop_with_idle, set_signal_exit};
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS_SCOPE, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{AttachedServer, Daemon, application};
use sd_event::PRIORITY_NORMAL;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::notify_recv::{notify_recv, notify_socket_prepare};
use sd_shared::verbs::{Cli, Item};

use crate::importd_dbus::MANAGER_OBJECT;
use crate::importd_transfer::{Transfer, TransferType, transfer_free};
use crate::importd_varlink::manager_connect_varlink;

const DEFAULT_EXIT_USEC: Usec = 30 * USEC_PER_SEC;

/// What the objects on the bus stand for.
#[derive(Clone, Copy, Debug)]
pub enum Object {
    Manager,
    Transfer(u32),
}

pub type Link = sd_daemon_shared::VarlinkLink<Manager>;

pub struct Manager {
    pub daemon: Daemon<Manager>,
    /// Where we offer our services.
    api_bus: Option<Bus>,
    /// Where polkit is.
    pub system_bus: Option<Bus>,
    varlink_server: Option<AttachedServer<Manager>>,

    pub current_transfer_id: u32,
    pub transfers: IndexMap<u32, Transfer>,

    notify_socket: OwnedFd,
    pub notify_socket_path: String,

    pub use_btrfs_subvol: bool,
    pub use_btrfs_quota: bool,

    pub runtime_scope: RuntimeScope,
}

application!(Manager, daemon, Object = Object);

impl Manager {
    /// A handle to it. There is one from the start on.
    pub fn api_bus(&self) -> Result<Bus> {
        self.api_bus.clone().ok_or(Errno::ENOTCONN)
    }

    /// `manager_find()`
    pub fn has_transfer(&self, kind: TransferType, remote: &str) -> bool {
        self.transfers
            .values()
            .any(|t| t.kind == kind && t.remote.as_deref() == Some(remote))
    }
}

fn manager_on_notify(m: &mut Manager) -> Result {
    let (buf, pidref) = match notify_recv(&m.notify_socket) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };
    let api_bus = m.api_bus()?;
    let Some(t) = m
        .transfers
        .values_mut()
        .find(|t| pidref_equal(&pidref, t.pidref()))
    else {
        log_warning!("Got notification datagram from unexpected peer, ignoring.");
        return Ok(());
    };
    let Some(p) = find_line_startswith(&buf, "X_IMPORT_PROGRESS=").map(truncate_nl) else {
        return Ok(());
    };
    let Ok(percent) = parse_percent(p) else {
        log_warning!("Got invalid percent value '{p}', ignoring.");
        return Ok(());
    };
    t.progress_percent = Some(percent as u32);
    log_debug!("Got percentage from client: {percent}%");
    t.send_progress_update(&api_bus);
    Ok(())
}

fn manager_new(scope: RuntimeScope) -> Result<Manager> {
    let daemon = Daemon::new()?;
    let (notify_socket, notify_socket_path) = notify_socket_prepare()?;
    let mut m = Manager {
        daemon,
        api_bus: None,
        system_bus: None,
        varlink_server: None,
        current_transfer_id: 0,
        transfers: IndexMap::new(),
        notify_socket,
        notify_socket_path,
        use_btrfs_subvol: true,
        use_btrfs_quota: true,
        runtime_scope: scope,
    };
    set_signal_exit(&mut m)?;
    add_sigrtmin18(&mut m.daemon.event)?;
    if let Err(e) = add_memory_pressure(&mut m.daemon.event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
    m.daemon.set_watchdog();

    let fd = m.notify_socket.as_raw_fd();
    let on_notify = Rc::new(|m: &mut Manager, _, _| manager_on_notify(m));
    let source = m.daemon.event.add_io(fd, libc::EPOLLIN as u32, on_notify)?;
    // Before the end of the child is noticed.
    m.daemon.event.set_priority(source, PRIORITY_NORMAL - 1)?;
    Ok(m)
}

/// `manager_unref()`
fn manager_free(mut m: Manager) {
    for id in m.transfers.keys().copied().collect::<Vec<_>>() {
        transfer_free(&mut m, id);
    }
    if let Some(s) = m.varlink_server.take() {
        s.free(&mut m);
    }
}

static LOG_CONTROL: BusObjectImplementation<Manager, Object> = log_control_object();

fn manager_connect_bus(m: &mut Manager) -> Result {
    let system_bus = bus_open_system_watch_bind_with_description(None)
        .map_err(|e| log_error_errno!(e, "Failed to get system bus connection"))?;
    bus_attach_event(m, &system_bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach system bus to event loop"))?;
    m.system_bus = Some(system_bus.clone());

    let bus = if m.runtime_scope == RuntimeScope::System {
        system_bus
    } else {
        let bus = Bus::open_user()
            .map_err(|e| log_error_errno!(e, "Failed to get user bus connection"))?;
        bus_attach_event(m, &bus, 0)
            .map_err(|e| log_error_errno!(e, "Failed to attach user bus to event loop"))?;
        bus
    };
    m.api_bus = Some(bus.clone());

    let objects = m.daemon.bus_event.objects.clone();
    bus_add_implementation(&objects, &MANAGER_OBJECT, &Object::Manager)?;
    bus_add_implementation(&objects, &LOG_CONTROL, &Object::Manager)?;

    bus_request_name_async(m, &bus, "org.freedesktop.import1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))
}

fn manager_check_idle(m: &mut Manager) -> bool {
    m.transfers.is_empty()
        && m.daemon.bus_event.polkit_registry.is_empty()
        && m.varlink_server
            .as_ref()
            .is_none_or(|s| s.server.current_connections() == 0)
}

/// The same low-level settings that systemd-import and systemd-pull have.
fn manager_parse_env(m: &mut Manager) {
    let parse = |name: &str, target: &mut bool| match getenv_bool(name) {
        Ok(b) => *target = b,
        Err(Errno::ENXIO) => {}
        Err(e) => drop(log_warning_errno!(e, "Failed to parse ${name}")),
    };
    parse("SYSTEMD_IMPORT_BTRFS_SUBVOL", &mut m.use_btrfs_subvol);
    parse("SYSTEMD_IMPORT_BTRFS_QUOTA", &mut m.use_btrfs_quota);
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-importd"],
    "Import and export VM and container images.",
    &["systemd-importd.service(8)"],
    OPTION_GROUPS_BUS_SCOPE,
)];
static CLI: Cli<()> = service_cli(ITEMS);
static BUS_OBJECTS: [BusObjectImplementation<Manager, Object>; 2] =
    [MANAGER_OBJECT, log_control_object()];

fn manager_run(m: &mut Manager) -> Result {
    manager_parse_env(m);
    manager_connect_bus(m)?;
    m.varlink_server = Some(manager_connect_varlink(m)?);

    if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }

    let bus = m.api_bus()?;
    bus_event_loop_with_idle(
        m,
        &bus,
        "org.freedesktop.import1",
        DEFAULT_EXIT_USEC,
        manager_check_idle,
    )
    .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut scope = RuntimeScope::System;
    if !service_parse_argv(&CLI, &BUS_OBJECTS, Some(&mut scope), argv)? {
        return Ok(0);
    }

    // SAFETY: takes no pointers.
    unsafe { libc::umask(0o022) };

    let mut m =
        manager_new(scope).map_err(|e| log_error_errno!(e, "Failed to allocate manager object"))?;
    let r = manager_run(&mut m);
    manager_free(m);
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
