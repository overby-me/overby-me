//! `src/core/varlink-scope.c`

use sd_basic::Result;
use sd_varlink::json::{Builder, Value};

use crate::manager::Manager;
use crate::unit::{OomPolicy, UnitIdx};

pub fn scope_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let s = m[u].scope();
    Ok(Builder::new()
        .enumeration("OOMPolicy", s.oom_policy.map(OomPolicy::as_str))
        .finite_usec_non_zero("RuntimeMaxUSec", s.runtime_max_usec)
        .finite_usec_non_zero("RuntimeRandomizedExtraUSec", s.runtime_rand_extra_usec)
        .finite_usec("TimeoutStopUSec", s.timeout_stop_usec)
        .build())
}

pub fn scope_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    Ok(Builder::new()
        .enumeration("Result", m[u].scope().result.as_str())
        .build())
}
