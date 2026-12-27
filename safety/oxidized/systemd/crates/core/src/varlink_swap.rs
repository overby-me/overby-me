//! `src/core/varlink-swap.c`

use sd_basic::Result;
use sd_varlink::json::{Builder, Value};

use crate::manager::Manager;
use crate::swap::{SwapExecCommand, swap_get_options, swap_get_priority};
use crate::unit::UnitIdx;
use crate::varlink_common::exec_command_build_json;

pub fn swap_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let s = m[u].swap();
    let exec_command = |c: SwapExecCommand| exec_command_build_json(&s.exec_command[c as usize]);
    Ok(Builder::new()
        .string("What", s.what.as_deref())
        .integer_non_negative("Priority", swap_get_priority(s))
        .string_non_empty("Options", swap_get_options(s))
        .finite_usec("TimeoutUSec", s.timeout_usec)
        .non_null("ExecActivate", exec_command(SwapExecCommand::Activate))
        .non_null("ExecDeactivate", exec_command(SwapExecCommand::Deactivate))
        .build())
}

pub fn swap_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let s = m[u].swap();
    Ok(Builder::new()
        .pidref_non_null("ControlPID", &s.control_pid)?
        .enumeration("Result", s.result.as_str())
        .enumeration("CleanResult", s.clean_result.as_str())
        .non_null("UID", m[u].ref_uid)
        .non_null("GID", m[u].ref_gid)
        .build())
}
