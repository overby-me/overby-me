//! `src/vmspawn/vmspawn-varlink.c`: the interface for whoever wants to control the running machine.

use std::rc::Rc;

use nix::fcntl::OFlag;
use nix::sys::stat::fstat;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::path_util::path_join;
use sd_basic::stat_util::stat_verify_regular_or_block;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning, log_warning_errno};
use sd_daemon_shared::AttachedServer;
use sd_daemon_shared::varlink_event::{VarlinkLink, VarlinkServer};
use sd_event::PRIORITY_NORMAL;
use sd_machine_shared::qmp_client::{QmpClientArgs, QmpError, QmpResult};
use sd_varlink::interfaces::varlink_io_systemd_machine_instance::VL_INTERFACE_IO_SYSTEMD_MACHINE_INSTANCE;
use sd_varlink::interfaces::varlink_io_systemd_virtual_machine_instance::VL_INTERFACE_IO_SYSTEMD_VIRTUAL_MACHINE_INSTANCE;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags, dispatch_table};

use crate::vmspawn::VirtualMachine;
use crate::vmspawn_bind_volume::{
    disk_type_from_bind_volume_config, is_block_device, open_mode, vmspawn_bind_volume_attach_fd,
};
use crate::vmspawn_qmp::{
    QmpDriveFlags, vmspawn_qmp_remove_block_device, vmspawn_qmp_replace_block_device,
};

type Link = VarlinkLink<VirtualMachine>;

/// Who gets the events of QEMU, and which. Without a filter that is all of them.
pub struct Subscriber {
    link: Link,
    filter: Vec<String>,
}

fn qmp_error_to_varlink(link: &Link, error: &QmpError) -> Result {
    if errno_is_disconnect(error.errno) {
        return link.error("io.systemd.MachineInstance.NotConnected", Value::NULL);
    }
    if error.errno == Errno::EIO {
        log_warning!(
            "QMP command failed: {}",
            error.desc.as_deref().unwrap_or("n/a")
        );
    }
    link.error_errno(error.errno)
}

/// Has QEMU do something, and replies once it has.
fn qmp_execute_varlink_async(
    m: &mut VirtualMachine,
    link: &Link,
    command: &str,
    reply: fn(&Link, QmpResult),
) -> Result {
    let qmp = m.bridge.qmp.clone();
    let link = link.clone();
    qmp.invoke(m, command, QmpClientArgs::default(), move |_, _, r| {
        reply(&link, r);
        Ok(())
    })
}

fn on_qmp_simple_complete(link: &Link, r: QmpResult) {
    let _ = match r {
        Ok(_) => link.reply(Value::NULL),
        Err(e) => qmp_error_to_varlink(link, &e),
    };
}

/// QEMU may be gone before we have read its reply to "quit", which is what was asked for.
fn on_qmp_terminate_complete(link: &Link, r: QmpResult) {
    let _ = match r {
        Err(e) if !errno_is_disconnect(e.errno) => qmp_error_to_varlink(link, &e),
        _ => link.reply(Value::NULL),
    };
}

fn on_qmp_describe_complete(link: &Link, r: QmpResult) {
    let _ = match r {
        Ok(result) => {
            let running = result.get("running").and_then(Value::as_bool);
            let status = result.get("status").and_then(Value::as_str);
            link.reply(
                Builder::new()
                    .boolean("running", running.unwrap_or(false))
                    .string("status", status.unwrap_or("unknown")),
            )
        }
        Err(e) => qmp_error_to_varlink(link, &e),
    };
}

fn vl_method_terminate(
    m: &mut VirtualMachine,
    link: &Link,
    _parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    qmp_execute_varlink_async(m, link, "quit", on_qmp_terminate_complete)
}

fn vl_method_pause(
    m: &mut VirtualMachine,
    link: &Link,
    _parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    qmp_execute_varlink_async(m, link, "stop", on_qmp_simple_complete)
}

fn vl_method_resume(
    m: &mut VirtualMachine,
    link: &Link,
    _parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    qmp_execute_varlink_async(m, link, "cont", on_qmp_simple_complete)
}

