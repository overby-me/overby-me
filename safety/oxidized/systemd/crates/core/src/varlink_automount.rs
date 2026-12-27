//! `src/core/varlink-automount.c`

use sd_basic::Result;
use sd_varlink::json::{Builder, Value};

use crate::manager::Manager;
use crate::unit::UnitIdx;

pub fn automount_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let a = m[u].automount();
    Ok(Builder::new()
        .string_non_empty("Where", a.mount_where.as_deref())
        .string_non_empty("ExtraOptions", a.extra_options.as_deref())
        .unsigned("DirectoryMode", a.directory_mode)
        .finite_usec("TimeoutIdleUSec", a.timeout_idle_usec)
        .build())
}

pub fn automount_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    Ok(Builder::new()
        .enumeration("Result", m[u].automount().result.as_str())
        .build())
}
