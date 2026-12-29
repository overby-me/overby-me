//! `src/vmspawn/vmspawn-scope.c`: the scope unit of the virtual machine.

use sd_basic::pidref::PidRef;
use sd_basic::special::SPECIAL_MACHINE_SLICE;
use sd_basic::unit_def::UnitType;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field};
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

pub struct ScopeParameters<'a> {
    pub machine_name: &'a str,
    /// QEMU, and those who help it.
    pub pids: &'a [&'a PidRef],
    pub scope: &'a str,
    pub slice: Option<&'a str>,
    pub properties: &'a [String],
}

fn start_transient_scope(
    bus: &Bus,
    p: &ScopeParameters<'_>,
    allow_pidfd: bool,
) -> std::result::Result<Message, ScopeError> {
    let create_error = |e: Errno| ScopeError::Logged(bus_log_create_error(e));

    let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")
        .map_err(create_error)?;
    let mut head = || -> Result {
        m.append(p.scope)?;
        m.append("fail")?;
        m.open_container(b'a', "(sv)")?;
        for pid in p.pids {
            bus_append_scope_pidref(&mut m, pid, allow_pidfd)?;
        }
        let description = format!("Virtual Machine {}", p.machine_name);
        m.append(&("Description", Variant(description.as_str())))?;
        m.append(&("CollectMode", Variant("inactive-or-failed")))?;
        m.append(&("AddRef", Variant(true)))?;
        let slice = p
            .slice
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
    bus_append_unit_property_assignment_many(&mut m, UnitType::Scope, p.properties)
        .map_err(ScopeError::Logged)?;
    m.close_container().map_err(create_error)?;

    // No auxiliary units.
    m.with_container(b'a', "(sa(sv))", |_| Ok(()))
        .map_err(|e: Errno| create_error(e))?;

    bus.call(m, 0).map_err(ScopeError::Call)
}

/// Has the service manager create a scope with these processes in it.
pub fn allocate_scope(bus: &Bus, p: &ScopeParameters<'_>) -> Result {
    let mut w =
        bus_wait_for_jobs_new(bus).map_err(|e| log_error_errno!(e, "Could not watch job"))?;

    let start = || match start_transient_scope(bus, p, true) {
        // It does not know pidfds yet.
        Err(ScopeError::Call(e))
            if e.has_names(&[
                SD_BUS_ERROR_UNKNOWN_PROPERTY,
                SD_BUS_ERROR_PROPERTY_READ_ONLY,
            ]) =>
        {
            start_transient_scope(bus, p, false)
        }
        r => r,
    };
    let reply = start_scope(bus, p.scope, start, ScopeError::reply);
    let reply = reply.map_err(|e| match e {
        ScopeError::Logged(e) => e,
        ScopeError::Call(e) => {
            log_error_errno_field!(
                e,
                "Failed to start transient scope unit: {}",
                e.bus_error_message()
            );
            e.errno()
        }
    })?;

    let object = reply.read::<ObjectPath>().map_err(bus_log_parse_error)?;
    bus_wait_for_jobs_one(&mut w, object.as_ref(), WaitJobsFlags::LOG_ERROR, &[])
}

pub fn terminate_scope(bus: &Bus, scope: &str) {
    let ignore = |r: sd_bus::BusResult<Message>, what: &str| {
        if let Err(e) = r {
            log_debug!(
                "Failed to {what} scope '{scope}', ignoring: {}",
                e.bus_error_message()
            );
        }
    };
    let call = |method: &str| bus_call_method(bus, &BUS_SYSTEMD_MGR, method, &(scope,));

    ignore(call("AbandonScope"), "abandon");
    ignore(
        bus_call_method(
            bus,
            &BUS_SYSTEMD_MGR,
            "KillUnit",
            &(scope, "all", libc::SIGKILL),
        ),
        "SIGKILL",
    );
    ignore(call("UnrefUnit"), "drop reference to");
}
