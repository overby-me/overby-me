//! `src/core/dbus-scope.c`

use sd_basic::Errno;
use sd_basic::pidref::{PidRef, pidref_set_pid, pidref_set_pidfd};
use sd_basic::string_util::empty_to_null;
use sd_basic::unit_def::UnitLoadState;
use sd_bus::bus_internal::service_name_is_valid;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED,
};
use sd_bus::bus_util::bus_query_sender_pidref;
use sd_bus::names::{
    BUS_ERROR_SCOPE_NOT_RUNNING, SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_NOT_SUPPORTED,
};
use sd_bus::{BusResult, Error, Message};
use std::os::fd::BorrowedFd;

use crate::cgroup::unit_realize_cgroup;
use crate::dbus::{BusTrackOwner, bus_track_add_name, bus_track_new};
use crate::dbus_cgroup::bus_cgroup_set_property;
use crate::dbus_kill::bus_kill_context_set_transient_property;
use crate::dbus_util::{
    BusVtable, bus_set_transient_parse, bus_set_transient_usec, bus_set_transient_user_relaxed,
    bus_verify_manage_units_async, unit_method, unit_property,
};
use crate::manager::Manager;
use crate::scope::scope_abandon;
use crate::selinux_access::mac_selinux_unit_access_check;
use crate::unit::{
    OomPolicy, UnitIdx, UnitWriteFlags, unit_add_to_dbus_queue, unit_dbus_path,
    unit_pid_attachable, unit_watch_pidref,
};

pub fn bus_scope_method_abandon(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "stop")?;
    if !bus_verify_manage_units_async(m, message)? {
        return Ok(());
    }

    match scope_abandon(m, u) {
        Err(Errno::ESTALE) => {
            let text = format!("Scope {} is not running, cannot abandon.", m[u].id);
            return Err(Error::new(BUS_ERROR_SCOPE_NOT_RUNNING, text));
        }
        r => r?,
    }
    Ok(message.reply_method_return(&())?)
}

pub static BUS_SCOPE_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!(
            "Controller",
            "s",
            |m, u| m[u].scope().controller,
            EMITS_CHANGE
        ),
        unit_property!(
            "TimeoutStopUSec",
            "t",
            |m, u| m[u].scope().timeout_stop_usec,
            CONST
        ),
        unit_property!(
            "Result",
            "s",
            |m, u| m[u].scope().result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "RuntimeMaxUSec",
            "t",
            |m, u| m[u].scope().runtime_max_usec,
            CONST
        ),
        unit_property!(
            "RuntimeRandomizedExtraUSec",
            "t",
            |m, u| m[u].scope().runtime_rand_extra_usec,
            CONST
        ),
        unit_property!(
            "OOMPolicy",
            "s",
            |m, u| m[u].scope().oom_policy.map(OomPolicy::as_str),
            CONST
        ),
        BusVtable::signal("RequestStop", &[], 0),
        unit_method!(
            "Abandon",
            [],
            [],
            bus_scope_method_abandon,
            SD_BUS_VTABLE_UNPRIVILEGED
        ),
    ],
);

fn bus_scope_attach_pid(
    m: &mut Manager,
    u: UnitIdx,
    pidref: &PidRef,
    flags: UnitWriteFlags,
) -> BusResult {
    unit_pid_attachable(m, u, pidref)?;
    if !flags.is_noop() {
        unit_watch_pidref(m, u, pidref, false)?;
    }
    Ok(())
}

