//! `src/core/dbus-mount.c`

use sd_basic::fstab_util::fstab_node_to_udev_node;
use sd_basic::unit_def::UnitLoadState;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message};

use crate::cgroup::unit_realize_cgroup;
use crate::dbus_cgroup::bus_cgroup_set_property;
use crate::dbus_execute::{bus_exec_context_set_transient_property, bus_property_get_exec_command};
use crate::dbus_kill::bus_kill_context_set_transient_property;
use crate::dbus_util::{
    BusVtable, bus_set_transient_bool, bus_set_transient_mode_t, bus_set_transient_path,
    bus_set_transient_string, bus_set_transient_usec_fix_0, unit_property,
};
use crate::manager::Manager;
use crate::mount::{
    MountExecCommand, mount_get_fstype, mount_get_options_escaped, mount_get_what_escaped,
    mount_get_where_escaped,
};
use crate::unit::{UnitIdx, UnitWriteFlags, unit_write_setting};

macro_rules! exec_command {
    ($name:literal, $command:ident) => {
        unit_property!(
            $name,
            "a(sasbttttuii)",
            |m, u, reply| bus_property_get_exec_command(
                reply,
                &m[u].mount().exec_command[MountExecCommand::$command as usize]
            ),
            EMITS_INVALIDATION
        )
    };
}

pub static BUS_MOUNT_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!(
            "Where",
            "s",
            |m, u| mount_get_where_escaped(m[u].mount()),
            CONST
        ),
        unit_property!(
            "What",
            "s",
            |m, u| mount_get_what_escaped(m[u].mount()),
            EMITS_CHANGE
        ),
        unit_property!(
            "Options",
            "s",
            |m, u| mount_get_options_escaped(m[u].mount()),
            EMITS_CHANGE
        ),
        unit_property!(
            "Type",
            "s",
            |m, u| mount_get_fstype(m[u].mount()),
            EMITS_CHANGE
        ),
        unit_property!("TimeoutUSec", "t", |m, u| m[u].mount().timeout_usec, CONST),
        unit_property!(
            "ControlPID",
            "u",
            |m, u| m[u].mount().control_pid.pid as u32,
            EMITS_CHANGE
        ),
        unit_property!(
            "DirectoryMode",
            "u",
            |m, u| m[u].mount().directory_mode,
            CONST
        ),
        unit_property!(
            "SloppyOptions",
            "b",
            |m, u| m[u].mount().sloppy_options,
            CONST
        ),
        unit_property!("LazyUnmount", "b", |m, u| m[u].mount().lazy_unmount, CONST),
        unit_property!(
            "ForceUnmount",
            "b",
            |m, u| m[u].mount().force_unmount,
            CONST
        ),
        unit_property!(
            "ReadWriteOnly",
            "b",
            |m, u| m[u].mount().read_write_only,
            CONST
        ),
        unit_property!(
            "Result",
            "s",
            |m, u| m[u].mount().result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "ReloadResult",
            "s",
            |m, u| m[u].mount().reload_result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "CleanResult",
            "s",
            |m, u| m[u].mount().clean_result.as_str(),
            EMITS_CHANGE
        ),
        unit_property!(
            "UID",
            "u",
            |m, u| m[u].ref_uid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        unit_property!(
            "GID",
            "u",
            |m, u| m[u].ref_gid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        exec_command!("ExecMount", Mount),
        exec_command!("ExecUnmount", Unmount),
        exec_command!("ExecRemount", Remount),
    ],
);

fn bus_mount_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! set {
        ($set:ident, $($field:tt)+) => {
            $set(m, u, name, message, flags, |u, v| u.mount_mut().$($field)+ = v)
        };
    }

    match name {
        "Where" => set!(bus_set_transient_path, mount_where),
        "What" => {
            let v: &str = message.read()?;
            let path = (!v.is_empty()).then(|| fstab_node_to_udev_node(v));

            // Not path_is_valid(): this need not be a path.
            if let Some(path) = &path
                && path.len() >= libc::PATH_MAX as usize
            {
                let text = format!("Resolved What={path} too long");
                return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, text));
            }

            if !flags.is_noop() {
                let setting = format!("What={}", path.as_deref().unwrap_or(""));
                m[u].mount_mut().parameters_fragment.what = path;
                let _ = unit_write_setting(
                    m,
                    u,
                    flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                    name,
                    &setting,
                );
            }
            Ok(true)
        }
        "Options" => set!(bus_set_transient_string, parameters_fragment.options),
        "Type" => set!(bus_set_transient_string, parameters_fragment.fstype),
        "TimeoutUSec" => set!(bus_set_transient_usec_fix_0, timeout_usec),
        "DirectoryMode" => set!(bus_set_transient_mode_t, directory_mode),
        "SloppyOptions" => set!(bus_set_transient_bool, sloppy_options),
        "LazyUnmount" => set!(bus_set_transient_bool, lazy_unmount),
        "ForceUnmount" => set!(bus_set_transient_bool, force_unmount),
        "ReadWriteOnly" => set!(bus_set_transient_bool, read_write_only),
        _ => Ok(false),
    }
}

pub fn bus_mount_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if bus_cgroup_set_property(m, u, name, message, flags)? {
        return Ok(true);
    }
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return Ok(
            bus_mount_set_transient_property(m, u, name, message, flags)?
                || bus_exec_context_set_transient_property(m, u, name, message, flags)?
                || bus_kill_context_set_transient_property(m, u, name, message, flags)?,
        );
    }
    Ok(false)
}

pub fn bus_mount_commit_properties(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let _ = unit_realize_cgroup(m, u);
    Ok(())
}
