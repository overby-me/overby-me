//! `src/core/varlink-common.c`: JSON that several of the interfaces use.
//!
//! Upstream's callbacks return null for "leave the field out". Here that is [`Value::Null`],
//! to be passed to [`Builder::non_null`].

use indexmap::IndexSet;
use libc::{RLIM_INFINITY, rlimit};
use sd_basic::cpu_set_util::{CpuSet, cpu_set_to_dbus};
use sd_basic::pidref::PidRef;
use sd_basic::rlimit_util::{RLIMIT_MAX, getrlimit, rlimit_to_string};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bus::names::{
    BUS_ERROR_BAD_UNIT_SETTING, BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_ONLY_BY_DEPENDENCY,
    BUS_ERROR_SHUTTING_DOWN, BUS_ERROR_UNIT_EXISTS,
};
use sd_varlink::json::{self, Builder, Value};

use crate::execute::{ExecCommand, ExecCommandFlags, ExecStatus};
use crate::varlink::VarlinkLink;
use crate::varlink_unit::{
    VARLINK_ERROR_UNIT_BAD_SETTING, VARLINK_ERROR_UNIT_DBUS_SHUTTING_DOWN,
    VARLINK_ERROR_UNIT_NO_SUCH_UNIT, VARLINK_ERROR_UNIT_ONLY_BY_DEPENDENCY,
    VARLINK_ERROR_UNIT_UNIT_EXISTS,
};

pub fn varlink_error_id_from_bus_error(e: &sd_bus::Error) -> Option<&'static str> {
    Some(match e.name.as_str() {
        BUS_ERROR_NO_SUCH_UNIT => VARLINK_ERROR_UNIT_NO_SUCH_UNIT,
        BUS_ERROR_ONLY_BY_DEPENDENCY => VARLINK_ERROR_UNIT_ONLY_BY_DEPENDENCY,
        BUS_ERROR_SHUTTING_DOWN => VARLINK_ERROR_UNIT_DBUS_SHUTTING_DOWN,
        BUS_ERROR_UNIT_EXISTS => VARLINK_ERROR_UNIT_UNIT_EXISTS,
        BUS_ERROR_BAD_UNIT_SETTING => VARLINK_ERROR_UNIT_BAD_SETTING,
        _ => return None,
    })
}

/// Always fails, like [`VarlinkLink::error`].
pub fn varlink_reply_bus_error(link: &VarlinkLink, e: &sd_bus::Error) -> Result {
    match varlink_error_id_from_bus_error(e) {
        Some(error_id) => link.error(error_id, Value::Null),
        None => link.error_errno(e.errno()),
    }
}

/// The errno of an error that was sent, for functions that return something else in case of success.
pub fn varlink_error_sent<T>(r: Result) -> Result<T> {
    // VarlinkLink::error() and its variants never return Ok. EBADR is what errors have that stand
    // for no errno.
    r.and(Err(Errno::EBADR))
}

/// A list with an entry for each of `items`, null if there are none.
pub fn list_build_json<T>(items: impl IntoIterator<Item = T>, f: impl Fn(T) -> Value) -> Value {
    let v: Vec<Value> = items.into_iter().map(f).collect();
    if v.is_empty() {
        Value::Null
    } else {
        Value::Array(v)
    }
}

/// `JSON_BUILD_STRING_SET()`, which sorts.
pub fn string_set_build_json(set: &IndexSet<String>) -> Value {
    let mut l: Vec<&String> = set.iter().collect();
    l.sort_unstable();
    json::strv(l)
}

/// The current limit of this process if there is no configured one. Null if there is no limit.
pub fn rlimit_build_json(resource: u32, rl: Option<&rlimit>) -> Value {
    let rl = match rl.copied().map_or_else(|| getrlimit(resource), Ok) {
        Ok(rl) => rl,
        Err(e) => {
            let name = rlimit_to_string(resource).unwrap_or_default();
            log_debug_errno!(e, "Failed to getrlimit({name}), ignoring");
            return Value::Null;
        }
    };
    if rl.rlim_cur == RLIM_INFINITY && rl.rlim_max == RLIM_INFINITY {
        return Value::Null;
    }
    Builder::new()
        .unsigned_not_equal("soft", rl.rlim_cur, RLIM_INFINITY)
        .unsigned_not_equal("hard", rl.rlim_max, RLIM_INFINITY)
        .build()
}

pub fn rlimit_table_build_json(rl: &[Option<rlimit>; RLIMIT_MAX]) -> Value {
    (0..)
        .zip(rl)
        .fold(Builder::new(), |b, (i, rl)| {
            b.non_null(
                rlimit_to_string(i).unwrap_or_default(),
                rlimit_build_json(i, rl.as_ref()),
            )
        })
        .build()
}

/// The bytes of the mask, as on D-Bus.
pub fn cpuset_build_json(cpuset: &CpuSet) -> Value {
    let array = cpu_set_to_dbus(cpuset);
    if array.is_empty() {
        Value::Null
    } else {
        json::byte_array(&array)
    }
}

pub fn exec_command_build_json(cmd: &ExecCommand) -> Value {
    if cmd.path.is_empty() {
        return Value::Null;
    }
    let flag = |f| cmd.flags.contains(f);
    Builder::new()
        .string("path", cmd.path.as_str())
        .strv_non_empty("arguments", &cmd.argv)
        .boolean("ignoreFailure", flag(ExecCommandFlags::IGNORE_FAILURE))
        .boolean("privileged", flag(ExecCommandFlags::FULLY_PRIVILEGED))
        .boolean("noSetuid", flag(ExecCommandFlags::NO_SETUID))
        .boolean("noEnvExpand", flag(ExecCommandFlags::NO_ENV_EXPAND))
        .boolean("viaShell", flag(ExecCommandFlags::VIA_SHELL))
        .build()
}

pub fn exec_command_list_build_json(list: &[ExecCommand]) -> Value {
    list_build_json(list, exec_command_build_json)
}

pub fn exec_command_status_build_json(status: &ExecStatus) -> Result<Value> {
    if status.pid <= 0 {
        return Ok(Value::Null);
    }
    let pid = json::json_variant_new_pidref(&PidRef::from_pid(status.pid))?;
    Ok(Builder::new()
        .pair("PID", pid)
        .dual_timestamp_non_null("StartTimestamp", &status.start_timestamp)
        .dual_timestamp_non_null("ExitTimestamp", &status.exit_timestamp)
        .dual_timestamp_non_null("HandoffTimestamp", &status.handoff_timestamp)
        .pair_condition(status.code > 0, "Code", status.code)
        .pair_condition(status.code > 0, "Status", status.status)
        .build())
}

/// The entries correspond to those of [`exec_command_list_build_json`], with null for a command
/// that did not run yet.
pub fn exec_command_status_list_build_json(list: &[ExecCommand]) -> Result<Value> {
    let v = list
        .iter()
        .map(|c| exec_command_status_build_json(&c.exec_status))
        .collect::<Result<Vec<_>>>()?;
    Ok(if v.iter().all(Value::is_null) {
        Value::Null
    } else {
        Value::Array(v)
    })
}

/// For values that may not be available: `ENODATA` and the maximum mean that.
pub fn counter_build_json(name: &str, value: Result<u64>) -> Result<Value> {
    match value {
        Ok(u64::MAX) | Err(Errno::ENODATA) => Ok(Value::Null),
        Ok(value) => Ok(Value::from(value)),
        Err(e) => Err(log_debug_errno!(e, "Failed to get value for '{name}'")),
    }
}
