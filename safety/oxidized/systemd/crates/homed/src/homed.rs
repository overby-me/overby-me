//! `src/home/homed.c`

use std::ffi::OsString;

use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::{Result, log_error_errno};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_shared::main_func::log_setup;
use sd_shared::verbs::{Cli, Item};

use crate::homed_manager::{Manager, Object, manager_free, manager_new, manager_startup};
use crate::homed_manager_bus::MANAGER_OBJECT;

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-homed"],
    "Create, remove, change or inspect home areas.",
    &["systemd-homed.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);
static BUS_OBJECTS: [BusObjectImplementation<Manager, Object>; 2] =
    [MANAGER_OBJECT, log_control_object()];

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };

    let mut m = manager_new().map_err(|e| log_error_errno!(e, "Could not create manager"))?;
    let r = manager_startup(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to start up daemon"))
        .and_then(|()| {
            let _notify_stop = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
            event_loop(&mut m).map_err(|e| log_error_errno!(e, "Event loop failed"))
        });
    manager_free(m);
    r.map(|_| 0)
}
