//! `src/core/varlink.c`: the Varlink sockets of the manager, and the reports to systemd-oomd.

use sd_basic::errno::errno_is_disconnect;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fdset::FdSet;
use sd_basic::path_util::path_join;
use sd_basic::serialize::deserialize_fd;
use sd_basic::uid_classification::{DYNAMIC_UID_MAX, DYNAMIC_UID_MIN};
use sd_basic::unit_def::{ExecDirectoryType, UnitType};
use sd_basic::xattr_util::xsetxattr;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning_errno,
    time::USEC_INFINITY,
};
use sd_varlink::interfaces::varlink_io_systemd_job::VL_INTERFACE_IO_SYSTEMD_JOB;
use sd_varlink::interfaces::varlink_io_systemd_managed_oom::VL_INTERFACE_IO_SYSTEMD_MANAGED_OOM;
use sd_varlink::interfaces::varlink_io_systemd_manager::VL_INTERFACE_IO_SYSTEMD_MANAGER;
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_ping,
};
use sd_varlink::interfaces::varlink_io_systemd_unit::VL_INTERFACE_IO_SYSTEMD_UNIT;
use sd_varlink::interfaces::varlink_io_systemd_user_database::VL_INTERFACE_IO_SYSTEMD_USER_DATABASE;
use sd_varlink::json::{Builder, Value};
use sd_varlink::varlink_util::{varlink_get_peer_pidref, varlink_server_new};
use sd_varlink::{
    ERROR_PERMISSION_DENIED, MethodFlags, SERVER_MODE_MKDIR_0755, ServerFlags, Varlink,
};

use crate::cgroup::{ManagedOomMode, manager_get_unit_by_pidref};
use crate::manager::{EVENT_PRIORITY_IPC, Manager};
use crate::unit::{UnitIdx, unit_active_state, unit_type_vtable, unit_vtable};
use crate::varlink_dynamic_user::{
    vl_method_get_group_record, vl_method_get_memberships, vl_method_get_user_record,
};
pub use crate::varlink_event::VarlinkLink;
use crate::varlink_event::{AttachedClient, AttachedServer, VarlinkServer};
use crate::varlink_job::{vl_method_cancel_job, vl_method_clear_all_jobs, vl_method_list_jobs};
use crate::varlink_manager::{
    vl_method_describe_manager, vl_method_enqueue_marked_jobs_manager, vl_method_halt,
    vl_method_kexec, vl_method_poweroff, vl_method_reboot, vl_method_reexecute_manager,
    vl_method_reload_manager, vl_method_soft_reboot,
};
use crate::varlink_metrics::{vl_method_describe_metrics, vl_method_list_metrics};
use crate::varlink_unit::{
    vl_method_list_units, vl_method_set_unit_properties, vl_method_start_transient_unit,
};

const VARLINK_PATH_MANAGED_OOM_SYSTEM: &str = "/run/systemd/io.systemd.ManagedOOM";
const VARLINK_PATH_MANAGED_OOM_USER: &str = "/run/systemd/oom/io.systemd.ManagedOOM";
const VARLINK_PATH_DYNAMIC_USER: &str = "/run/systemd/userdb/io.systemd.DynamicUser";

const MANAGED_OOM_MODE_PROPERTIES: [&str; 3] =
    ["ManagedOOMSwap", "ManagedOOMMemoryPressure", "OOMRules"];

#[derive(Default)]
pub struct VarlinkState {
    pub server: Option<AttachedServer>,
    pub metrics_server: Option<AttachedServer>,
    /// The subscription of systemd-oomd, in the system manager.
    pub managed_oom_link: Option<VarlinkLink>,
    /// Our connection to systemd-oomd, in the user manager.
    pub managed_oom_client: Option<AttachedClient>,
    /// The request to answer once the reload is done.
    pub pending_reload_message: Option<VarlinkLink>,
}

