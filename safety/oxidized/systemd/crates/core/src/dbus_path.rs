//! `src/core/dbus-path.c`

use sd_basic::path_util::{path_is_absolute, path_simplify};
use sd_basic::unit_def::UnitLoadState;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message};

use crate::dbus_util::{
    BusVtable, bus_property_get_triggered_unit, bus_set_transient_bool, bus_set_transient_mode_t,
    bus_set_transient_unsigned, bus_set_transient_usec, unit_property,
};
use crate::manager::Manager;
use crate::path::{PathSpec, PathType, path_free_specs};
use crate::unit::{UnitIdx, UnitWriteFlags, unit_write_setting};

fn property_get_paths(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let paths: Vec<_> = m[u]
        .path()
        .specs
        .iter()
        .map(|s| (s.kind.as_str(), &s.path))
        .collect();
    Ok(reply.append(&paths)?)
}

pub static BUS_PATH_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!("Unit", "s", bus_property_get_triggered_unit, CONST),
        unit_property!("Paths", "a(ss)", property_get_paths, CONST),
        unit_property!(
            "MakeDirectory",
            "b",
            |m, u| m[u].path().make_directory,
            CONST
        ),
        unit_property!(
            "DirectoryMode",
            "u",
            |m, u| m[u].path().directory_mode,
            CONST
        ),
        unit_property!(
            "Result",
            "s",
            |m, u| m[u].path().result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "TriggerLimitIntervalUSec",
            "t",
            |m, u| m[u].path().trigger_limit.interval,
            CONST
        ),
        unit_property!(
            "TriggerLimitBurst",
            "u",
            |m, u| m[u].path().trigger_limit.burst,
            CONST
        ),
    ],
);

fn bus_set_transient_paths(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let invalid = |s: String| Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, s));

    let paths: Vec<(&str, &str)> = message.read()?;
    for (type_name, path) in &paths {
        let Some(kind) = PathType::from_string(type_name) else {
            return invalid(format!("Unknown path type: {type_name}"));
        };
        if path.is_empty() {
            return invalid(format!("Path in {type_name} is empty"));
        }
        if !path_is_absolute(path) {
            return invalid(format!("Path in {type_name} is not absolute: {path}"));
        }

        if !flags.is_noop() {
            m[u].path_mut()
                .specs
                .insert(0, PathSpec::new(kind, path_simplify(path)));
            let setting = format!("{type_name}={path}");
            let _ = unit_write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    if paths.is_empty() && !flags.is_noop() {
        path_free_specs(m, u);
        let _ = unit_write_setting(m, u, flags, name, "PathExists=");
    }
    Ok(true)
}

fn bus_path_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;
    match name {
        "MakeDirectory" => bus_set_transient_bool(m, u, name, message, flags, |u, v| {
            u.path_mut().make_directory = v
        }),
        "DirectoryMode" => bus_set_transient_mode_t(m, u, name, message, flags, |u, v| {
            u.path_mut().directory_mode = v
        }),
        "Paths" => bus_set_transient_paths(m, u, name, message, flags),
        "TriggerLimitBurst" => bus_set_transient_unsigned(m, u, name, message, flags, |u, v| {
            u.path_mut().trigger_limit.burst = v
        }),
        "TriggerLimitIntervalUSec" => bus_set_transient_usec(m, u, name, message, flags, |u, v| {
            u.path_mut().trigger_limit.interval = v
        }),
        _ => Ok(false),
    }
}

pub fn bus_path_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return bus_path_set_transient_property(m, u, name, message, flags);
    }
    Ok(false)
}
