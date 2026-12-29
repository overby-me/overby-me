// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-varlink.c`: how udevadm and others control udevd.

use std::os::fd::OwnedFd;

use sd_basic::fs_util::symlink_idempotent;
use sd_basic::string_util::yes_no;
use sd_basic::time::Usec;
use sd_basic::{Result, log_debug, log_error_errno, log_warning_errno};
use sd_daemon_shared::{AttachedServer, VarlinkLink};
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping,
};
use sd_varlink::interfaces::varlink_io_systemd_udev::VL_INTERFACE_IO_SYSTEMD_UDEV;
use sd_varlink::json::{self, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags, Varlink, dispatch_table};

use crate::udev_config::{
    manager_set_children_max, manager_set_environment, manager_set_log_level, manager_set_trace,
};
use crate::udev_manager::{
    EVENT_PRIORITY_VARLINK, Manager, manager_exit, manager_reload,
    manager_reset_kill_workers_timer, manager_revert,
};

const UDEV_VARLINK_ADDRESS: &str = "/run/udev/io.systemd.Udev";

type Link = VarlinkLink<Manager>;

/// udevd does not use polkit, but the interface allows the field.
static POLKIT_ONLY: &[DispatchField<()>] =
    dispatch_table! { (); "allowInteractiveAuthentication", VariantType::Boolean; };

/// The parameters of all methods.
#[derive(Default)]
struct Parameters {
    level: i32,
    enable: bool,
    number: u32,
    assignments: Vec<String>,
}

fn vl_method_reload(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    link.dispatch(parameters, POLKIT_ONLY, &mut ())?;
    log_debug!("Received io.systemd.service.Reload()");
    manager_reload(m, true);
    link.reply(())
}

fn vl_method_set_log_level(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "level", _, json::dispatch_log_level, level, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let level = p.level;
    log_debug!("Received io.systemd.service.SetLogLevel({level})");
    manager_set_log_level(m, level);
    link.reply(())
}

fn vl_method_set_trace(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    static TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "enable", VariantType::Boolean, json::dispatch_bool, enable, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let enable = p.enable;
    log_debug!("Received io.systemd.service.SetTrace({})", yes_no(enable));
    manager_set_trace(m, enable);
    link.reply(())
}

fn vl_method_set_children_max(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "number", _, json::dispatch_uint32, number, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let n = p.number;
    log_debug!("Received io.systemd.Udev.SetChildrenMax({n})");
    manager_set_children_max(m, n);
    link.reply(())
}

fn vl_method_set_environment(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "assignments", VariantType::Array, json::dispatch_strv_environment, assignments, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    log_debug!("Received io.systemd.Udev.SetEnvironment()");
    manager_set_environment(m, &p.assignments);
    link.reply(())
}

fn vl_method_revert(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    link.dispatch_empty(parameters)?;
    log_debug!("Received io.systemd.Udev.Revert()");
    manager_revert(m);
    link.reply(())
}

fn start_stop_exec_queue(m: &mut Manager, link: &Link, parameters: &Value, stop: bool) -> Result {
    link.dispatch_empty(parameters)?;
    log_debug!(
        "Received io.systemd.Udev.{}ExecQueue()",
        if stop { "Stop" } else { "Start" }
    );
    m.stop_exec_queue = stop;
    // The queue may stand still for a while, and the workers are not needed then. Starting it again turns the timer off.
    if stop {
        let _ = manager_reset_kill_workers_timer(m);
    }
    link.reply(())
}

fn vl_method_exit(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    link.dispatch_empty(parameters)?;
    log_debug!("Received io.systemd.udev.Exit()");
    // This closes all connections, so the reply comes first.
    let r = link.reply(());
    let _ = link.flush();
    manager_exit(m);
    r
}

pub(crate) fn manager_start_varlink_server(manager: &mut Manager, fd: Option<OwnedFd>) -> Result {
    let v = varlink_server_new(ServerFlags::ROOT_ONLY);
    match fd {
        None => v.listen_address(UDEV_VARLINK_ADDRESS, 0o644),
        Some(fd) => v.listen_fd(fd),
    }
    .map_err(|e| log_error_errno!(e, "Failed to bind to Varlink socket"))?;

    // The name of the old control socket tells udevadm settle, sd-device, libudev and many other programs that udevd
    // is running. PID 1 creates it as well, but there may be none of ours.
    if let Err(e) = symlink_idempotent(UDEV_VARLINK_ADDRESS, "/run/udev/control", false) {
        log_warning_errno!(
            e,
            "Failed to create symlink /run/udev/control to {UDEV_VARLINK_ADDRESS}, ignoring"
        );
    }

    v.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
        &VL_INTERFACE_IO_SYSTEMD_UDEV,
    ])
    .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;

    let bind = || -> Result {
        v.bind_method("io.systemd.service.Ping", varlink_method_ping)?;
        v.bind_method("io.systemd.service.Reload", vl_method_reload)?;
        v.bind_method("io.systemd.service.SetLogLevel", vl_method_set_log_level)?;
        v.bind_method(
            "io.systemd.service.GetLogLevel",
            varlink_method_get_log_level,
        )?;
        v.bind_method(
            "io.systemd.service.GetEnvironment",
            varlink_method_get_environment,
        )?;
        v.bind_method("io.systemd.Udev.SetTrace", vl_method_set_trace)?;
        v.bind_method("io.systemd.Udev.SetChildrenMax", vl_method_set_children_max)?;
        v.bind_method("io.systemd.Udev.SetEnvironment", vl_method_set_environment)?;
        v.bind_method("io.systemd.Udev.Revert", vl_method_revert)?;
        v.bind_method("io.systemd.Udev.StartExecQueue", |m, l, p, _| {
            start_stop_exec_queue(m, l, p, false)
        })?;
        v.bind_method("io.systemd.Udev.StopExecQueue", |m, l, p, _| {
            start_stop_exec_queue(m, l, p, true)
        })?;
        v.bind_method("io.systemd.Udev.Exit", vl_method_exit)
    };
    bind().map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;

    // After inotify and uevents: a reply to Ping says that all of those so far are processed, including the ones we
    // caused because a device was closed.
    let mut server = AttachedServer::new(v, EVENT_PRIORITY_VARLINK, None);
    server
        .watch_sockets(&mut manager.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach Varlink connection to event loop"))?;
    manager.varlink_server = Some(server);
    Ok(())
}

pub fn udev_varlink_connect(timeout: Usec) -> Result<Varlink> {
    let mut link = Varlink::connect_address(UDEV_VARLINK_ADDRESS)?;
    link.set_description("udev");
    link.set_relative_timeout(timeout);
    Ok(link)
}
