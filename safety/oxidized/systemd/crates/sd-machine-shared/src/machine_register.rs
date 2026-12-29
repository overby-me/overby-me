//! `src/shared/machine-register.c`: how container and virtual machine managers tell machined about a machine.

use std::io::stdin;
use std::os::fd::AsFd;

use sd_basic::errno::errno_is_disconnect;
use sd_basic::id128::Id128;
use sd_basic::json::json;
use sd_basic::log::{LOG_DEBUG, LOG_INFO};
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_full_errno, log_notice_errno,
};
use sd_bus::names::SD_BUS_ERROR_UNKNOWN_METHOD;
use sd_bus::{Bus, BusResult, Error, Message, Variant};
use sd_bus_shared::bus_locator::{BUS_MACHINE_MGR, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_util::bus_log_create_error;
use sd_varlink::json::{Builder, json_variant_new_pidref};
use sd_varlink::{Varlink, error_to_errno};

/// The numbers up to 2 are for the hypervisor, the local machine and the host.
fn vsock_cid_is_regular(cid: u32) -> bool {
    cid > libc::VMADDR_CID_HOST && cid != libc::VMADDR_CID_ANY
}

#[derive(Clone, Default)]
pub struct MachineRegistration<'a> {
    pub name: &'a str,
    /// Null if there is none.
    pub id: Id128,
    pub service: &'a str,
    pub class: &'a str,
    pub pidref: Option<&'a PidRef>,
    pub root_directory: Option<&'a str>,
    pub vsock_cid: u32,
    /// 0 if there is none.
    pub local_ifindex: i32,
    pub ssh_address: Option<&'a str>,
    pub ssh_private_key_path: Option<&'a str>,
    pub control_address: Option<&'a str>,
    /// Have machined create a scope, which only works over Varlink.
    pub allocate_unit: bool,
}

pub struct MachineRegistrationContext {
    /// `None` for both.
    pub scope: Option<RuntimeScope>,
    pub system_bus: Option<Bus>,
    pub user_bus: Option<Bus>,
    pub registered_system: bool,
    pub registered_user: bool,
}

impl MachineRegistrationContext {
    pub fn new(
        scope: Option<RuntimeScope>,
        system_bus: Option<Bus>,
        user_bus: Option<Bus>,
    ) -> Self {
        Self {
            scope,
            system_bus,
            user_bus,
            registered_system: false,
            registered_user: false,
        }
    }
}

fn append_registration(m: &mut Message, reg: &MachineRegistration<'_>) -> Result {
    m.append(reg.name)?;
    m.with_container(b'a', "(sv)", |m| {
        m.append(&("Id", Variant(reg.id.bytes)))?;
        m.append(&("Service", Variant(reg.service)))?;
        m.append(&("Class", Variant(reg.class)))?;
        if let Some(pidref) = reg.pidref.filter(|p| pidref_is_set(p)) {
            if let Some(fd) = &pidref.fd {
                m.append(&("LeaderPIDFD", Variant(fd.as_fd())))?;
            }
            if pidref.fd_id.get() > 0 {
                m.append(&("LeaderPIDFDID", Variant(pidref.fd_id.get())))?;
                m.append(&("LeaderPID", Variant(pidref.pid as u32)))?;
            }
        }
        if let Some(root_directory) = reg.root_directory.filter(|d| !d.is_empty()) {
            m.append(&("RootDirectory", Variant(root_directory)))?;
        }
        if reg.local_ifindex > 0 {
            m.append(&("NetworkInterfaces", Variant([reg.local_ifindex])))?;
        }
        Ok(())
    })
}

fn register_machine_dbus_ex(bus: &Bus, reg: &MachineRegistration<'_>) -> BusResult<()> {
    let create_error = |e: Errno| Error::from(bus_log_create_error(e));
    let mut m = bus_message_new_method_call(bus, &BUS_MACHINE_MGR, "RegisterMachineEx")
        .map_err(create_error)?;
    append_registration(&mut m, reg).map_err(create_error)?;
    bus.call(m, 0).map(drop)
}