fn vl_method_power_off(
    m: &mut VirtualMachine,
    link: &Link,
    _parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    qmp_execute_varlink_async(m, link, "system_powerdown", on_qmp_simple_complete)
}

fn vl_method_reboot(
    m: &mut VirtualMachine,
    link: &Link,
    _parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    qmp_execute_varlink_async(m, link, "system_reset", on_qmp_simple_complete)
}

fn vl_method_describe(
    m: &mut VirtualMachine,
    link: &Link,
    _parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    qmp_execute_varlink_async(m, link, "query-status", on_qmp_describe_complete)
}

struct Storage {
    fd_index: i32,
    name: Option<String>,
    config: Option<String>,
}

impl Storage {
    const EMPTY: Self = Self {
        fd_index: -1,
        name: None,
        config: None,
    };

    /// `None` with an error that the client was told.
    fn name(&self, link: &Link) -> Result<&str> {
        match self.name.as_deref().filter(|n| !n.is_empty()) {
            Some(name) => Ok(name),
            None => link
                .error_invalid_parameter_name("name")
                .and(Err(Errno::EINVAL)),
        }
    }

    fn fd_index(&self, link: &Link) -> Result<usize> {
        match usize::try_from(self.fd_index) {
            Ok(i) => Ok(i),
            Err(_) => link
                .error_invalid_parameter_name("fileDescriptorIndex")
                .and(Err(Errno::EINVAL)),
        }
    }
}

fn vl_method_add_storage(
    m: &mut VirtualMachine,
    link: &Link,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<Storage>] = dispatch_table! { Storage;
        "fileDescriptorIndex", _, json::dispatch_int32, fd_index, json::MANDATORY;
        "name", VariantType::String, json::dispatch_string, name, json::MANDATORY;
        "config", VariantType::String, json::dispatch_string, config, 0;
    };
    let mut p = Storage::EMPTY;
    link.dispatch(parameters, TABLE, &mut p)?;
    let name = p.name(link)?;
    let config = p.config.as_deref();
    if disk_type_from_bind_volume_config(config).is_none() {
        return link.error("io.systemd.MachineInstance.BadConfig", Value::NULL);
    }
    let fd = link.take_fd(p.fd_index(link)?)?;
    vmspawn_bind_volume_attach_fd(m, link, fd, name, config).or_else(|e| match e {
        Errno::EEXIST => link.error("io.systemd.MachineInstance.StorageExists", Value::NULL),
        Errno::EOPNOTSUPP => {
            link.error("io.systemd.MachineInstance.ConfigNotSupported", Value::NULL)
        }
        e => link.error_errno(e),
    })
}

fn vl_method_remove_storage(
    m: &mut VirtualMachine,
    link: &Link,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<Storage>] = dispatch_table! { Storage;
        "name", VariantType::String, json::dispatch_string, name, json::MANDATORY;
    };
    let mut p = Storage::EMPTY;
    link.dispatch(parameters, TABLE, &mut p)?;
    vmspawn_qmp_remove_block_device(m, link, p.name(link)?)
}

fn vl_method_replace_storage(
    m: &mut VirtualMachine,
    link: &Link,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<Storage>] = dispatch_table! { Storage;
        "fileDescriptorIndex", _, json::dispatch_int32, fd_index, json::MANDATORY;
        "name", VariantType::String, json::dispatch_string, name, json::MANDATORY;
    };
    let mut p = Storage::EMPTY;
    link.dispatch(parameters, TABLE, &mut p)?;
    let name = p.name(link)?;
    let fd = link.take_fd(p.fd_index(link)?)?;
    let st = fstat(&fd)?;
    stat_verify_regular_or_block(&st)?;

    let mut fd_flags = QmpDriveFlags::empty();
    fd_flags.set(QmpDriveFlags::BLOCK_DEVICE, is_block_device(&st));
    fd_flags.set(QmpDriveFlags::READ_ONLY, open_mode(&fd)? == OFlag::O_RDONLY);
    vmspawn_qmp_replace_block_device(m, link, name, fd, fd_flags)
}

