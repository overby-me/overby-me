//! `src/sysupdate/sysupdated.c`: systemd-sysupdated, which runs systemd-sysupdate for unprivileged clients on the bus.

mod job;
mod manager;
mod target;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::rc::Rc;

use indexmap::IndexMap;

use sd_basic::constants::DEFAULT_EXIT_USEC;
use sd_basic::{Result, log_debug, log_error_errno};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::daemon::bus_event_loop_with_idle;
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{Daemon, application};
use sd_shared::main_func::log_setup;
use sd_shared::verbs::{Cli, Item};

use job::Job;
use target::Target;

const BUS_NAME: &str = "org.freedesktop.sysupdate1";

/// What is at a path on the bus.
#[derive(Clone)]
enum Object {
    Manager,
    Job(u64),
    Target(Rc<Target>),
}

struct Manager {
    daemon: Daemon<Manager>,
    /// By ID. Empty until somebody asks for them, and again when there are no jobs any more.
    targets: IndexMap<String, Rc<Target>>,
    last_job_id: u64,
    jobs: BTreeMap<u64, Job>,
    notify_fd: OwnedFd,
    notify_socket_path: String,
}

application!(Manager, daemon, Object = Object);

static BUS_OBJECTS: [BusObjectImplementation<Manager, Object>; 2] =
    [manager::MANAGER_OBJECT, log_control_object()];

fn manager_check_idle(m: &mut Manager) {
    if m.jobs.is_empty() {
        m.targets.clear();
        log_debug!("Cleared target cache");
    }
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-sysupdated"],
    "Manage system updates.",
    &["systemd-sysupdated.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: the call has no pointers, and cannot fail.
    unsafe { libc::umask(0o022) };

    let (mut m, bus) = manager::manager_new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate manager object"))?;
    manager::manager_add_bus_objects(&mut m, &bus)
        .map_err(|e| log_error_errno!(e, "Failed to add bus objects"))?;
    bus_event_loop_with_idle(&mut m, &bus, BUS_NAME, DEFAULT_EXIT_USEC, |m| {
        m.jobs.is_empty()
    })
    .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(0)
}