fn register_machine_dbus(bus: &Bus, reg: &MachineRegistration<'_>) -> Result {
    let failed = |e: Error| {
        log_debug_errno_field!(
            e,
            "Failed to register machine via D-Bus: {}",
            e.bus_error_message()
        );
        e.errno()
    };

    // This one knows about pidfds.
    match register_machine_dbus_ex(bus, reg) {
        Ok(()) => return Ok(()),
        Err(e) if e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) => {}
        Err(e) => return Err(failed(e)),
    }

    let leader = reg
        .pidref
        .filter(|p| pidref_is_set(p))
        .map_or(0, |p| p.pid as u32);
    let ifindexes: &[i32] = if reg.local_ifindex > 0 {
        std::slice::from_ref(&reg.local_ifindex)
    } else {
        &[]
    };
    let args = (
        reg.name,
        reg.id.bytes,
        reg.service,
        reg.class,
        leader,
        reg.root_directory.unwrap_or_default(),
        ifindexes,
    );
    bus_call_method(bus, &BUS_MACHINE_MGR, "RegisterMachineWithNetwork", &args)
        .map(drop)
        .map_err(failed)
}

/// Also returns the address, if it is known.
fn connect_machined(scope: RuntimeScope) -> (Option<String>, Result<Varlink>) {
    match runtime_directory_generic(scope, "systemd/machine/io.systemd.Machine") {
        Ok(p) => {
            let vl = Varlink::connect_address(&p);
            (Some(p), vl)
        }
        Err(e) => (None, Err(e)),
    }
}

/// Uses Varlink, which can do more, and D-Bus if machined is too old for that.
pub fn register_machine(
    bus: Option<&Bus>,
    reg: &MachineRegistration<'_>,
    scope: RuntimeScope,
) -> Result {
    let (p, vl) = connect_machined(scope);
    let mut vl = match vl {
        Ok(vl) => vl,
        Err(e) if e == Errno::ENOENT || errno_is_disconnect(e) => {
            log_debug_errno!(
                e,
                "Failed to connect to machined via varlink{}, falling back to D-Bus",
                p.map(|p| format!(" on {p}")).unwrap_or_default()
            );
            // There is no allocateUnit here, so whoever relies on that has no scope then.
            let Some(bus) = bus else {
                log_debug!("Varlink connection to machined not available and no bus provided.");
                return Err(Errno::ESRCH);
            };
            return register_machine_dbus(bus, reg);
        }
        Err(e) => {
            let p = p.unwrap_or_else(|| "n/a".to_string());
            return Err(log_debug_errno!(e, "Failed to connect to machined on {p}"));
        }
    };

    let failed = |e: Errno| log_debug_errno!(e, "Failed to register machine via varlink");
    let mut parameters = Builder::new()
        .string("name", reg.name)
        .id128_non_null("id", &reg.id.bytes)
        .string("service", reg.service)
        .string("class", reg.class)
        .pair_condition(
            vsock_cid_is_regular(reg.vsock_cid),
            "vSockCid",
            reg.vsock_cid,
        )
        .pair_condition(
            reg.local_ifindex > 0,
            "ifIndices",
            json!([reg.local_ifindex]),
        );
    for (name, value) in [
        ("rootDirectory", reg.root_directory),
        ("sshAddress", reg.ssh_address),
        ("sshPrivateKeyPath", reg.ssh_private_key_path),
        ("controlAddress", reg.control_address),
    ] {
        if let Some(value) = value {
            parameters = parameters.string(name, value);
        }
    }
    parameters = parameters
        .pair_condition(
            isatty_safe(stdin().as_fd()),
            "allowInteractiveAuthentication",
            true,
        )
        .pair_condition(reg.allocate_unit, "allocateUnit", true);
    if let Some(pidref) = reg.pidref.filter(|p| pidref_is_set(p)) {
        parameters = parameters.pair(
            "leaderProcessId",
            json_variant_new_pidref(pidref).map_err(failed)?,
        );
    }

    let reply = vl
        .call_full("io.systemd.Machine.Register", parameters)
        .map_err(failed)?;
    if let Some(error_id) = reply.error_id {
        let e = error_to_errno(&error_id, &reply.parameters);
        return Err(log_debug_errno_field!(
            e,
            "Failed to register machine via varlink: {error_id}"
        ));
    }
    Ok(())
}

/// Where it went wrong.
fn machine_registration_scope_string(
    scope: Option<RuntimeScope>,
    registered_system: bool,
    registered_user: bool,
) -> &'static str {
    match scope {
        Some(scope) => scope.as_str(),
        None if !registered_system && !registered_user => "system and user",
        None if !registered_system => "system",
        None => "user",
    }
}

