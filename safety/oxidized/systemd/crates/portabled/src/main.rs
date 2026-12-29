//! systemd-portabled: src/portable/portabled.c

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcryptsetup.so.12", "libselinux.so.1";
    suggested: "libcrypto.so.4";
}

mod portable;
mod portabled_bus;
mod portabled_image;
mod portabled_image_bus;
mod portabled_operation;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::process::ExitCode;
use std::rc::Rc;

use sd_basic::constants::DEFAULT_EXIT_USEC;
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::{Result, log_debug_errno, log_error_errno, log_warning_errno};
use sd_bus::Bus;
use sd_daemon_shared::bus_event::{bus_attach_event, bus_request_name_async};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::daemon::{
    bus_event_loop_with_idle, bus_set_exit_on_disconnect, set_signal_exit,
};
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS_SCOPE, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{Daemon, application};
use sd_event::SourceId;
use sd_machine_shared::discover_image::Image;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};

use portabled_operation::Operation;

/// Shared between the cache and the method calls that are about the image.
type CachedImage = Rc<RefCell<Image>>;

/// What is at a path on the bus, `None` being the manager.
type Object = Option<CachedImage>;

struct Manager {
    daemon: Daemon<Manager>,
    runtime_scope: RuntimeScope,
    /// By path, and also by name for those that are found by it.
    image_cache: HashMap<String, CachedImage>,
    image_cache_defer_event: Option<SourceId>,
    operations: Vec<Operation>,
}

application!(Manager, daemon, Object = Object);

fn manager_new(scope: RuntimeScope) -> Result<Manager> {
    // Without one, i.e. outside of a session, a user has nowhere to attach images to.
    runtime_directory_generic(scope, "portables")?;

    let mut m = Manager {
        daemon: Daemon::new()?,
        runtime_scope: scope,
        image_cache: HashMap::new(),
        image_cache_defer_event: None,
        operations: Vec::new(),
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
    Ok(m)
}

static BUS_OBJECTS: [BusObjectImplementation<Manager, Object>; 2] =
    [portabled_bus::MANAGER_OBJECT, log_control_object()];

fn manager_connect_bus(m: &mut Manager) -> Result<Bus> {
    let bus = match m.runtime_scope {
        RuntimeScope::User => {
            Bus::open_user().map_err(|e| log_error_errno!(e, "Failed to connect to user bus"))
        }
        _ => Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus")),
    }?;
    bus_attach_event(m, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach user bus to event loop"))?;
    let objects = m.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &None))?;
    bus_request_name_async(m, &bus, "org.freedesktop.portable1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;
    let _ = bus_set_exit_on_disconnect(m, &bus);
    Ok(bus)
}

fn check_idle(m: &mut Manager) -> bool {
    m.operations.is_empty() && m.daemon.bus_event.polkit_registry.is_empty()
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-portabled"],
    "Manage registrations of portable images.",
    &["systemd-portabled.service(8)"],
    OPTION_GROUPS_BUS_SCOPE,
)];
static CLI: Cli<()> = service_cli(ITEMS);

fn run(argv: Vec<OsString>) -> Result<i32> {
    let mut scope = RuntimeScope::System;
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, Some(&mut scope), argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };

    let mut m =
        manager_new(scope).map_err(|e| log_error_errno!(e, "Failed to allocate manager object"))?;
    let bus = manager_connect_bus(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to fully start up daemon"))?;

    if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
    bus_event_loop_with_idle(
        &mut m,
        &bus,
        "org.freedesktop.portable1",
        DEFAULT_EXIT_USEC,
        check_idle,
    )
    .map_err(|e| log_error_errno!(e, "Failed to run main loop"))?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
