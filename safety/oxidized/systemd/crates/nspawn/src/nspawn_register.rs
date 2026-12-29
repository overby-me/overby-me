//! `src/nspawn/nspawn-register.c`: the scope unit of the container.

use sd_basic::log::LOG_WARNING;
use sd_basic::pidref::PidRef;
use sd_basic::special::{SPECIAL_INIT_SCOPE, SPECIAL_MACHINE_SLICE};
use sd_basic::stat_util::is_device_node;
use sd_basic::unit_def::{UnitType, unit_dbus_path_from_name};
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno_field,
};
use sd_bus::names::{SD_BUS_ERROR_PROPERTY_READ_ONLY, SD_BUS_ERROR_UNKNOWN_PROPERTY};
use sd_bus::{Bus, Error, Message, ObjectPath, Variant};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::{
    bus_append_scope_pidref, bus_append_unit_property_assignment_many,
};
use sd_bus_shared::bus_util::{bus_log_create_error, bus_log_parse_error};
use sd_bus_shared::bus_wait_for_jobs::{
    WaitJobsFlags, bus_wait_for_jobs_new, bus_wait_for_jobs_one,
};
use sd_machine_shared::scope_util::start_scope;

use crate::nspawn::options::Args;
use crate::nspawn_mount::{CustomMount, CustomMountType};
use crate::nspawn_settings::StartMode;

/// What an older service manager says about a property it does not know.
const UNSUPPORTED_PROPERTY: [&str; 2] = [
    SD_BUS_ERROR_UNKNOWN_PROPERTY,
    SD_BUS_ERROR_PROPERTY_READ_ONLY,
];

