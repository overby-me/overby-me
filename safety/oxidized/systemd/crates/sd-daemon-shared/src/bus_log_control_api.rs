//! `src/shared/bus-log-control-api.c`: `org.freedesktop.LogControl1`, which all daemons have.

use sd_basic::log::{
    LogTarget, log_get_max_level, log_get_target, log_level_from_string, log_level_to_string,
    log_set_max_level, log_set_target_and_open, program_name,
};
use sd_basic::log_info;
use sd_bus::bus_objects::VtableEntry;
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message, Vtable};

use crate::bus_object::BusObjectImplementation;

fn bus_property_get_log_level<M, O>(_: &mut M, _: &O, reply: &mut Message) -> BusResult {
    let level = log_get_max_level();
    let name = log_level_to_string(level).map_or_else(|| level.to_string(), Into::into);
    Ok(reply.append(name.as_str())?)
}

fn bus_property_set_log_level<M, O>(_: &mut M, _: &O, value: &Message) -> BusResult {
    let t: &str = value.read()?;
    let level = log_level_from_string(t).ok_or_else(|| {
        Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            format!("Invalid log level '{t}'"),
        )
    })?;
    log_info!("Setting log level to {t}.");
    log_set_max_level(level);
    Ok(())
}

fn bus_property_get_log_target<M, O>(_: &mut M, _: &O, reply: &mut Message) -> BusResult {
    Ok(reply.append(log_get_target().as_str())?)
}

fn bus_property_set_log_target<M, O>(_: &mut M, _: &O, value: &Message) -> BusResult {
    let t: &str = value.read()?;
    let target = LogTarget::from_string(t).ok_or_else(|| {
        Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            format!("Invalid log target '{t}'"),
        )
    })?;
    log_info!("Setting log target to {}.", target.as_str());
    log_set_target_and_open(target);
    Ok(())
}

fn bus_property_get_syslog_identifier<M, O>(_: &mut M, _: &O, reply: &mut Message) -> BusResult {
    Ok(reply.append(program_name().as_str())?)
}

struct LogControl<M, O>(std::marker::PhantomData<(M, O)>);

impl<M: 'static, O: 'static> LogControl<M, O> {
    const ENTRIES: &'static [VtableEntry<M, O>] = &[
        Vtable::writable_property(
            "LogLevel",
            "s",
            bus_property_get_log_level,
            bus_property_set_log_level,
            0,
        ),
        Vtable::writable_property(
            "LogTarget",
            "s",
            bus_property_get_log_target,
            bus_property_set_log_target,
            0,
        ),
        Vtable::property(
            "SyslogIdentifier",
            "s",
            bus_property_get_syslog_identifier,
            0,
        ),
    ];
    const VTABLES: &'static [&'static Vtable<M, O>] = &[&Vtable::new(0, Self::ENTRIES)];
}

/// `log_control_object`, to be listed with the daemon's own objects.
pub const fn log_control_object<M: 'static, O: Clone + 'static>() -> BusObjectImplementation<M, O> {
    BusObjectImplementation {
        path: "/org/freedesktop/LogControl1",
        interface: "org.freedesktop.LogControl1",
        vtables: LogControl::<M, O>::VTABLES,
        fallback_vtables: &[],
        node_enumerator: None,
        manager: false,
        children: &[],
    }
}