fn bus_scope_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;
    match name {
        "TimeoutStopUSec" => bus_set_transient_usec(m, u, name, message, flags, |u, v| {
            u.scope_mut().timeout_stop_usec = v
        }),
        "RuntimeMaxUSec" => bus_set_transient_usec(m, u, name, message, flags, |u, v| {
            u.scope_mut().runtime_max_usec = v
        }),
        "RuntimeRandomizedExtraUSec" => {
            bus_set_transient_usec(m, u, name, message, flags, |u, v| {
                u.scope_mut().runtime_rand_extra_usec = v
            })
        }
        "OOMPolicy" => bus_set_transient_parse(
            m,
            u,
            name,
            message,
            flags,
            OomPolicy::from_string,
            |u, v| u.scope_mut().oom_policy = Some(v),
        ),

        "PIDs" => {
            let pids: Vec<u32> = message.read()?;
            let mut sender = None;
            for upid in &pids {
                if *upid == 0 {
                    if sender.is_none() {
                        sender = Some(bus_query_sender_pidref(message)?);
                    }
                    if let Some(sender) = &sender {
                        bus_scope_attach_pid(m, u, sender, flags)?;
                    }
                } else {
                    bus_scope_attach_pid(m, u, &pidref_set_pid(*upid as libc::pid_t)?, flags)?;
                }
            }
            if pids.is_empty() {
                Err(Errno::EINVAL.into())
            } else {
                Ok(true)
            }
        }

        "PIDFDs" => {
            let fds: Vec<BorrowedFd<'_>> = message.read()?;
            for fd in &fds {
                bus_scope_attach_pid(m, u, &pidref_set_pidfd(*fd)?, flags)?;
            }
            if fds.is_empty() {
                Err(Errno::EINVAL.into())
            } else {
                Ok(true)
            }
        }

        "Controller" => {
            // Peers of a direct connection have neither a service nor a unique name.
            if message.bus() != m.bus.api_bus {
                return Err(Error::new(
                    SD_BUS_ERROR_NOT_SUPPORTED,
                    "Sorry, Controller= logic only supported via the bus.",
                ));
            }

            let controller: &str = message.read()?;
            if !controller.is_empty() && !service_name_is_valid(controller) {
                let text = format!("Controller '{controller}' is not a valid bus name.");
                return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, text));
            }
            if !flags.is_noop() {
                m[u].scope_mut().controller = empty_to_null(Some(controller)).map(Into::into);
            }
            Ok(true)
        }

        _ => Ok(false),
    }
}

pub fn bus_scope_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if bus_cgroup_set_property(m, u, name, message, flags)? {
        return Ok(true);
    }

    // PIDs are accepted as long as the scope is being created.
    if m[u].load_state == UnitLoadState::Stub {
        if bus_scope_set_transient_property(m, u, name, message, flags)?
            || bus_kill_context_set_transient_property(m, u, name, message, flags)?
        {
            return Ok(true);
        }
        match name {
            "User" => {
                return bus_set_transient_user_relaxed(m, u, name, message, flags, |u, v| {
                    u.scope_mut().user = v
                });
            }
            "Group" => {
                return bus_set_transient_user_relaxed(m, u, name, message, flags, |u, v| {
                    u.scope_mut().group = v
                });
            }
            _ => (),
        }
    }
    Ok(false)
}

pub fn bus_scope_commit_properties(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let _ = unit_realize_cgroup(m, u);
    Ok(())
}

/// Asks the controller to stop the scope. Returns false if there is none.
pub fn bus_scope_send_request_stop(m: &mut Manager, u: UnitIdx) -> sd_basic::Result<bool> {
    let Some(controller) = &m[u].scope().controller else {
        return Ok(false);
    };
    let bus = m.bus.api_bus.as_ref().ok_or(Errno::EINVAL)?;
    let path = unit_dbus_path(m, u);
    bus.emit_signal_to(
        Some(controller),
        &path,
        "org.freedesktop.systemd1.Scope",
        "RequestStop",
        &(),
    )?;
    Ok(true)
}

/// Called when the controller has left the bus, by `bus_event`.
pub fn on_controller_gone(m: &mut Manager, u: UnitIdx) {
    if let Some(controller) = m[u].scope_mut().controller.take() {
        log_unit_debug!(m, u, "Controller {controller} disappeared from bus.");
        unit_add_to_dbus_queue(m, u);
    }
    m[u].scope_mut().controller_track = None;
}

pub fn bus_scope_track_controller(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let s = m[u].scope();
    let Some(controller) = s
        .controller
        .clone()
        .filter(|_| s.controller_track.is_none())
    else {
        return Ok(());
    };
    let bus = m.bus.api_bus.clone().ok_or(Errno::EINVAL)?;

    let owner = BusTrackOwner::ScopeController(u);
    bus_track_new(m, &bus, owner, false)?;
    if let Err(e) = bus_track_add_name(m, owner, &controller) {
        m[u].scope_mut().controller_track = None;
        return Err(e);
    }
    Ok(())
}