fn build_managed_oom_json_array_element(m: &Manager, u: UnitIdx, property: &str) -> Result<Value> {
    if !unit_vtable(m, u).can_set_managed_oom {
        return Err(Errno::EOPNOTSUPP);
    }
    let c = m[u].cgroup_context.as_deref().ok_or(Errno::EINVAL)?;
    let crt = m[u].cgroup_runtime.as_deref().ok_or(Errno::EINVAL)?;

    let (mut use_limit, mut use_duration, mut use_rules) = (false, false, false);
    let mode = if unit_active_state(m, u).is_inactive_or_failed() {
        // Such a unit has no valid cgroup, and systemd-oomd has to forget about it.
        ManagedOomMode::Auto
    } else {
        match property {
            "ManagedOOMSwap" => c.moom_swap,
            "ManagedOOMMemoryPressure" => {
                use_limit = c.moom_mem_pressure_limit > 0;
                use_duration = c.moom_mem_pressure_duration_usec != USEC_INFINITY;
                c.moom_mem_pressure
            }
            "OOMRules" if c.moom_rules.is_empty() => ManagedOomMode::Auto,
            "OOMRules" => {
                use_rules = true;
                ManagedOomMode::Kill
            }
            _ => return Err(Errno::EINVAL),
        }
    };

    let mut b = Builder::new()
        .enumeration("mode", mode.as_str())
        .string("path", crt.cgroup_path.as_deref())
        .string("property", property)
        .pair_condition(use_limit, "limit", c.moom_mem_pressure_limit)
        .pair_condition(use_duration, "duration", c.moom_mem_pressure_duration_usec);
    if use_rules {
        b = b.strv("rules", &c.moom_rules);
    }
    Ok(b.build())
}

/// Only what is enabled, unlike in later updates.
fn build_managed_oom_cgroups(m: &Manager) -> Result<Vec<Value>> {
    let mut arr = Vec::new();
    for t in UnitType::ALL {
        if !unit_type_vtable(*t).can_set_managed_oom {
            continue;
        }
        // The newest first, as in upstream's list.
        for &u in m.units_by_type[*t as usize].iter().rev() {
            if unit_active_state(m, u).is_inactive_or_failed() {
                continue;
            }
            let Some(c) = m[u].cgroup_context.as_deref() else {
                continue;
            };
            if m[u]
                .cgroup_runtime
                .as_deref()
                .is_none_or(|crt| crt.cgroup_path.is_none())
            {
                continue;
            }
            for property in MANAGED_OOM_MODE_PROPERTIES {
                let enabled = match property {
                    "ManagedOOMSwap" => c.moom_swap == ManagedOomMode::Kill,
                    "ManagedOOMMemoryPressure" => c.moom_mem_pressure == ManagedOomMode::Kill,
                    _ => !c.moom_rules.is_empty(),
                };
                if enabled {
                    arr.push(build_managed_oom_json_array_element(m, u, property)?);
                }
            }
        }
    }
    Ok(arr)
}

fn managed_oom_report(m: &mut Manager, cgroups: Vec<Value>) -> Result {
    let client = m
        .varlink
        .managed_oom_client
        .as_mut()
        .ok_or(Errno::ENOTCONN)?;
    client.varlink.send(
        "io.systemd.oom.ReportManagedOOMCGroups",
        Builder::new().pair("cgroups", cgroups),
    )
}

fn manager_varlink_send_managed_oom_initial(m: &mut Manager) -> Result {
    if !m.is_user() || m.is_test_run() {
        return Ok(());
    }
    let cgroups = build_managed_oom_cgroups(m)?;
    if cgroups.is_empty() {
        return Ok(());
    }
    managed_oom_report(m, cgroups)
}

/// The connection to systemd-oomd was closed, likely because it restarts.
fn managed_oom_vl_disconnected(m: &mut Manager, error_id: &str) {
    log_debug!("varlink systemd-oomd client error: {error_id}");
    log_debug!("Reconnecting to {VARLINK_PATH_MANAGED_OOM_USER}");
    // Logs its failures.
    let _ = manager_varlink_managed_oom_connect(m);
}

/// Returns whether there is a connection.
fn manager_varlink_managed_oom_connect(m: &mut Manager) -> Result<bool> {
    if m.varlink.managed_oom_client.is_some() {
        return Ok(true);
    }
    if !m.is_user() {
        return Err(Errno::EINVAL);
    }
    if m.is_test_run() {
        return Ok(false);
    }

    let varlink = match Varlink::connect_address(VARLINK_PATH_MANAGED_OOM_USER) {
        Ok(varlink) => varlink,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) if errno_is_disconnect(e) => {
            log_debug_errno!(
                e,
                "systemd-oomd varlink socket isn't available, skipping user manager varlink setup"
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to connect to '{VARLINK_PATH_MANAGED_OOM_USER}'"
            ));
        }
    };
    AttachedClient::attach(
        m,
        varlink,
        EVENT_PRIORITY_IPC,
        |m| &mut m.varlink.managed_oom_client,
        managed_oom_vl_disconnected,
    )
    .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;

    let _ = manager_varlink_send_managed_oom_initial(m);
    Ok(true)
}