/// With `graceful` a failure only gives a message.
pub fn register_machine_with_fallback_and_log(
    ctx: &mut MachineRegistrationContext,
    reg: &MachineRegistration<'_>,
    graceful: bool,
) -> Result {
    // The first error counts.
    let mut r = Ok(());

    if ctx.scope != Some(RuntimeScope::User) {
        let mut system_reg = reg.clone();
        if ctx.scope != Some(RuntimeScope::System) {
            system_reg.allocate_unit = false;
        }
        let q = register_machine(ctx.system_bus.as_ref(), &system_reg, RuntimeScope::System);
        ctx.registered_system = q.is_ok();
        r = r.and(q);
    }
    if ctx.scope != Some(RuntimeScope::System) {
        let q = register_machine(ctx.user_bus.as_ref(), reg, RuntimeScope::User);
        ctx.registered_user = q.is_ok();
        r = r.and(q);
    }

    let Err(e) = r else { return Ok(()) };
    let context =
        machine_registration_scope_string(ctx.scope, ctx.registered_system, ctx.registered_user);
    if graceful {
        log_notice_errno!(
            e,
            "Failed to register machine in {context} context, ignoring"
        );
        Ok(())
    } else {
        Err(log_error_errno!(
            e,
            "Failed to register machine in {context} context"
        ))
    }
}

pub fn unregister_machine_with_fallback_and_log(
    ctx: &MachineRegistrationContext,
    machine_name: &str,
) {
    let mut r = Ok(());
    let mut unregister = |registered: bool, bus: &Option<Bus>, scope| {
        if !registered {
            return false;
        }
        let q = unregister_machine(bus.as_ref(), machine_name, scope);
        r = r.and(q);
        q.is_err()
    };
    let failed_system = unregister(ctx.registered_system, &ctx.system_bus, RuntimeScope::System);
    let failed_user = unregister(ctx.registered_user, &ctx.user_bus, RuntimeScope::User);

    let Err(e) = r else { return };
    let scope = match (ctx.registered_system, ctx.registered_user) {
        (true, true) => None,
        (true, false) => Some(RuntimeScope::System),
        _ => Some(RuntimeScope::User),
    };
    // Machined may have noticed already that the machine is gone.
    log_full_errno!(
        if e == Errno::ENXIO {
            LOG_DEBUG
        } else {
            LOG_INFO
        },
        e,
        "Failed to unregister machine in {} context, ignoring",
        machine_registration_scope_string(scope, !failed_system, !failed_user)
    );
}

pub fn unregister_machine(bus: Option<&Bus>, machine_name: &str, scope: RuntimeScope) -> Result {
    let r = connect_machined(scope).1.and_then(|mut vl| {
        vl.call_full(
            "io.systemd.Machine.Unregister",
            json!({"name": machine_name}),
        )?
        .into_result()
        .map(drop)
    });
    let Err(e) = r else { return Ok(()) };
    log_debug_errno!(
        e,
        "Failed to unregister machine via varlink, falling back to D-Bus"
    );

    let Some(bus) = bus else {
        log_debug!("Varlink connection to machined not available and no bus provided.");
        return Err(Errno::ESRCH);
    };
    bus_call_method(bus, &BUS_MACHINE_MGR, "UnregisterMachine", &(machine_name,))
        .map(drop)
        .map_err(|e| {
            log_debug_errno_field!(
                e,
                "Failed to unregister machine via D-Bus: {}",
                e.bus_error_message()
            );
            e.errno()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_bus::MessageType;

    #[test]
    fn what_is_not_known_is_left_out() {
        let mut m = Message::new(MessageType::MethodCall);
        let mut reg = MachineRegistration {
            name: "foo",
            service: "test",
            class: "container",
            ..Default::default()
        };
        append_registration(&mut m, &reg).unwrap();
        m.seal(1, 0).unwrap();
        let (name, properties): (&str, Vec<(&str, sd_bus::Value)>) = m.read_args().unwrap();
        assert_eq!(name, "foo");
        assert_eq!(
            properties.iter().map(|p| p.0).collect::<Vec<_>>(),
            ["Id", "Service", "Class"]
        );

        (reg.root_directory, reg.local_ifindex) = (Some("/x"), 7);
        let mut m = Message::new(MessageType::MethodCall);
        append_registration(&mut m, &reg).unwrap();
        m.seal(1, 0).unwrap();
        let (_, properties): (&str, Vec<(&str, sd_bus::Value)>) = m.read_args().unwrap();
        assert_eq!(
            properties[3..].iter().map(|p| p.0).collect::<Vec<_>>(),
            ["RootDirectory", "NetworkInterfaces"]
        );
    }

    #[test]
    fn scopes_of_failures() {
        assert_eq!(
            machine_registration_scope_string(None, false, false),
            "system and user"
        );
        assert_eq!(
            machine_registration_scope_string(None, false, true),
            "system"
        );
        assert_eq!(machine_registration_scope_string(None, true, false), "user");
        assert_eq!(
            machine_registration_scope_string(Some(RuntimeScope::User), false, false),
            "user"
        );
    }
}