fn vl_method_subscribe_events(
    m: &mut VirtualMachine,
    link: &Link,
    parameters: &Value,
    _flags: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        filter: Vec<String>,
    }
    static TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "filter", _, json::dispatch_strv, filter, json::NULLABLE;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;

    m.subscribed.push(Subscriber {
        link: link.clone(),
        filter: p.filter,
    });
    link.notify(Builder::new().string("event", "READY"))
        .inspect_err(|_| {
            vl_disconnect(m, link);
            link.close();
        })
}

fn vl_disconnect(m: &mut VirtualMachine, link: &Link) {
    m.subscribed.retain(|s| !s.link.is_same(link));
}

/// An event of QEMU
pub fn on_qmp_event(m: &VirtualMachine, event: &str, data: Option<&Value>) {
    for s in &m.subscribed {
        if !s.filter.is_empty() && !s.filter.iter().any(|f| f == event) {
            continue;
        }
        let notification = Builder::new().string("event", event);
        if let Err(e) = s.link.notify(notification.non_null("data", data.cloned())) {
            log_warning_errno!(e, "Failed to notify event subscriber, ignoring");
        }
    }
}

fn drain_event_subscribers(m: &mut VirtualMachine) {
    for s in std::mem::take(&mut m.subscribed) {
        s.link.close();
    }
}

/// Serves clients on a socket in `runtime_dir`, whose path this returns.
pub fn vmspawn_varlink_setup(m: &mut VirtualMachine, runtime_dir: &str) -> Result<String> {
    let server: VarlinkServer<VirtualMachine> =
        varlink_server_new(ServerFlags::INHERIT_USERDATA | ServerFlags::ALLOW_FD_PASSING_INPUT);
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_MACHINE_INSTANCE,
            &VL_INTERFACE_IO_SYSTEMD_VIRTUAL_MACHINE_INSTANCE,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add varlink interfaces"))?;
    server
        .bind_method_many(&[
            ("io.systemd.MachineInstance.Terminate", vl_method_terminate),
            ("io.systemd.MachineInstance.PowerOff", vl_method_power_off),
            ("io.systemd.MachineInstance.Pause", vl_method_pause),
            ("io.systemd.MachineInstance.Resume", vl_method_resume),
            ("io.systemd.MachineInstance.Reboot", vl_method_reboot),
            ("io.systemd.MachineInstance.Describe", vl_method_describe),
            (
                "io.systemd.MachineInstance.SubscribeEvents",
                vl_method_subscribe_events,
            ),
            (
                "io.systemd.MachineInstance.AddStorage",
                vl_method_add_storage,
            ),
            (
                "io.systemd.MachineInstance.RemoveStorage",
                vl_method_remove_storage,
            ),
            (
                "io.systemd.MachineInstance.ReplaceStorage",
                vl_method_replace_storage,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind varlink methods"))?;

    let listen_address = path_join(&[runtime_dir, "control"]);
    server
        .listen_address(&listen_address, 0o644)
        .map_err(|e| log_error_errno!(e, "Failed to listen on {listen_address}"))?;
    let mut attached = AttachedServer::new(server, PRIORITY_NORMAL, Some(vl_disconnect));
    attached
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink server to event loop"))?;
    m.varlink_server = Some(attached);

    let qmp = m.bridge.qmp.clone();
    qmp.bind_disconnect(Rc::new(|m, _| {
        log_debug!("Backend connection lost");
        drain_event_subscribers(m);
    }));
    log_debug!("Varlink control server listening on {listen_address}");
    Ok(listen_address)
}

/// At the end of the event loop: the clients get what is still to be written for them.
pub fn vmspawn_varlink_quit(m: &VirtualMachine) {
    for link in m.varlink_server.iter().flat_map(|s| s.server.links()) {
        let _ = link.flush();
        link.close();
    }
}

pub fn vmspawn_varlink_context_free(m: &mut VirtualMachine) {
    if let Some(server) = m.varlink_server.take() {
        server.free(m);
    }
    drain_event_subscribers(m);
}