pub fn manager_varlink_send_managed_oom_update(m: &mut Manager, u: UnitIdx) -> Result {
    if !unit_vtable(m, u).can_set_managed_oom || m.is_test_run() {
        return Ok(());
    }
    if m[u]
        .cgroup_runtime
        .as_deref()
        .is_none_or(|crt| crt.cgroup_path.is_none())
    {
        return Ok(());
    }

    // It is systemd-oomd that connects to the system manager, but the user manager that connects to
    // systemd-oomd.
    if m.is_system() {
        if m.varlink.managed_oom_link.is_none() {
            return Ok(());
        }
    } else if !manager_varlink_managed_oom_connect(m)? {
        return Ok(());
    }

    let cgroups = MANAGED_OOM_MODE_PROPERTIES
        .iter()
        .map(|property| build_managed_oom_json_array_element(m, u, property))
        .collect::<Result<Vec<_>>>()?;
    match &m.varlink.managed_oom_link {
        Some(link) if m.is_system() => link.notify(Builder::new().pair("cgroups", cgroups)),
        _ => managed_oom_report(m, cgroups),
    }
}

fn vl_method_subscribe_managed_oom_cgroups(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    let (pidref, _) = varlink_get_peer_pidref(link)?;

    // A deterrent rather than security: finding out about the user of systemd-oomd would block.
    if manager_get_unit_by_pidref(m, &pidref).is_none_or(|u| m[u].id != "systemd-oomd.service") {
        return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
    }
    link.dispatch_empty(parameters)?;

    let more = flags.contains(MethodFlags::MORE);
    if more && m.varlink.managed_oom_link.is_some() {
        return link.error("io.systemd.ManagedOOM.SubscriptionTaken", Value::NULL);
    }

    let v = Builder::new().pair("cgroups", build_managed_oom_cgroups(m)?);
    if !more {
        return link.reply(v);
    }
    m.varlink.managed_oom_link = Some(link.clone());
    link.notify(v)
}

/// Forgets about a client that is gone. It can have subscribed to one job and one unit at most.
fn vl_disconnect(m: &mut Manager, link: &VarlinkLink) {
    if m.varlink.managed_oom_link.as_ref() == Some(link) {
        m.varlink.managed_oom_link = None;
    }
    if let Some(j) = m
        .jobs
        .values()
        .copied()
        .find(|j| m[*j].varlink.as_ref() == Some(link))
    {
        m[j].varlink = None;
    }
    if let Some(u) = m
        .units
        .values()
        .copied()
        .find(|u| m[*u].varlink_unit_change.as_ref() == Some(link))
    {
        m[u].varlink_unit_change = None;
    }
}

