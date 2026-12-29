//! Logging about a device: messages carry its name.

use std::fmt::{self, Display};

use sd_basic::log::{Cause, Record, log_dispatch, log_enabled};

use crate::Device;

/// What fits into the buffer in which upstream formats messages, `LINE_MAX`.
const MESSAGE_MAX: usize = 2047;

/// Behind the macros.
pub fn log_device_internal(
    device: Option<&Device>,
    level: i32,
    cause: impl Into<Cause>,
    (file, line, func): (&'static str, u32, &'static str),
    message: fmt::Arguments<'_>,
) {
    if !log_enabled(level) {
        return;
    }
    let sysname = device.and_then(|d| d.sysname().ok());
    let cause = cause.into();
    let mut message = cause.describe(message);
    message.truncate(message.floor_char_boundary(MESSAGE_MAX));
    let device = sysname.as_ref().map(|s| ("DEVICE", s as &dyn Display));
    log_dispatch(&Record {
        level,
        error: cause.errno().map_or(0, |e| e as i32),
        file,
        line,
        func,
        prefix: sysname.as_deref(),
        message: &message,
        fields: device.as_slice(),
        extra: &[],
    });
}

/// `log_device_full!(device, level, "format", args...)`, where the device is
/// a `&Device` or an `Option<&Device>`.
#[macro_export]
macro_rules! log_device_full {
    ($device:expr, $level:expr, $($arg:tt)+) => {
        $crate::log_device_internal(
            $device.into(), $level, None, (file!(), line!(), module_path!()), format_args!($($arg)+))
    };
}

/// Only sets `ERRNO=`, for messages without the description of the error. Evaluates to the error.
#[macro_export]
macro_rules! log_device_full_errno_field {
    ($device:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_device_internal(
            $device.into(), $level, sd_basic::log::Cause::Field(error), (file!(), line!(), module_path!()),
            format_args!($($arg)+));
        error
    }};
}

/// Appends the description of the error, and evaluates to it.
#[macro_export]
macro_rules! log_device_full_errno {
    ($device:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_device_internal(
            $device.into(), $level, Some(error), (file!(), line!(), module_path!()), format_args!($($arg)+));
        error
    }};
}

#[macro_export]
macro_rules! log_device_debug {
    ($device:expr, $($arg:tt)+) => { $crate::log_device_full!($device, sd_basic::log::LOG_DEBUG, $($arg)+) };
}
#[macro_export]
macro_rules! log_device_info {
    ($device:expr, $($arg:tt)+) => { $crate::log_device_full!($device, sd_basic::log::LOG_INFO, $($arg)+) };
}
#[macro_export]
macro_rules! log_device_notice {
    ($device:expr, $($arg:tt)+) => { $crate::log_device_full!($device, sd_basic::log::LOG_NOTICE, $($arg)+) };
}
#[macro_export]
macro_rules! log_device_warning {
    ($device:expr, $($arg:tt)+) => { $crate::log_device_full!($device, sd_basic::log::LOG_WARNING, $($arg)+) };
}
#[macro_export]
macro_rules! log_device_error {
    ($device:expr, $($arg:tt)+) => { $crate::log_device_full!($device, sd_basic::log::LOG_ERR, $($arg)+) };
}
#[macro_export]
macro_rules! log_device_debug_errno_field {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno_field!($device, sd_basic::log::LOG_DEBUG, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_device_error_errno_field {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno_field!($device, sd_basic::log::LOG_ERR, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_device_debug_errno {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno!($device, sd_basic::log::LOG_DEBUG, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_device_info_errno {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno!($device, sd_basic::log::LOG_INFO, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_device_notice_errno {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno!($device, sd_basic::log::LOG_NOTICE, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_device_warning_errno {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno!($device, sd_basic::log::LOG_WARNING, $e, $($arg)+)
    };
}
#[macro_export]
macro_rules! log_device_error_errno {
    ($device:expr, $e:expr, $($arg:tt)+) => {
        $crate::log_device_full_errno!($device, sd_basic::log::LOG_ERR, $e, $($arg)+)
    };
}