/// What the container may do with devices. These have to be the same as in systemd-nspawn@.service, so
/// that it makes no difference whether there is a scope.
fn append_machine_properties(
    m: &mut Message,
    mounts: &[CustomMount],
    kill_signal: i32,
    coredump_receive: bool,
) -> Result {
    let mut append = || -> Result {
        m.append(&("DevicePolicy", Variant("closed")))?;
        let device_allow = [
            // For PrivateDevices= in the container.
            ("/dev/net/tun", "rwm"),
            // Ptys can be used, but not created.
            ("char-pts", "rw"),
            ("/dev/fuse", "rwm"),
        ];
        m.append(&("DeviceAllow", Variant(device_allow)))
    };
    append().map_err(bus_log_create_error)?;

    for cm in mounts.iter().filter(|cm| cm.type_ == CustomMountType::Bind) {
        let source = cm.source.as_deref().unwrap_or_default();
        match is_device_node(source) {
            Ok(true) => {
                let device_allow = [(source, if cm.read_only { "r" } else { "rw" })];
                m.append(&("DeviceAllow", Variant(device_allow)))
                    .map_err(|e| log_error_errno!(e, "Failed to append message arguments"))?;
            }
            Ok(false) => {}
            // It may only be there when the image is put together.
            Err(e @ Errno::ENOENT) => {
                log_debug_errno!(e, "Bind mount source {source} not found, ignoring");
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to stat {source}")),
        }
    }

    let mut append = || -> Result {
        if kill_signal != 0 {
            m.append(&("KillSignal", Variant(kill_signal)))?;
            m.append(&("KillMode", Variant("mixed")))?;
        }
        if coredump_receive {
            m.append(&("CoredumpReceive", Variant(true)))?;
        }
        Ok(())
    };
    append().map_err(bus_log_create_error)
}

fn can_set_coredump_receive(bus: &Bus) -> bool {
    let path = unit_dbus_path_from_name(SPECIAL_INIT_SCOPE);
    let interface = "org.freedesktop.systemd1.Scope";
    match bus.get_property(
        Some("org.freedesktop.systemd1"),
        &path,
        Some(interface),
        "CoredumpReceive",
    ) {
        Ok(_) => true,
        Err(e) => {
            if !e.has_names(&UNSUPPORTED_PROPERTY) {
                log_full_errno_field!(
                    LOG_WARNING,
                    e,
                    "Failed to determine if CoredumpReceive= can be set, assuming it cannot be: {}",
                    e.bus_error_message()
                );
            }
            false
        }
    }
}

/// Where a call failed: before it was sent, which has been logged, or by the other side.
enum ScopeError {
    Logged(Errno),
    Call(Error),
}

impl ScopeError {
    fn reply(&self) -> Option<&Error> {
        match self {
            Self::Logged(_) => None,
            Self::Call(e) => Some(e),
        }
    }
}

fn start_transient_scope(
    bus: &Bus,
    args: &Args,
    pid: &PidRef,
    scope: &str,
    allow_pidfd: bool,
) -> std::result::Result<Message, ScopeError> {
    let create_error = |e: Errno| ScopeError::Logged(bus_log_create_error(e));
    let machine_name = args.machine.as_deref().unwrap_or_default();
    let coredump_receive = args.start_mode == StartMode::Boot && can_set_coredump_receive(bus);

    let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")
        .map_err(create_error)?;
    let mut head = || -> Result {
        m.append(scope)?;
        m.append("fail")?;
        m.open_container(b'a', "(sv)")?;
        bus_append_scope_pidref(&mut m, pid, allow_pidfd)?;
        m.append(&(
            "Description",
            Variant(format!("Container {machine_name}").as_str()),
        ))?;
        m.append(&("Delegate", Variant(true)))?;
        m.append(&("CollectMode", Variant("inactive-or-failed")))?;
        m.append(&("AddRef", Variant(true)))?;
        let slice = args
            .slice
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(SPECIAL_MACHINE_SLICE);
        m.append(&("Slice", Variant(slice)))
    };
    head().map_err(create_error)?;

    let unique = bus
        .get_unique_name()
        .map_err(|e| ScopeError::Logged(log_error_errno!(e, "Failed to get unique name")))?;
    m.append(&("Controller", Variant(unique.as_str())))
        .map_err(create_error)?;

    if let Some(properties) = &args.property_message {
        m.copy(properties, true).map_err(create_error)?;
    }
    append_machine_properties(
        &mut m,
        &args.custom_mounts,
        args.kill_signal,
        coredump_receive,
    )
    .map_err(ScopeError::Logged)?;
    bus_append_unit_property_assignment_many(&mut m, UnitType::Scope, &args.property)
        .map_err(ScopeError::Logged)?;
    m.close_container().map_err(create_error)?;

    // No auxiliary units.
    m.with_container(b'a', "(sa(sv))", |_| Ok(()))
        .map_err(|e: Errno| create_error(e))?;

    bus.call(m, 0).map_err(ScopeError::Call)
}

/// Has the service manager create a scope with the container in it.
pub fn allocate_scope(bus: &Bus, args: &Args, pid: &PidRef) -> Result {
    let machine_name = args.machine.as_deref().unwrap_or_default();
    let mut w =
        bus_wait_for_jobs_new(bus).map_err(|e| log_error_errno!(e, "Could not watch job"))?;
    let scope = unit_name_mangle_with_suffix(
        machine_name,
        Some("as machine name"),
        UnitNameMangle::empty(),
        ".scope",
    )
    .map_err(|e| log_error_errno!(e, "Failed to mangle scope name"))?;

    let start = || match start_transient_scope(bus, args, pid, &scope, true) {
        // It does not know pidfds yet.
        Err(ScopeError::Call(e)) if e.has_names(&UNSUPPORTED_PROPERTY) => {
            start_transient_scope(bus, args, pid, &scope, false)
        }
        r => r,
    };
    let reply = start_scope(bus, &scope, start, ScopeError::reply);
    let reply = reply.map_err(|e| match e {
        ScopeError::Logged(e) => e,
        ScopeError::Call(e) => {
            log_error_errno_field!(e, "Failed to allocate scope: {}", e.bus_error_message());
            e.errno()
        }
    })?;

    let object = reply.read::<ObjectPath>().map_err(bus_log_parse_error)?;
    bus_wait_for_jobs_one(&mut w, object.as_ref(), WaitJobsFlags::LOG_ERROR, &[])
}

pub fn terminate_scope(bus: &Bus, machine_name: &str) -> Result {
    let scope = unit_name_mangle_with_suffix(
        machine_name,
        Some("to terminate"),
        UnitNameMangle::empty(),
        ".scope",
    )
    .map_err(|e| log_error_errno!(e, "Failed to mangle scope name"))?;
    let scope = scope.as_str();
    let ignore = |r: sd_bus::BusResult<Message>, what: &str| {
        if let Err(e) = r {
            log_debug!(
                "Failed to {what} scope '{scope}', ignoring: {}",
                e.bus_error_message()
            );
        }
    };

    ignore(
        bus_call_method(bus, &BUS_SYSTEMD_MGR, "AbandonScope", &(scope,)),
        "abandon",
    );
    ignore(
        bus_call_method(
            bus,
            &BUS_SYSTEMD_MGR,
            "KillUnit",
            &(scope, "all", libc::SIGKILL),
        ),
        "SIGKILL",
    );
    ignore(
        bus_call_method(bus, &BUS_SYSTEMD_MGR, "UnrefUnit", &(scope,)),
        "drop reference to",
    );
    Ok(())
}
