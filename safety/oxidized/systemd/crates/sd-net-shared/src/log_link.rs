//! `log-link.h`: messages that carry the name of a network interface.

use std::fmt::{self, Display};

use sd_basic::log::{Cause, Record, log_dispatch, log_enabled};

/// Behind the macros.
pub fn log_interface_internal(
    ifname: &str,
    level: i32,
    cause: impl Into<Cause>,
    (file, line, func): (&'static str, u32, &'static str),
    message: fmt::Arguments<'_>,
) {
    if !log_enabled(level) {
        return;
    }
    let cause = cause.into();
    let message = cause.describe(message);
    log_dispatch(&Record {
        level,
        error: cause.errno().map_or(0, |e| e as i32),
        file,
        line,
        func,
        prefix: Some(ifname),
        message: &message,
        fields: &[("INTERFACE", &ifname as &dyn Display)],
        extra: &[],
    });
}

/// `log_link_full!(link, level, "format", args...)`, for anything that has a string called `ifname`.
#[macro_export]
macro_rules! log_link_full {
    ($link:expr, $level:expr, $($arg:tt)+) => {
        $crate::log_interface_internal(
            &$link.ifname, $level, None, (file!(), line!(), module_path!()), format_args!($($arg)+))
    };
}

/// Appends the description of the error, and evaluates to it.
#[macro_export]
macro_rules! log_link_full_errno {
    ($link:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_interface_internal(
            &$link.ifname, $level, Some(error), (file!(), line!(), module_path!()), format_args!($($arg)+));
        error
    }};
}

#[macro_export]
macro_rules! log_link_debug {
    ($link:expr, $($arg:tt)+) => { $crate::log_link_full!($link, sd_basic::log::LOG_DEBUG, $($arg)+) };
}
#[macro_export]
macro_rules! log_link_info {
    ($link:expr, $($arg:tt)+) => { $crate::log_link_full!($link, sd_basic::log::LOG_INFO, $($arg)+) };
}
#[macro_export]
macro_rules! log_link_warning {
    ($link:expr, $($arg:tt)+) => { $crate::log_link_full!($link, sd_basic::log::LOG_WARNING, $($arg)+) };
}
#[macro_export]
macro_rules! log_link_error {
    ($link:expr, $($arg:tt)+) => { $crate::log_link_full!($link, sd_basic::log::LOG_ERR, $($arg)+) };
}
#[macro_export]
macro_rules! log_link_debug_errno {
    ($link:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_link_full_errno!($link, sd_basic::log::LOG_DEBUG, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_link_info_errno {
    ($link:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_link_full_errno!($link, sd_basic::log::LOG_INFO, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_link_warning_errno {
    ($link:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_link_full_errno!($link, sd_basic::log::LOG_WARNING, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_link_error_errno {
    ($link:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_link_full_errno!($link, sd_basic::log::LOG_ERR, $e, $($arg)+)
    };
}

/// Only sets `ERRNO=`, for messages that do not say what the error is. Evaluates to it.
#[macro_export]
macro_rules! log_link_full_errno_field {
    ($link:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_interface_internal(
            &$link.ifname, $level, sd_basic::log::Cause::Field(error), (file!(), line!(), module_path!()),
            format_args!($($arg)+));
        error
    }};
}
#[macro_export]
macro_rules! log_link_error_errno_field {
    ($link:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_link_full_errno_field!($link, sd_basic::log::LOG_ERR, $e, $($arg)+)
    };
}
