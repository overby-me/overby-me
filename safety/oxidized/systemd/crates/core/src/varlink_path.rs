//! `src/core/varlink-path.c`

use sd_basic::Result;
use sd_varlink::json::{self, Builder, Value};

use crate::manager::Manager;
use crate::unit::UnitIdx;
use crate::varlink_common::list_build_json;

pub fn path_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let p = m[u].path();
    let paths = list_build_json(&p.specs, |k| {
        Builder::new()
            .enumeration("type", k.kind.as_str())
            .string("path", k.path.as_str())
            .build()
    });
    Ok(Builder::new()
        .non_null("Paths", paths)
        .string_non_empty("Unit", m[u].trigger().map(|t| m[t].id.as_str()))
        .boolean("MakeDirectory", p.make_directory)
        .unsigned("DirectoryMode", p.directory_mode)
        .pair("TriggerLimit", json::ratelimit(&p.trigger_limit))
        .build())
}

pub fn path_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    Ok(Builder::new()
        .enumeration("Result", m[u].path().result.as_str())
        .build())
}
