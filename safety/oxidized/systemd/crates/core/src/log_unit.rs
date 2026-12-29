//! Logging about a unit: messages carry its name, invocation ID and extra
//! fields, and are subject to its own maximum level.

use std::fmt::{self, Display};

use sd_basic::log::{
    Cause, LOG_DEBUG, LogContext, Record, log_dispatch, log_get_max_level, log_pri,
};

use crate::manager::Manager;
use crate::unit::{Unit, UnitIdx};

/// `unit_get_log_level_max()`
pub fn unit_get_log_level_max(u: &Unit) -> i32 {
    if u.debug_invocation {
        return LOG_DEBUG;
    }
    u.exec_context
        .as_ref()
        .and_then(|c| c.log_level_max)
        .unwrap_or_else(log_get_max_level)
}

/// `unit_log_level_test()`
pub fn unit_log_level_test(u: &Unit, level: i32) -> bool {
    log_pri(level) <= unit_get_log_level_max(u)
}

/// The field that names a unit, `unit_log_field()`.
pub fn unit_log_field(m: &Manager) -> &'static str {
    if m.is_system() { "UNIT" } else { "USER_UNIT" }
}

/// `unit_invocation_log_field()`
pub fn unit_invocation_log_field(m: &Manager) -> &'static str {
    if m.is_system() {
        "INVOCATION_ID"
    } else {
        "USER_INVOCATION_ID"
    }
}

/// `LOG_CONTEXT_PUSH_UNIT()`: adds the fields of the unit to all messages, not only to those made with
/// the macros below, until the result is dropped. For child processes that act for a unit.
pub fn log_context_push_unit(m: &Manager, u: UnitIdx) -> LogContext {
    let unit = &m[u];
    let mut fields = vec![
        format!("{}={}", unit_log_field(m), unit.id).into_bytes(),
        format!("{}={}", unit_invocation_log_field(m), unit.invocation_id).into_bytes(),
    ];
    fields.extend(
        unit.exec_context
            .iter()
            .flat_map(|c| c.log_extra_fields.iter().cloned()),
    );
    LogContext::push(fields)
}

/// Behind the macros. With `prefix` the message starts with the unit name.
#[allow(clippy::too_many_arguments)]
pub fn log_unit_internal(
    m: &Manager,
    u: UnitIdx,
    prefix: bool,
    level: i32,
    cause: impl Into<Cause>,
    (file, line, func): (&'static str, u32, &'static str),
    fields: &[(&str, &dyn Display)],
    message: fmt::Arguments<'_>,
) {
    let unit = &m[u];
    if !unit_log_level_test(unit, level) {
        return;
    }
    let cause = cause.into();
    let message = cause.describe(message);
    let invocation_id = unit.invocation_id.to_string();
    let mut all: Vec<(&str, &dyn Display)> = vec![(unit_log_field(m), &unit.id)];
    if !unit.invocation_id.is_null() {
        all.push((unit_invocation_log_field(m), &invocation_id));
    }
    all.extend_from_slice(fields);
    log_dispatch(&Record {
        level,
        error: cause.errno().map_or(0, |e| e as i32),
        file,
        line,
        func,
        prefix: prefix.then_some(unit.id.as_str()),
        message: &message,
        fields: &all,
        extra: unit
            .exec_context
            .as_ref()
            .map_or(&[], |c| &c.log_extra_fields),
    });
}

/// `log_unit_full!(m, u, level, "format", args...)`
#[macro_export]
macro_rules! log_unit_full {
    ($m:expr, $u:expr, $level:expr, $($arg:tt)+) => {
        $crate::log_unit::log_unit_internal(
            &*$m, $u, true, $level, None, (file!(), line!(), module_path!()), &[], format_args!($($arg)+))
    };
}

/// Appends the description of the error, and evaluates to it.
#[macro_export]
macro_rules! log_unit_full_errno {
    ($m:expr, $u:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_unit::log_unit_internal(
            &*$m, $u, true, $level, Some(error), (file!(), line!(), module_path!()), &[], format_args!($($arg)+));
        error
    }};
}

/// Only sets `ERRNO=`, for messages without the description of the error. Evaluates to the error.
#[macro_export]
macro_rules! log_unit_full_errno_field {
    ($m:expr, $u:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_unit::log_unit_internal(
            &*$m, $u, true, $level, sd_basic::log::Cause::Field(error), (file!(), line!(), module_path!()), &[],
            format_args!($($arg)+));
        error
    }};
}

/// `log_unit_struct!(m, u, level, ["FIELD" => value, ...], "format", args...)`.
/// The message has to name the unit by itself.
#[macro_export]
macro_rules! log_unit_struct {
    ($m:expr, $u:expr, $level:expr, [$($name:expr => $value:expr),* $(,)?], $($arg:tt)+) => {
        $crate::log_unit::log_unit_internal(
            &*$m, $u, false, $level, None, (file!(), line!(), module_path!()), &[$(($name, &$value)),*],
            format_args!($($arg)+))
    };
}

#[macro_export]
macro_rules! log_unit_debug {
    ($m:expr, $u:expr, $($arg:tt)+) => { $crate::log_unit_full!($m, $u, sd_basic::log::LOG_DEBUG, $($arg)+) };
}
#[macro_export]
macro_rules! log_unit_info {
    ($m:expr, $u:expr, $($arg:tt)+) => { $crate::log_unit_full!($m, $u, sd_basic::log::LOG_INFO, $($arg)+) };
}
#[macro_export]
macro_rules! log_unit_notice {
    ($m:expr, $u:expr, $($arg:tt)+) => { $crate::log_unit_full!($m, $u, sd_basic::log::LOG_NOTICE, $($arg)+) };
}
#[macro_export]
macro_rules! log_unit_warning {
    ($m:expr, $u:expr, $($arg:tt)+) => { $crate::log_unit_full!($m, $u, sd_basic::log::LOG_WARNING, $($arg)+) };
}
#[macro_export]
macro_rules! log_unit_error {
    ($m:expr, $u:expr, $($arg:tt)+) => { $crate::log_unit_full!($m, $u, sd_basic::log::LOG_ERR, $($arg)+) };
}
#[macro_export]
macro_rules! log_unit_debug_errno {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno!($m, $u, sd_basic::log::LOG_DEBUG, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_info_errno {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno!($m, $u, sd_basic::log::LOG_INFO, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_notice_errno {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno!($m, $u, sd_basic::log::LOG_NOTICE, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_warning_errno {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno!($m, $u, sd_basic::log::LOG_WARNING, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_error_errno {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno!($m, $u, sd_basic::log::LOG_ERR, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_debug_errno_field {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno_field!($m, $u, sd_basic::log::LOG_DEBUG, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_notice_errno_field {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno_field!($m, $u, sd_basic::log::LOG_NOTICE, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_warning_errno_field {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno_field!($m, $u, sd_basic::log::LOG_WARNING, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_unit_error_errno_field {
    ($m:expr, $u:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_unit_full_errno_field!($m, $u, sd_basic::log::LOG_ERR, $e, $($arg)+)
    };
}
