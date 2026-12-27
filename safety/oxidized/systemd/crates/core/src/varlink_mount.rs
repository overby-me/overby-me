//! `src/core/varlink-mount.c`

use sd_basic::Result;
use sd_varlink::json::{Builder, Value};

use crate::manager::Manager;
use crate::mount::{
    MountExecCommand, mount_get_fstype, mount_get_options_escaped, mount_get_what_escaped,
    mount_get_where_escaped,
};
use crate::unit::UnitIdx;
use crate::varlink_common::exec_command_build_json;

pub fn mount_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let mount = m[u].mount();
    let exec_command =
        |c: MountExecCommand| exec_command_build_json(&mount.exec_command[c as usize]);
    Ok(Builder::new()
        .string_non_empty("What", mount_get_what_escaped(mount).as_str())
        .string_non_empty("Where", mount_get_where_escaped(mount).as_str())
        .string_non_empty("Type", mount_get_fstype(mount))
        .string_non_empty("Options", mount_get_options_escaped(mount).as_str())
        .boolean("SloppyOptions", mount.sloppy_options)
        .boolean("LazyUnmount", mount.lazy_unmount)
        .boolean("ReadWriteOnly", mount.read_write_only)
        .boolean("ForceUnmount", mount.force_unmount)
        .unsigned("DirectoryMode", mount.directory_mode)
        .finite_usec("TimeoutUSec", mount.timeout_usec)
        .non_null("ExecMount", exec_command(MountExecCommand::Mount))
        .non_null("ExecUnmount", exec_command(MountExecCommand::Unmount))
        .non_null("ExecRemount", exec_command(MountExecCommand::Remount))
        .build())
}

pub fn mount_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let mount = m[u].mount();
    Ok(Builder::new()
        .pidref_non_null("ControlPID", &mount.control_pid)?
        .enumeration("Result", mount.result.as_str())
        .enumeration("ReloadResult", mount.reload_result.as_str())
        .enumeration("CleanResult", mount.clean_result.as_str())
        .non_null("UID", m[u].ref_uid)
        .non_null("GID", m[u].ref_gid)
        .build())
}