/// Returns false if there is one already.
pub fn manager_setup_varlink_server(m: &mut Manager) -> Result<bool> {
    if m.varlink.server.is_some() {
        return Ok(false);
    }

    // Clients can pass standard input and output to io.systemd.Unit.StartTransient().
    let mut flags = ServerFlags::INHERIT_USERDATA | ServerFlags::ALLOW_FD_PASSING_INPUT;
    if m.is_system() {
        flags |= ServerFlags::ACCOUNT_UID;
    }
    let s: VarlinkServer = varlink_server_new(flags);
    s.set_description("varlink-api");

    s.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_JOB,
        &VL_INTERFACE_IO_SYSTEMD_MANAGER,
        &VL_INTERFACE_IO_SYSTEMD_UNIT,
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
    ])
    .map_err(|e| log_debug_errno!(e, "Failed to add interfaces to varlink server"))?;
    s.bind_method_many(&[
        ("io.systemd.Job.List", vl_method_list_jobs),
        ("io.systemd.Job.Cancel", vl_method_cancel_job),
        ("io.systemd.Job.ClearAll", vl_method_clear_all_jobs),
        ("io.systemd.Manager.Describe", vl_method_describe_manager),
        ("io.systemd.Manager.Reexecute", vl_method_reexecute_manager),
        ("io.systemd.Manager.Reload", vl_method_reload_manager),
        (
            "io.systemd.Manager.EnqueueMarkedJobs",
            vl_method_enqueue_marked_jobs_manager,
        ),
        ("io.systemd.Manager.PowerOff", vl_method_poweroff),
        ("io.systemd.Manager.Reboot", vl_method_reboot),
        ("io.systemd.Manager.Halt", vl_method_halt),
        ("io.systemd.Manager.KExec", vl_method_kexec),
        ("io.systemd.Manager.SoftReboot", vl_method_soft_reboot),
        ("io.systemd.Unit.List", vl_method_list_units),
        (
            "io.systemd.Unit.SetProperties",
            vl_method_set_unit_properties,
        ),
        (
            "io.systemd.Unit.StartTransient",
            vl_method_start_transient_unit,
        ),
        ("io.systemd.service.Ping", varlink_method_ping),
        (
            "io.systemd.service.GetEnvironment",
            varlink_method_get_environment,
        ),
    ])
    .map_err(|e| log_debug_errno!(e, "Failed to register varlink methods"))?;

    if m.is_system() {
        s.add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_USER_DATABASE,
            &VL_INTERFACE_IO_SYSTEMD_MANAGED_OOM,
        ])
        .map_err(|e| log_debug_errno!(e, "Failed to add interfaces to varlink server"))?;
        s.bind_method_many(&[
            (
                "io.systemd.UserDatabase.GetUserRecord",
                vl_method_get_user_record,
            ),
            (
                "io.systemd.UserDatabase.GetGroupRecord",
                vl_method_get_group_record,
            ),
            (
                "io.systemd.UserDatabase.GetMemberships",
                vl_method_get_memberships,
            ),
            (
                "io.systemd.ManagedOOM.SubscribeManagedOOMCGroups",
                vl_method_subscribe_managed_oom_cgroups,
            ),
        ])
        .map_err(|e| log_debug_errno!(e, "Failed to register varlink methods"))?;
    }

    m.varlink.server = Some(AttachedServer::new(
        s,
        EVENT_PRIORITY_IPC,
        Some(vl_disconnect),
    ));
    Ok(true)
}

/// Returns false if there is one already.
fn manager_setup_varlink_metrics_server(m: &mut Manager) -> Result<bool> {
    if m.varlink.metrics_server.is_some() {
        return Ok(false);
    }
    let mut flags = ServerFlags::INHERIT_USERDATA;
    if m.is_system() {
        flags |= ServerFlags::ACCOUNT_UID;
    }
    let s: VarlinkServer = varlink_server_new(flags);
    s.add_interface(&VL_INTERFACE_IO_SYSTEMD_METRICS)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to add varlink metrics interface to varlink server"
            )
        })?;
    s.bind_method_many(&[
        ("io.systemd.Metrics.List", vl_method_list_metrics),
        ("io.systemd.Metrics.Describe", vl_method_describe_metrics),
    ])
    .map_err(|e| log_debug_errno!(e, "Failed to register varlink metrics methods"))?;
    s.set_description("varlink-metrics");
    m.varlink.metrics_server = Some(AttachedServer::new(s, EVENT_PRIORITY_IPC, None));
    Ok(true)
}

type ServerField = fn(&mut VarlinkState) -> &mut Option<AttachedServer>;

/// `server` has to be there. Relative addresses are below the runtime directory.
fn varlink_server_listen_many_idempotent(
    m: &mut Manager,
    server: ServerField,
    known_fresh: bool,
    addresses: &[&str],
) -> Result {
    let runtime = m.prefix[ExecDirectoryType::Runtime as usize]
        .clone()
        .unwrap_or_default();
    let Some(s) = server(&mut m.varlink) else {
        return Err(Errno::ENOTCONN);
    };
    for address in addresses {
        let address = if address.starts_with(['/', '@']) {
            (*address).to_owned()
        } else {
            path_join(&[&runtime, address])
        };
        // It may have been passed on by our previous incarnation.
        if !known_fresh && s.server.contains_socket(&address) {
            continue;
        }
        s.server
            .listen_address(&address, 0o666 | SERVER_MODE_MKDIR_0755)
            .and_then(|()| s.watch_sockets(&mut m.event))
            .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket '{address}'"))?;
    }
    Ok(())
}

fn manager_varlink_init_system_api(m: &mut Manager) -> Result {
    let fresh = manager_setup_varlink_server(m)
        .map_err(|e| log_error_errno!(e, "Failed to set up varlink server"))?;
    if m.is_test_run() {
        return Ok(());
    }

    varlink_server_listen_many_idempotent(
        m,
        |v| &mut v.server,
        fresh,
        &[
            "/run/systemd/io.systemd.Manager",
            VARLINK_PATH_DYNAMIC_USER,
            VARLINK_PATH_MANAGED_OOM_SYSTEM,
        ],
    )?;

    // Tells clients to ask only about dynamic users here.
    let range = format!("{DYNAMIC_UID_MIN}-{DYNAMIC_UID_MAX}");
    for xattr in ["user.userdb.uid", "user.userdb.gid"] {
        let _ = xsetxattr(AT_FDCWD, VARLINK_PATH_DYNAMIC_USER, 0, xattr, &range);
    }
    Ok(())
}

fn manager_varlink_init_user_api(m: &mut Manager) -> Result {
    if m.is_test_run() {
        return Ok(());
    }
    let fresh = manager_setup_varlink_server(m)
        .map_err(|e| log_error_errno!(e, "Failed to set up varlink server"))?;
    varlink_server_listen_many_idempotent(
        m,
        |v| &mut v.server,
        fresh,
        &["systemd/io.systemd.Manager"],
    )?;
    manager_varlink_managed_oom_connect(m)?;
    Ok(())
}

fn manager_varlink_init_metrics(m: &mut Manager) -> Result {
    if m.is_test_run() {
        return Ok(());
    }
    let fresh = manager_setup_varlink_metrics_server(m)
        .map_err(|e| log_error_errno!(e, "Failed to set up metrics varlink server"))?;
    varlink_server_listen_many_idempotent(
        m,
        |v| &mut v.metrics_server,
        fresh,
        &["systemd/report/io.systemd.Manager"],
    )
}

pub fn manager_varlink_init(m: &mut Manager) -> Result {
    if m.is_system() {
        manager_varlink_init_system_api(m)?;
    } else {
        manager_varlink_init_user_api(m)?;
    }
    manager_varlink_init_metrics(m)
}

pub fn manager_varlink_done(m: &mut Manager) {
    if let Some(client) = m.varlink.managed_oom_client.take() {
        client.free(m);
    }
    m.varlink.managed_oom_link = None;
    m.varlink.pending_reload_message = None;
    if let Some(s) = m.varlink.server.take() {
        s.free(m);
    }
    if let Some(s) = m.varlink.metrics_server.take() {
        s.free(m);
    }
}

pub fn manager_varlink_send_pending_reload_message(m: &mut Manager) {
    if let Some(link) = m.varlink.pending_reload_message.take()
        && let Err(e) = link.reply(Value::NULL)
    {
        log_warning_errno!(e, "Failed to send queued reload message, ignoring");
    }
}

/// `varlink_server_serialize()` for both servers.
pub fn manager_varlink_serialize(m: &mut Manager, f: &mut String, fds: &mut FdSet) -> Result {
    for (s, name) in [
        (&m.varlink.server, None),
        (&m.varlink.metrics_server, Some("metrics")),
    ] {
        if let Some(s) = s {
            f.push_str(&s.server.serialize(name, |fd| fds.put_dup(fd))?);
        }
    }
    Ok(())
}

/// Sets the server up if necessary. `value` is what follows `varlink-server-`
/// (or `varlink-server-metrics-`) in the serialization.
pub fn manager_varlink_deserialize_one(
    m: &mut Manager,
    metrics: bool,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    let s = if metrics {
        manager_setup_varlink_metrics_server(m)?;
        &mut m.varlink.metrics_server
    } else {
        manager_setup_varlink_server(m)?;
        &mut m.varlink.server
    };
    // A socket that cannot be taken over is made anew by `manager_varlink_init()`.
    if let Some(s) = s
        && s.server
            .deserialize_one(value, |fd| deserialize_fd(fds, fd))
            .is_ok()
        && let Err(e) = s.watch_sockets(&mut m.event)
    {
        log_debug_errno!(
            e,
            "Failed to add VarlinkServerSocket event source to the event loop"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/varlink.rs"]
mod tests;
